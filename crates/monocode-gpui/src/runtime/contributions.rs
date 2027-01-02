//! Records the commits and pull requests a turn's tool calls made, off the
//! turn's thread: resolving a commit runs Git, which the stream never waits on.
//! Events are coalesced and flushed in batches on a single bounded worker thread.
use super::{Database, locked};
use monocode_core::{
    contributions::{self, Found, Kind},
    tool::ToolCall,
};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};

const MAX_PENDING: usize = 1024;
const MAX_BATCH: usize = 64;
const MAX_SPILL_BYTES: u64 = 16 * 1024 * 1024;
type StoreRef = std::sync::Weak<Mutex<monocode_core::store::Store>>;
static MISSED: Mutex<VecDeque<(StoreRef, i64)>> = Mutex::new(VecDeque::new());

// The event thread must never open SQLite to invalidate the dashboard scan.
pub(crate) fn missed(store: &Database, session: i64) {
    let mut queue = MISSED.lock().unwrap_or_else(|e| e.into_inner());
    let db = Arc::downgrade(store);
    if !queue.iter().any(|(s, id)| *id == session && db.ptr_eq(s)) {
        if queue.len() >= MAX_PENDING {
            queue.pop_front();
        }
        queue.push_back((db, session));
        log::warn!("Contribution backlog unavailable; history rescan needed for {session}");
    }
}

pub(crate) fn take_rescan(store: &Database, session: i64) -> bool {
    let db = Arc::downgrade(store);
    let mut queue = MISSED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(i) = queue
        .iter()
        .position(|(s, id)| *id == session && db.ptr_eq(s))
    else {
        return false;
    };
    queue.remove(i);
    true
}

const BATCH_WINDOW: Duration = Duration::from_millis(20);

pub(crate) fn record(store: &Database, session: i64, cwd: &str, tool: &ToolCall) {
    let found = contributions::found(tool);
    if found.is_empty() {
        return;
    }
    let at = monocode_core::time::now_ms();
    worker().enqueue(store, session, PathBuf::from(cwd), found, at);
}

static WORKER: OnceLock<Worker> = OnceLock::new();

fn worker() -> &'static Worker {
    WORKER.get_or_init(|| Worker::with_config(MAX_PENDING, MAX_BATCH, BATCH_WINDOW))
}

struct Job {
    store: Database,
    session: i64,
    cwd: PathBuf,
    found: Found,
    at: u64,
}

// Only the small fields needed by resolve go to disk. A database handle
// cannot be serialized, so retain one handle per database, never per event.
#[derive(serde::Serialize, serde::Deserialize)]
struct SpilledJob {
    store: usize,
    session: i64,
    cwd: PathBuf,
    kind: String,
    reference: String,
    amend: bool,
    checkouts: Vec<PathBuf>,
    at: u64,
}

struct Spill {
    file: File,
    stores: Vec<Database>,
    count: usize,
    offset: u64,
    end: u64,
}

impl Spill {
    fn new() -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "monocode-contributions-{}",
            monocode_core::checkpoint::new_turn_id()
        ));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x04000000); // FILE_FLAG_DELETE_ON_CLOSE
        }
        let file = options.open(&path)?;
        #[cfg(unix)]
        std::fs::remove_file(path)?;
        Ok(Self {
            file,
            stores: Vec::new(),
            count: 0,
            offset: 0,
            end: 0,
        })
    }

    fn push(&mut self, job: &Job) -> io::Result<()> {
        let store = self
            .stores
            .iter()
            .position(|s| Arc::ptr_eq(s, &job.store))
            .unwrap_or(self.stores.len());
        let data = serde_json::to_vec(&SpilledJob {
            store,
            session: job.session,
            cwd: job.cwd.clone(),
            kind: job.found.kind.id().into(),
            reference: job.found.reference.clone(),
            amend: job.found.amend,
            checkouts: job.found.checkouts.clone(),
            at: job.at,
        })?;
        if self.end.saturating_add(8 + data.len() as u64) > MAX_SPILL_BYTES {
            return Err(io::Error::other("contribution backlog full"));
        }
        // Only advance past a fully written frame. A retry overwrites any
        // partial tail and the reader stops at the last committed frame.
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(&(data.len() as u64).to_le_bytes())?;
        self.file.write_all(&data)?;
        if store == self.stores.len() {
            self.stores.push(job.store.clone());
        }
        self.end += 8 + data.len() as u64;
        self.count += 1;
        Ok(())
    }

    fn pop(&mut self) -> io::Result<Job> {
        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut length = [0; 8];
        self.file.read_exact(&mut length)?;
        let length = u64::from_le_bytes(length);
        if length > self.end.saturating_sub(self.offset.saturating_add(8)) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut data = vec![0; usize::try_from(length).map_err(|_| io::ErrorKind::InvalidData)?];
        self.file.read_exact(&mut data)?;
        let row: SpilledJob = serde_json::from_slice(&data)?;
        let store = self
            .stores
            .get(row.store)
            .ok_or(io::ErrorKind::InvalidData)?;
        let kind = Kind::parse(&row.kind).ok_or(io::ErrorKind::InvalidData)?;
        self.offset += 8 + data.len() as u64;
        self.count -= 1;
        Ok(Job {
            store: store.clone(),
            session: row.session,
            cwd: row.cwd,
            found: Found {
                kind,
                reference: row.reference,
                amend: row.amend,
                checkouts: row.checkouts,
            },
            at: row.at,
        })
    }
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<Job>,
    worker_running: bool,
    spill: Option<Spill>,
    #[cfg(test)]
    in_flight: usize,
    #[cfg(test)]
    spawned_threads: usize,
    #[cfg(test)]
    batches_written: usize,
    #[cfg(test)]
    lock_acquisitions: usize,
    #[cfg(test)]
    flushing: bool,
    #[cfg(test)]
    shutdown: bool,
}

struct WorkerInner {
    state: Mutex<QueueState>,
    wake: Condvar,
    #[cfg(test)]
    drained: Condvar,
    max_pending: usize,
    max_batch: usize,
    batch_window: Duration,
}

struct Worker {
    inner: Arc<WorkerInner>,
}

struct WorkerGuard {
    inner: Arc<WorkerInner>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.worker_running = false;
        #[cfg(test)]
        {
            state.in_flight = 0;
            self.inner.drained.notify_all();
        }
    }
}

#[cfg(test)]
impl Drop for Worker {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        self.inner.wake.notify_all();
        while state.worker_running {
            state = self
                .inner
                .drained
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Worker {
    fn with_config(max_pending: usize, max_batch: usize, batch_window: Duration) -> Self {
        Self {
            inner: Arc::new(WorkerInner {
                state: Mutex::new(QueueState::default()),
                wake: Condvar::new(),
                #[cfg(test)]
                drained: Condvar::new(),
                max_pending: max_pending.max(1),
                max_batch: max_batch.max(1),
                batch_window,
            }),
        }
    }

    fn ensure_worker(&self, state: &mut QueueState) {
        if state.worker_running {
            return;
        }
        state.worker_running = true;
        let inner = Arc::clone(&self.inner);
        match std::thread::Builder::new()
            .name("monocode-contributions".into())
            .spawn(move || run_worker(inner))
        {
            Ok(_) => {
                #[cfg(test)]
                {
                    state.spawned_threads += 1;
                }
            }
            Err(error) => {
                state.worker_running = false;
                log::warn!("Could not spawn contributions worker thread: {error}");
            }
        }
    }

    fn enqueue(&self, store: &Database, session: i64, cwd: PathBuf, found: Vec<Found>, at: u64) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_worker(&mut state);
        for item in found {
            let job = Job {
                store: store.clone(),
                session,
                cwd: cwd.clone(),
                found: item,
                at,
            };
            if state.pending.iter().any(|existing| {
                Arc::ptr_eq(&existing.store, store)
                    && existing.session == session
                    && existing.cwd == job.cwd
                    && existing.found == job.found
            }) {
                continue;
            }
            if state.spill.is_none() && state.pending.len() < self.inner.max_pending {
                state.pending.push_back(job);
            } else if state.spill_job(&job).is_err() {
                // Never wait for space or overtake an earlier spilled amend.
                missed(store, session);
            }
        }
        self.inner.wake.notify_one();
    }

    #[cfg(test)]
    fn record_tool(&self, store: &Database, session: i64, cwd: &str, tool: &ToolCall) {
        let found = contributions::found(tool);
        if found.is_empty() {
            return;
        }
        let at = monocode_core::time::now_ms();
        self.enqueue(store, session, PathBuf::from(cwd), found, at);
    }

    #[cfg(test)]
    fn flush(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.flushing = true;
        self.inner.wake.notify_all();
        while state.len() != 0 || state.in_flight > 0 {
            state = self
                .inner
                .drained
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(test)]
    fn wait_in_flight(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.flushing = true;
        self.inner.wake.notify_all();
        while state.in_flight == 0 && (state.len() != 0 || state.worker_running) {
            state = self
                .inner
                .drained
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, usize, usize, usize, usize) {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            state.spawned_threads,
            state.batches_written,
            state.lock_acquisitions,
            state.spill.as_ref().map_or(0, |spill| spill.count),
            state.pending.len(),
        )
    }
}

impl QueueState {
    fn len(&self) -> usize {
        self.pending.len() + self.spill.as_ref().map_or(0, |spill| spill.count)
    }

    fn spill_job(&mut self, job: &Job) -> io::Result<()> {
        if let Some(spill) = &mut self.spill {
            return spill.push(job);
        }
        let mut spill = Spill::new()?;
        spill.push(job)?;
        self.spill = Some(spill);
        Ok(())
    }
}

fn is_shutdown(state: &QueueState) -> bool {
    #[cfg(test)]
    {
        state.shutdown
    }
    #[cfg(not(test))]
    {
        let _ = state;
        false
    }
}

fn should_flush_now(state: &QueueState) -> bool {
    #[cfg(test)]
    {
        state.flushing || state.shutdown
    }
    #[cfg(not(test))]
    {
        let _ = state;
        false
    }
}

fn run_worker(inner: Arc<WorkerInner>) {
    let _guard = WorkerGuard {
        inner: Arc::clone(&inner),
    };
    let mut recent = RecentCommits::new();
    let mut failed = Vec::new();
    loop {
        let (mut batch, mut spill) = {
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.len() == 0 && !is_shutdown(&state) {
                #[cfg(test)]
                {
                    state.flushing = false;
                    inner.drained.notify_all();
                }
                state = inner.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if is_shutdown(&state) && state.len() == 0 {
                break;
            }
            if !inner.batch_window.is_zero() && state.len() < inner.max_batch {
                let deadline = Instant::now() + inner.batch_window;
                while state.len() < inner.max_batch && !should_flush_now(&state) {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    if remaining.is_zero() {
                        break;
                    }
                    let (next, timeout) = inner
                        .wake
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    state = next;
                    if timeout.timed_out() {
                        break;
                    }
                }
            }
            let count = state.pending.len().min(inner.max_batch);
            let batch = state.pending.drain(..count).collect::<Vec<_>>();
            // Detach the entire older generation before opening new memory
            // slots. Its reads and database writes never hold the queue lock.
            let spill = if state.pending.is_empty() {
                state.spill.take()
            } else {
                None
            };
            #[cfg(test)]
            {
                state.in_flight = batch.len() + spill.as_ref().map_or(0, |s| s.count);
                inner.drained.notify_all();
            }
            (batch, spill)
        };

        loop {
            let mut unreadable = 0usize;
            if let Some(reader) = &mut spill {
                while batch.len() < inner.max_batch && reader.count > 0 {
                    match retry(|| reader.pop()) {
                        Ok(job) => batch.push(job),
                        Err(error) => {
                            log::error!(
                                "Contribution overflow storage corrupted, skipping unreadable tail: {error}"
                            );
                            unreadable = reader.count;
                            reader.count = 0;
                            break;
                        }
                    }
                }
            }
            let processed = batch.len();
            let locks = if batch.is_empty() {
                0
            } else {
                process_batch(batch, &mut recent, &mut failed)
            };
            #[cfg(test)]
            {
                let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if processed > 0 {
                    state.batches_written += 1;
                }
                state.lock_acquisitions += locks;
                state.in_flight = state.in_flight.saturating_sub(processed + unreadable);
                if state.len() == 0 && state.in_flight == 0 {
                    state.flushing = false;
                }
                inner.drained.notify_all();
            }
            #[cfg(not(test))]
            let _ = (processed, unreadable, locks);
            if spill.as_ref().is_none_or(|s| s.count == 0) {
                break;
            }
            batch = Vec::with_capacity(inner.max_batch);
        }
    }
}

fn retry<T, E>(mut attempt: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    for delay in [50, 100] {
        if let Ok(value) = attempt() {
            return Ok(value);
        }
        std::thread::sleep(Duration::from_millis(delay));
    }
    attempt()
}

// SQLite deduplicates (kind, reference). An amend replaces the previous
// reference, so also remember recent commit ids across batch boundaries to
// avoid resurrecting a replaced row on repeated tool notifications.
type RecentCommits = VecDeque<(std::sync::Weak<Mutex<monocode_core::store::Store>>, String)>;

fn process_batch(
    batch: Vec<Job>,
    recent: &mut RecentCommits,
    failed: &mut Vec<(StoreRef, Instant)>,
) -> usize {
    let mut resolved = Vec::with_capacity(batch.len());
    for job in batch {
        let item = std::panic::catch_unwind(AssertUnwindSafe(|| {
            contributions::resolve(&job.found, job.session, &job.cwd, job.at)
        }))
        .unwrap_or_else(|_| {
            log::warn!("Could not resolve contribution details, retaining original reference");
            contributions::Contribution {
                kind: job.found.kind,
                session: job.session,
                reference: job.found.reference.clone(),
                at: job.at,
                additions: 0,
                deletions: 0,
            }
        });
        if item.kind == Kind::Commit {
            let store = Arc::downgrade(&job.store);
            if recent
                .iter()
                .any(|(db, id)| db.strong_count() > 0 && db.ptr_eq(&store) && id == &item.reference)
            {
                continue;
            }
            if recent.len() == MAX_PENDING {
                recent.retain(|(db, _)| db.strong_count() > 0);
            }
            if recent.len() == MAX_PENDING {
                recent.pop_front();
            }
            recent.push_back((store, item.reference.clone()));
        } else if resolved.iter().any(
            |(store, existing, _): &(Database, contributions::Contribution, bool)| {
                Arc::ptr_eq(store, &job.store)
                    && existing.kind == item.kind
                    && existing.reference == item.reference
            },
        ) {
            continue;
        }
        resolved.push((job.store, item, job.found.amend));
    }

    // Never move an amend ahead of an intervening event. A run of one
    // database's rows is one commit: it waits for the disk once, and a retry
    // starts from the same rows.
    let mut locks_taken = 0;
    let mut rest = resolved.into_iter().peekable();
    while let Some((store, item, amend)) = rest.next() {
        let mut run = vec![(item, amend)];
        while run.len() < MAX_BATCH
            && let Some((_, item, amend)) = rest.next_if(|(next, _, _)| Arc::ptr_eq(next, &store))
        {
            run.push((item, amend));
        }
        failed.retain(|(db, until)| db.strong_count() > 0 && *until > Instant::now());
        let db = Arc::downgrade(&store);
        if !failed.iter().any(|(other, _)| db.ptr_eq(other)) {
            let result = retry(|| -> Result<(), String> {
                let guard = locked(&store)?;
                locks_taken += 1;
                guard.record_contributions_batch(&run)
            });
            if result.is_ok() {
                continue;
            }
            failed.push((db.clone(), Instant::now() + Duration::from_secs(1)));
        }
        for (item, _) in run {
            recent.retain(|(s, id)| !s.ptr_eq(&db) || *id != item.reference);
            missed(&store, item.session);
        }
    }
    locks_taken
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::{store::Store, tool::ToolState};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(1);

    struct Fixture {
        dir: PathBuf,
        repo: PathBuf,
        store: Database,
        session: i64,
    }

    impl Fixture {
        fn new() -> Self {
            let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "monocode-contrib-test-{}-{seq}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let repo = dir.join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            run_git(&repo, &["init"], None);
            run_git(&repo, &["config", "user.name", "Test"], None);
            run_git(
                &repo,
                &["config", "user.email", "test@example.invalid"],
                None,
            );
            run_git(&repo, &["config", "core.autocrlf", "false"], None);
            let store = Store::open_monocode(&dir.join("monocode.db")).unwrap();
            let summary = store.create("codex", repo.to_str().unwrap()).unwrap();
            Self {
                dir,
                repo,
                store: Arc::new(Mutex::new(store)),
                session: summary.id,
            }
        }

        fn cwd(&self) -> &str {
            self.repo.to_str().unwrap()
        }

        fn commit_file(&self, name: &str, contents: &str, message: &str, timestamp: u64) -> String {
            std::fs::write(self.repo.join(name), contents).unwrap();
            run_git(&self.repo, &["add", name], None);
            run_git(
                &self.repo,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--no-verify",
                    "-m",
                    message,
                ],
                Some(timestamp),
            )
        }

        fn amend_file(&self, name: &str, contents: &str, message: &str, timestamp: u64) -> String {
            std::fs::write(self.repo.join(name), contents).unwrap();
            run_git(&self.repo, &["add", name], None);
            run_git(
                &self.repo,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--amend",
                    "--no-verify",
                    "-m",
                    message,
                ],
                Some(timestamp),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn run_git(repo: &std::path::Path, args: &[&str], timestamp: Option<u64>) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0");
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
        ] {
            cmd.env_remove(name);
        }
        if let Some(ts) = timestamp {
            let formatted = format!("{ts} +0000");
            cmd.env("GIT_AUTHOR_DATE", &formatted)
                .env("GIT_COMMITTER_DATE", &formatted);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn completed_bash(id: &str, command: &str, output: &str) -> ToolCall {
        let mut tool = ToolCall::new(id, "Bash");
        tool.input = serde_json::json!({ "command": command }).to_string();
        tool.output = output.into();
        tool.state = ToolState::Completed;
        tool
    }

    #[test]
    fn batches_hundred_events_on_single_worker_without_dropping_or_duplicating() {
        let f = Fixture::new();
        let worker = Worker::with_config(MAX_PENDING, MAX_BATCH, Duration::from_millis(25));

        let mut expected_commits = Vec::new();
        let mut commit_tools = Vec::new();
        for i in 0..5 {
            let out = f.commit_file(
                &format!("file_{i}.txt"),
                &format!("line 1\nline {}\n", i + 2),
                &format!("commit {i}"),
                1_700_000_000 + i as u64 * 10,
            );
            let full_sha = run_git(&f.repo, &["rev-parse", "HEAD"], None)
                .trim()
                .to_owned();
            expected_commits.push(full_sha);
            commit_tools.push(completed_bash(
                &format!("commit-{i}"),
                &format!("git commit -m 'commit {i}'"),
                &out,
            ));
        }

        // Send 100+ events in a burst: 5 real commits (with duplicates) + 95 PR events
        // (with duplicates) + non-matching tools.
        for tool in &commit_tools {
            worker.record_tool(&f.store, f.session, f.cwd(), tool);
            // Duplicate notification for the same completed tool call.
            worker.record_tool(&f.store, f.session, f.cwd(), tool);
        }
        for i in 1..=95 {
            let pr_tool = completed_bash(
                &format!("pr-{i}"),
                "gh pr create --fill",
                &format!("https://github.com/acme/app/pull/{i}\n"),
            );
            worker.record_tool(&f.store, f.session, f.cwd(), &pr_tool);
            if i % 5 == 0 {
                worker.record_tool(&f.store, f.session, f.cwd(), &pr_tool);
            }
        }
        worker.flush();

        let (spawned, batches, locks, spilled, pending) = worker.stats();
        assert_eq!(spawned, 1, "100+ events must spawn at most 1 worker thread");
        assert!(
            batches > 0 && batches < 100,
            "events should flush in batches"
        );
        assert!(
            locks > 0 && locks < 100,
            "writes should batch DB lock acquisitions"
        );
        assert_eq!(spilled, 0);
        assert_eq!(pending, 0);

        let items = locked(&f.store)
            .unwrap()
            .contributions(&[f.session], 0)
            .unwrap();
        assert_eq!(items.len(), 100);
        let recorded_commits: Vec<_> = items.iter().filter(|c| c.kind == Kind::Commit).collect();
        assert_eq!(recorded_commits.len(), 5);
        for (item, sha) in recorded_commits.iter().zip(&expected_commits) {
            assert_eq!(&item.reference, sha);
            assert_eq!(item.additions, 2);
            assert_eq!(item.deletions, 0);
        }
        let recorded_prs: Vec<_> = items
            .iter()
            .filter(|c| c.kind == Kind::Opened)
            .map(|c| c.reference.as_str())
            .collect();
        assert_eq!(recorded_prs.len(), 95);
        assert!(recorded_prs.contains(&"acme/app#1"));
        assert!(recorded_prs.contains(&"acme/app#95"));
    }

    #[test]
    fn preserves_amend_ordering_across_consecutive_and_later_batches() {
        let f = Fixture::new();
        let worker = Worker::with_config(MAX_PENDING, MAX_BATCH, Duration::from_millis(50));

        let c1_out = f.commit_file("a.txt", "1\n2\n", "first", 1_700_000_100);
        let c1_sha = run_git(&f.repo, &["rev-parse", "HEAD"], None)
            .trim()
            .to_owned();
        let c2_out = f.commit_file("b.txt", "1\n2\n3\n", "second", 1_700_000_200);
        let c2b_out = f.amend_file("b.txt", "1\n2\n3\n4\n5\n", "second amend 1", 1_700_000_210);
        let c2c_out = f.amend_file(
            "b.txt",
            "1\n2\n3\n4\n5\n6\n",
            "second amend 2",
            1_700_000_220,
        );
        let c2c_sha = run_git(&f.repo, &["rev-parse", "HEAD"], None)
            .trim()
            .to_owned();

        // Force the burst to arrive before the first database write.
        let hold = locked(&f.store).unwrap();
        worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c1", "git commit -m first", &c1_out),
        );
        worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c2", "git commit -m second", &c2_out),
        );
        worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c2b", "git commit --amend -m amend1", &c2b_out),
        );
        worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c2c", "git commit --amend -m amend2", &c2c_out),
        );
        drop(hold);
        worker.flush();

        let items = locked(&f.store)
            .unwrap()
            .contributions(&[f.session], 0)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].reference, c1_sha);
        assert_eq!(items[0].additions, 2);
        assert_eq!(items[1].reference, c2c_sha);
        assert_eq!(items[1].additions, 6);

        // A later amend in a separate batch replaces the persisted latest commit cleanly.
        let c2d_out = f.amend_file(
            "b.txt",
            "1\n2\n3\n4\n5\n6\n7\n",
            "second amend 3",
            1_700_000_230,
        );
        let c2d_sha = run_git(&f.repo, &["rev-parse", "HEAD"], None)
            .trim()
            .to_owned();
        worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c2d", "git commit --amend -m amend3", &c2d_out),
        );
        worker.flush();

        let items = locked(&f.store)
            .unwrap()
            .contributions(&[f.session], 0)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].reference, c1_sha);
        assert_eq!(items[1].reference, c2d_sha);
        assert_eq!(items[1].additions, 7);
        assert_eq!(worker.stats().0, 1);
    }

    fn opened_pr(number: usize) -> ToolCall {
        completed_bash(
            &format!("pr-{number}"),
            "gh pr create --fill",
            &format!("https://github.com/acme/app/pull/{number}\n"),
        )
    }

    #[test]
    fn full_spill_and_rejected_writes_do_not_block_other_databases() {
        let bad = Fixture::new();
        let good = Fixture::new();
        let worker = Worker::with_config(1, 1, Duration::ZERO);
        let hold = locked(&bad.store).unwrap();
        hold.contributions(&[bad.session], 0).unwrap();
        rusqlite::Connection::open(bad.dir.join("monocode.db.gpui.sqlite3"))
            .unwrap()
            .execute_batch("CREATE TRIGGER fail BEFORE INSERT ON contributions BEGIN SELECT RAISE(ABORT,'disk full'); END;")
            .unwrap();
        worker.record_tool(&bad.store, bad.session, bad.cwd(), &opened_pr(1));
        worker.wait_in_flight();
        worker.record_tool(&good.store, good.session, good.cwd(), &opened_pr(2));
        let mut full = Spill::new().unwrap();
        full.end = MAX_SPILL_BYTES;
        worker.inner.state.lock().unwrap().spill = Some(full);
        worker.record_tool(&bad.store, bad.session, bad.cwd(), &opened_pr(3));
        assert!(take_rescan(&bad.store, bad.session));
        drop(hold);
        worker.flush();
        assert!(take_rescan(&bad.store, bad.session));
        let guard = locked(&good.store).unwrap();
        assert_eq!(guard.contributions(&[good.session], 0).unwrap().len(), 1);
    }

    #[test]
    fn overload_drains_every_unique_pr_in_fifo_order_without_waiting_for_database() {
        let f = Fixture::new();
        let worker = Worker::with_config(MAX_PENDING, MAX_BATCH, BATCH_WINDOW);
        let last = MAX_PENDING + 4 * MAX_BATCH + 7;
        let hold = locked(&f.store).unwrap();
        worker.record_tool(&f.store, f.session, f.cwd(), &opened_pr(0));
        worker.wait_in_flight();

        // Never release the DB until the producer has passed the real capacity.
        // A blocking send would also stall the runtime's stop/approval handling.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 1..=last {
                    let tool = opened_pr(i);
                    worker.record_tool(&f.store, f.session, f.cwd(), &tool);
                    if i % 7 == 0 {
                        worker.record_tool(&f.store, f.session, f.cwd(), &tool);
                    }
                }
                worker.record_tool(&f.store, f.session, f.cwd(), &opened_pr(0));
                tx.send(worker.stats()).unwrap();
            });
            let result = rx.recv_timeout(Duration::from_secs(10));
            drop(hold);
            let (spawned, _, _, spilled, pending) = result.unwrap();
            assert_eq!(spawned, 1);
            assert_eq!(pending, MAX_PENDING);
            assert!(spilled >= last - MAX_PENDING);
        });
        worker.flush();

        let (spawned, batches, _, spilled, pending) = worker.stats();
        assert_eq!((spawned, spilled, pending), (1, 0, 0));
        assert!(batches > 1 && batches < last);
        let items = locked(&f.store)
            .unwrap()
            .contributions(&[f.session], 0)
            .unwrap();
        assert_eq!(items.len(), last + 1);
        assert!(items.iter().all(|item| item.kind == Kind::Opened));

        // Query insertion order directly: sorting by event timestamp can hide
        // a FIFO violation when many tools complete in the same millisecond.
        let db = rusqlite::Connection::open_with_flags(
            f.dir.join("monocode.db.gpui.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let recorded = db
            .prepare("SELECT reference FROM contributions ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let expected: Vec<_> = (0..=last).map(|i| format!("acme/app#{i}")).collect();
        assert_eq!(recorded, expected);
    }

    #[test]
    fn spilled_amends_preserve_order_and_database_identity_across_batches() {
        let f = Fixture::new();
        let other = Fixture::new();
        let worker = Worker::with_config(1, 1, Duration::ZERO);
        let initial = f.commit_file("file.txt", "before\n", "original", 1_700_000_100);
        let amended = f.amend_file("file.txt", "one\ntwo\n", "replacement", 1_700_000_101);
        let sha = run_git(&f.repo, &["rev-parse", "HEAD"], None);
        let later = f.commit_file("later.txt", "later\n", "later", 1_700_000_102);
        let last = run_git(&f.repo, &["rev-parse", "HEAD"], None);
        let first = completed_bash("first", "git commit -m original", &initial);
        let amend = completed_bash("amend", "git commit --amend -m replacement", &amended);
        let hold = locked(&f.store).unwrap();
        worker.record_tool(&f.store, f.session, f.cwd(), &opened_pr(0));
        worker.wait_in_flight();
        worker.record_tool(&f.store, f.session, f.cwd(), &first);
        worker.record_tool(&other.store, other.session, other.cwd(), &opened_pr(1));
        worker.record_tool(&f.store, f.session, f.cwd(), &amend);
        worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("last", "git commit -m later", &later),
        );
        worker.record_tool(&f.store, f.session, f.cwd(), &amend);
        worker.record_tool(&f.store, f.session, f.cwd(), &opened_pr(1));
        assert!(worker.stats().3 >= 4);
        drop(hold);
        worker.flush();
        // Replayed completion after the amended row has already been replaced.
        worker.record_tool(&f.store, f.session, f.cwd(), &first);
        worker.flush();

        let items = locked(&f.store)
            .unwrap()
            .contributions(&[f.session], 0)
            .unwrap();
        let commits: Vec<_> = items
            .iter()
            .filter(|item| item.kind == Kind::Commit)
            .map(|item| (item.reference.as_str(), item.additions))
            .collect();
        assert_eq!(commits, [(sha.trim(), 2), (last.trim(), 1)]);
        assert_eq!(items.len(), 4);
        let other_items = locked(&other.store)
            .unwrap()
            .contributions(&[other.session], 0)
            .unwrap();
        assert_eq!(other_items.len(), 1);
        assert_eq!(other_items[0].reference, "acme/app#1");
        assert_eq!(worker.stats().0, 1);
    }

    #[test]
    fn later_generation_and_same_batch_amends_never_jump_ahead_of_earlier_events() {
        let f = Fixture::new();
        let other = Fixture::new();
        // Within a single batch, an amend must never jump across an intervening
        // commit or another database's event.
        let batch_worker = Worker::with_config(MAX_PENDING, MAX_BATCH, Duration::from_millis(50));
        let c1_out = f.commit_file("one.txt", "1\n", "c1", 1_700_000_300);
        let c1a_out = f.amend_file("one.txt", "1\n2\n", "c1 amend", 1_700_000_301);
        let c1a_sha = run_git(&f.repo, &["rev-parse", "HEAD"], None)
            .trim()
            .to_owned();
        let c2_out = f.commit_file("two.txt", "1\n", "c2", 1_700_000_302);
        let c2a_out = f.amend_file("two.txt", "1\n2\n3\n", "c2 amend", 1_700_000_303);
        let c2a_sha = run_git(&f.repo, &["rev-parse", "HEAD"], None)
            .trim()
            .to_owned();

        let hold = locked(&f.store).unwrap();
        batch_worker.record_tool(&f.store, f.session, f.cwd(), &opened_pr(10));
        batch_worker.wait_in_flight();
        batch_worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c1", "git commit -m c1", &c1_out),
        );
        batch_worker.record_tool(&other.store, other.session, other.cwd(), &opened_pr(20));
        batch_worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c1a", "git commit --amend -m c1a", &c1a_out),
        );
        batch_worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c2", "git commit -m c2", &c2_out),
        );
        batch_worker.record_tool(&other.store, other.session, other.cwd(), &opened_pr(21));
        batch_worker.record_tool(
            &f.store,
            f.session,
            f.cwd(),
            &completed_bash("c2a", "git commit --amend -m c2a", &c2a_out),
        );
        drop(hold);
        batch_worker.flush();
        assert_eq!(batch_worker.stats().1, 2);

        let items = locked(&f.store)
            .unwrap()
            .contributions(&[f.session], 0)
            .unwrap();
        let commits: Vec<_> = items
            .iter()
            .filter(|item| item.kind == Kind::Commit)
            .map(|item| (item.reference.as_str(), item.additions))
            .collect();
        assert_eq!(commits, [(c1a_sha.as_str(), 2), (c2a_sha.as_str(), 3)]);
        let other_items = locked(&other.store)
            .unwrap()
            .contributions(&[other.session], 0)
            .unwrap();
        assert_eq!(
            other_items
                .iter()
                .map(|item| item.reference.as_str())
                .collect::<Vec<_>>(),
            ["acme/app#20", "acme/app#21"]
        );

        // New events arriving into newly freed memory slots while an older
        // detached spill is still draining must wait until that spill finishes.
        let gen_f = Fixture::new();
        let gate = Fixture::new();
        let worker = Worker::with_config(1, 1, Duration::ZERO);
        let hold_gen = locked(&gen_f.store).unwrap();
        let hold_gate = locked(&gate.store).unwrap();
        worker.record_tool(&gen_f.store, gen_f.session, gen_f.cwd(), &opened_pr(0));
        worker.wait_in_flight();

        // Generation 1: PR 1 in memory; gate PR + PR 2 + PR 3 in spill 1.
        worker.record_tool(&gen_f.store, gen_f.session, gen_f.cwd(), &opened_pr(1));
        worker.record_tool(&gate.store, gate.session, gate.cwd(), &opened_pr(99));
        worker.record_tool(&gen_f.store, gen_f.session, gen_f.cwd(), &opened_pr(2));
        worker.record_tool(&gen_f.store, gen_f.session, gen_f.cwd(), &opened_pr(3));
        assert_eq!(worker.stats().3, 3);
        assert_eq!(worker.stats().4, 1);

        // Release gen_f.store so the worker finishes PR 0, detaches spill 1,
        // writes PR 1, and pauses on gate.store while still inside spill 1.
        drop(hold_gen);
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.stats().3 != 0 || worker.stats().4 != 0 {
            assert!(
                Instant::now() < deadline,
                "worker did not detach first spill generation in time"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Generation 2 arrives while spill 1 is still blocked on gate.store.
        worker.record_tool(&gen_f.store, gen_f.session, gen_f.cwd(), &opened_pr(4));
        worker.record_tool(&gen_f.store, gen_f.session, gen_f.cwd(), &opened_pr(5));
        assert_eq!(worker.stats().4, 1);
        assert_eq!(worker.stats().3, 1);

        drop(hold_gate);
        worker.flush();

        let db = rusqlite::Connection::open_with_flags(
            gen_f.dir.join("monocode.db.gpui.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let recorded = db
            .prepare("SELECT reference FROM contributions ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let expected: Vec<_> = (0..=5).map(|i| format!("acme/app#{i}")).collect();
        assert_eq!(recorded, expected);
        assert_eq!(worker.stats().0, 1);
    }

    #[test]
    fn non_matching_tools_skip_worker_and_public_record_interface_records() {
        let f = Fixture::new();
        let worker = Worker::with_config(MAX_PENDING, MAX_BATCH, Duration::from_millis(5));

        let mut running = completed_bash(
            "run",
            "gh pr create --fill",
            "https://github.com/acme/app/pull/1\n",
        );
        running.state = ToolState::Running;
        let mut failed = running.clone();
        failed.state = ToolState::Failed;
        let unrelated = completed_bash("ls", "ls -la", "README.md\n");

        for tool in [&running, &failed, &unrelated] {
            worker.record_tool(&f.store, f.session, f.cwd(), tool);
        }
        assert_eq!(worker.stats().0, 0);

        // Verify the runtime.rs public entry point records end-to-end.
        let pr = completed_bash(
            "pub-pr",
            "gh pr merge 77 --squash",
            "Merged pull request acme/app#77\n",
        );
        record(&f.store, f.session, f.cwd(), &pr);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let items = locked(&f.store)
                .unwrap()
                .contributions(&[f.session], 0)
                .unwrap();
            if items
                .iter()
                .any(|c| c.kind == Kind::Merged && c.reference == "acme/app#77")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "public contributions::record did not flush PR event in time"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
