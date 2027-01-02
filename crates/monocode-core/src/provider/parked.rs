//! Bounded, expiring provider processes. Each parked process belongs to one
//! conversation, account, directory and launch configuration.
use super::*;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize},
    Condvar, OnceLock,
};

pub(super) const IDLE_TTL: Duration = Duration::from_secs(180);
pub(super) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_INFLIGHT_FRAMES: usize = 16;
const MAX_INFLIGHT_BYTES: usize = MAX_LINE_BYTES;
const WATCH_POLL_CAP: Duration = Duration::from_secs(15);
const SETTLING_POLL: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LineReadError {
    Exceeded { limit: usize },
    Io(String),
}

/// The limit includes the delimiter. Accept a final unterminated line at
/// EOF, but fail on the first excess byte without waiting for a delimiter.
/// Callers must stop decoding this stream after an error.
pub(super) fn read_line_limited<R: BufRead>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<Vec<u8>>, LineReadError> {
    let mut out = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(LineReadError::Io(err.to_string())),
        };
        if available.is_empty() {
            return if out.is_empty() {
                Ok(None)
            } else {
                Ok(Some(out))
            };
        }
        let remaining = limit - out.len();
        let prefix = &available[..available.len().min(remaining.saturating_add(1))];
        let newline = prefix.iter().position(|&b| b == b'\n');
        let take = newline.map_or(prefix.len(), |pos| pos + 1);
        if take > remaining {
            return Err(LineReadError::Exceeded { limit });
        }
        // Vec's default doubling can overshoot the cap on irregular reads.
        if out.len() + take > out.capacity() {
            let target = (out.capacity().saturating_mul(2))
                .max(out.len() + take)
                .min(limit);
            out.reserve_exact(target - out.len());
        }
        out.extend_from_slice(&prefix[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(Some(out));
        }
    }
}

struct ByteBudgetState {
    in_flight: usize,
    closed: bool,
}
struct ByteBudget {
    max_bytes: usize,
    woken: AtomicBool,
    state: Mutex<ByteBudgetState>,
    available: Condvar,
}
impl ByteBudget {
    fn new(max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            max_bytes,
            woken: AtomicBool::new(false),
            state: Mutex::new(ByteBudgetState {
                in_flight: 0,
                closed: false,
            }),
            available: Condvar::new(),
        })
    }
    fn acquire(&self, bytes: usize) -> bool {
        debug_assert!(bytes <= self.max_bytes);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.closed && state.in_flight.saturating_add(bytes) > self.max_bytes {
            state = self
                .available
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        if state.closed {
            return false;
        }
        state.in_flight = state.in_flight.saturating_add(bytes);
        true
    }
    fn release(&self, bytes: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.closed {
            state.in_flight = state.in_flight.saturating_sub(bytes);
        }
        drop(state);
        self.available.notify_one();
    }
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.in_flight = 0;
        drop(state);
        self.available.notify_all();
    }
}

struct LineSender {
    inner: inbox::Sender<Result<Vec<u8>, String>>,
    budget: Arc<ByteBudget>,
}
impl LineSender {
    fn send(&self, value: Result<Vec<u8>, String>) -> Result<(), Result<Vec<u8>, String>> {
        let bytes = value.as_ref().map_or(0, Vec::capacity);
        if bytes > self.budget.max_bytes {
            return self.inner.send(Err(format!(
                "Provider output exceeded {} byte queue limit",
                self.budget.max_bytes
            )));
        }
        if !self.budget.acquire(bytes) {
            return Err(value);
        }
        if let Err(unsent) = self.inner.send(value) {
            self.budget.release(bytes);
            return Err(unsent);
        }
        Ok(())
    }
}

pub(super) struct LineWaker {
    inner: inbox::Waker<Result<Vec<u8>, String>>,
    budget: Arc<ByteBudget>,
}
impl LineWaker {
    pub fn wake(&self) {
        self.budget.woken.store(true, Ordering::Release);
        self.inner.wake();
    }
}

pub(super) struct LineReceiver {
    inner: inbox::Receiver<Result<Vec<u8>, String>>,
    budget: Arc<ByteBudget>,
}
impl LineReceiver {
    pub fn waker(&self) -> LineWaker {
        LineWaker {
            inner: self.inner.waker(),
            budget: self.budget.clone(),
        }
    }
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Result<Vec<u8>, String>, mpsc::RecvTimeoutError> {
        // Priority wake: Stop, approval/question controls, and settling
        // eviction must interrupt even when buffered lines fill the queue.
        if self.budget.woken.swap(false, Ordering::AcqRel) {
            return Err(mpsc::RecvTimeoutError::Timeout);
        }
        let item = self.inner.recv_timeout(timeout);
        match &item {
            Ok(Ok(bytes)) => self.budget.release(bytes.capacity()),
            Ok(Err(_)) => self.budget.release(0),
            Err(_) => {}
        }
        item
    }
    // A cancelled provider that keeps writing after its terminal frame
    // must not pin a draining thread or be offered for warm reuse.
    fn drained_after_stop(&self) -> bool {
        for _ in 0..=MAX_INFLIGHT_FRAMES {
            match self.inner.try_recv() {
                Ok(Ok(bytes)) => self.budget.release(bytes.capacity()),
                Err(mpsc::TryRecvError::Empty) => return true,
                Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
        false
    }
    pub fn close(&self) {
        self.budget.close();
        self.inner.close();
    }
}
impl Drop for LineReceiver {
    fn drop(&mut self) {
        self.close();
    }
}

fn line_channel(max_frames: usize, max_bytes: usize) -> (LineSender, LineReceiver) {
    let (inner_tx, inner_rx) = inbox::channel(max_frames);
    let budget = ByteBudget::new(max_bytes);
    (
        LineSender {
            inner: inner_tx,
            budget: budget.clone(),
        },
        LineReceiver {
            inner: inner_rx,
            budget,
        },
    )
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_token() -> u64 {
    NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
}
type WriteRequest = (Vec<u8>, mpsc::Sender<std::io::Result<()>>);
pub(super) struct Input {
    sender: Option<mpsc::Sender<WriteRequest>>,
}
impl Write for Input {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let (reply, result) = mpsc::channel();
        self.sender
            .as_ref()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Provider input closed")
            })?
            .send((bytes.to_vec(), reply))
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Provider input closed")
            })?;
        result
            .recv_timeout(Duration::from_secs(15))
            .map_err(|error| {
                std::io::Error::new(
                    if error == mpsc::RecvTimeoutError::Timeout {
                        std::io::ErrorKind::TimedOut
                    } else {
                        std::io::ErrorKind::BrokenPipe
                    },
                    "Provider stdin write failed or timed out",
                )
            })??;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
pub(super) struct Wire {
    pub child: std::process::Child,
    pub stdin: Input,
    pub rx: LineReceiver,
    pub tail: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
    stderr_reader: Option<thread::JoinHandle<()>>,
    writer: Option<thread::JoinHandle<()>>,
    // Held until the child is gone, which may be after `Wire` is dropped.
    _registration: Option<process::Registration>,
    _account: Option<crate::accounts::Tracked>,
}
#[cfg(unix)]
fn spawn_process(command: &mut Command) -> std::io::Result<std::process::Child> {
    const ATTEMPTS: u32 = 5;
    for attempt in 1..ATTEMPTS {
        match command.spawn() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                thread::sleep(Duration::from_millis(25 * attempt as u64));
            }
            settled => return settled,
        }
    }
    command.spawn()
}

#[cfg(not(unix))]
fn spawn_process(command: &mut Command) -> std::io::Result<std::process::Child> {
    command.spawn()
}

impl Wire {
    pub fn spawn(command: &mut Command, request: &Request) -> Result<Self, String> {
        let mut child = spawn_process(command).map_err(|e| {
            format!(
                "Cannot start {} at {}: {e}",
                request.kind.label(),
                request.binary.display()
            )
        })?;
        let registration = process::register(child.id());
        let account = crate::accounts::track(child.id(), request.kind, &request.settings.account);
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // Tauri's JSON-RPC transport has a 15s write deadline. A wedged child
        // must not leave a worker stuck forever in a full stdin pipe.
        let (writes, requests) = mpsc::channel::<WriteRequest>();
        let writer = thread::spawn(move || {
            while let Ok((bytes, reply)) = requests.recv() {
                let result = stdin.write_all(&bytes).and_then(|_| stdin.flush());
                let failed = result.is_err();
                let _ = reply.send(result);
                if failed {
                    break;
                }
            }
        });
        let (tx, rx) = line_channel(MAX_INFLIGHT_FRAMES, MAX_INFLIGHT_BYTES);
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_line_limited(&mut reader, MAX_LINE_BYTES) {
                    Ok(None) => break,
                    Ok(Some(bytes)) => {
                        if tx.send(Ok(bytes)).is_err() {
                            break;
                        }
                    }
                    Err(LineReadError::Exceeded { limit }) => {
                        let _ = tx.send(Err(format!(
                            "Provider output line exceeded {limit} byte limit"
                        )));
                        break;
                    }
                    Err(LineReadError::Io(err)) => {
                        let _ = tx.send(Err(err));
                        break;
                    }
                }
            }
        });
        let tail = Arc::new(Mutex::new(Vec::new()));
        let stderr_tail = tail.clone();
        let stderr_reader = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut chunk = [0; 4096];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
                tail.extend_from_slice(&chunk[..n]);
                let excess = tail.len().saturating_sub(8192);
                tail.drain(..excess);
            }
        });
        Ok(Self {
            child,
            stdin: Input {
                sender: Some(writes),
            },
            rx,
            tail,
            reader: Some(reader),
            stderr_reader: Some(stderr_reader),
            writer: Some(writer),
            _registration: Some(registration),
            _account: Some(account),
        })
    }
}
impl Drop for Wire {
    /// Close stdin and let the provider exit on its own before any signal, on
    /// a background thread: `process::retire_pid` explains why a hard kill can
    /// sign Claude out. Pool locks and turn completion never wait on this.
    #[cfg(unix)]
    fn drop(&mut self) {
        self.stdin.sender.take();
        // Disconnect before joining so a bounded stdout sender cannot deadlock.
        self.rx.close();
        let pid = self.child.id();
        let threads = [
            self.writer.take(),
            self.reader.take(),
            self.stderr_reader.take(),
        ];
        let held = (self._registration.take(), self._account.take());
        thread::spawn(move || {
            process::retire_pid(pid, || {
                for t in threads.into_iter().flatten() {
                    let _ = t.join();
                }
            });
            drop(held);
        });
    }
    #[cfg(not(unix))]
    fn drop(&mut self) {
        process::terminate(&mut self.child);
        self.stdin.sender.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        // Disconnect before joining so a bounded stdout sender cannot deadlock.
        self.rx.close();
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
        if let Some(t) = self.stderr_reader.take() {
            let _ = t.join();
        }
    }
}
pub(super) struct Parked {
    token: u64,
    pub wire: Wire,
    pub protocol: Protocol,
    pub key: String,
    at: Instant,
    owner: Option<i64>,
}
struct Settling {
    token: u64,
    at: Instant,
    owner: Option<i64>,
    binding: Binding,
    evicted: Arc<AtomicBool>,
    waker: LineWaker,
}
static LIMIT: AtomicUsize = AtomicUsize::new(0);

pub(super) fn idle_limit() -> usize {
    LIMIT.load(Ordering::Acquire)
}

fn selected_sessions() -> &'static Mutex<Vec<i64>> {
    static SELECTED: OnceLock<Mutex<Vec<i64>>> = OnceLock::new();
    SELECTED.get_or_init(Default::default)
}

fn has_any_pooled() -> bool {
    // Never nest the idle lock inside a selection check: promotion takes
    // the settling lock first, then the idle lock.
    let idle = !idle_pool()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    let settling = !settling_pool()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    idle || settling || opencode::has_idle()
}

/// Snapshot the conversations currently shown, including split panes.
pub fn keep(mut ids: Vec<i64>) {
    ids.sort_unstable();
    ids.dedup();
    let mut selected = selected_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if *selected == ids {
        return;
    }
    *selected = ids;
    drop(selected);
    // Selection runs on the UI thread; child reaping belongs to the shared watcher.
    if has_any_pooled() {
        wake_watch();
    }
}
fn idle_pool() -> &'static Mutex<Vec<Parked>> {
    static POOL: OnceLock<Mutex<Vec<Parked>>> = OnceLock::new();
    POOL.get_or_init(Default::default)
}
fn settling_pool() -> &'static Mutex<Vec<Settling>> {
    static SETTLING: OnceLock<Mutex<Vec<Settling>>> = OnceLock::new();
    SETTLING.get_or_init(Default::default)
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct Binding {
    kind: Kind,
    session: Option<String>,
    account: String,
    cwd: PathBuf,
}
impl Binding {
    fn request(request: &Request) -> Self {
        Self {
            kind: request.kind,
            session: request.provider_id.clone(),
            account: request.settings.account.id.clone(),
            cwd: request.cwd.clone(),
        }
    }
}
pub fn configure(limit: usize) {
    let limit = limit.min(5);
    let previous = LIMIT.swap(limit, Ordering::AcqRel);
    if (limit == 0 || limit < previous) && has_any_pooled() {
        wake_watch();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolKind {
    Settling,
    Idle,
    OpenCode,
}

#[derive(Clone, Copy)]
struct PoolEntry {
    token: u64,
    at: Instant,
    owner: Option<i64>,
    kind: PoolKind,
}

fn select_evictions(
    entries: &[PoolEntry],
    limit: usize,
    selected: &[i64],
) -> std::collections::HashSet<u64> {
    let excess = entries.len().saturating_sub(limit);
    if excess == 0 {
        return std::collections::HashSet::new();
    }
    // When the idle limit is > 0, spare at most one process per currently
    // visible conversation. Only ready processes qualify: even a split
    // view with many visible owners must not exempt cancelling children.
    let mut spared = std::collections::HashSet::new();
    if limit > 0 && !selected.is_empty() {
        let mut best: HashMap<i64, (Instant, u64)> = HashMap::new();
        for entry in entries {
            let Some(owner) = entry.owner else {
                continue;
            };
            if entry.kind == PoolKind::Settling || !selected.contains(&owner) {
                continue;
            }
            let candidate = (entry.at, entry.token);
            match best.get(&owner) {
                Some(&current) if current >= candidate => {}
                _ => {
                    best.insert(owner, candidate);
                }
            }
        }
        spared.extend(best.into_values().map(|(_, token)| token));
    }
    let mut candidates: Vec<&PoolEntry> = entries
        .iter()
        .filter(|entry| limit == 0 || !spared.contains(&entry.token))
        .collect();
    // Evict unspared cancelling/settling processes before ready idle ones,
    // and oldest-first within each group.
    candidates.sort_by_key(|entry| (entry.kind != PoolKind::Settling, entry.at, entry.token));
    candidates
        .into_iter()
        .take(excess)
        .map(|entry| entry.token)
        .collect()
}

/// The desktop registry applies one idle-child budget across every provider,
/// including cancelled processes still draining in `settle_cancelled`.
/// Serialize eviction decisions, but never hold any pool lock while reaping.
pub(super) fn enforce_idle_limit() {
    static EVICT: OnceLock<Mutex<()>> = OnceLock::new();
    let _evict = EVICT
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut entries: Vec<PoolEntry> = idle_pool()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|entry| PoolEntry {
            token: entry.token,
            at: entry.at,
            owner: entry.owner,
            kind: PoolKind::Idle,
        })
        .collect();
    entries.extend(
        settling_pool()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|entry| PoolEntry {
                token: entry.token,
                at: entry.at,
                owner: entry.owner,
                kind: PoolKind::Settling,
            }),
    );
    entries.extend(
        opencode::idle_entries()
            .into_iter()
            .map(|(token, at, owner)| PoolEntry {
                token,
                at,
                owner,
                kind: PoolKind::OpenCode,
            }),
    );
    let limit = idle_limit();
    let selected = selected_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let retire = select_evictions(&entries, limit, &selected);
    if retire.is_empty() {
        return;
    }
    let retired_idle = {
        let mut pool = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut index = 0;
        while index < pool.len() {
            if retire.contains(&pool[index].token) {
                retired.push(pool.remove(index));
            } else {
                index += 1;
            }
        }
        retired
    };
    let wake_settling = {
        let mut pool = settling_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut wakers = Vec::new();
        let mut index = 0;
        while index < pool.len() {
            if retire.contains(&pool[index].token) {
                let entry = pool.remove(index);
                entry.evicted.store(true, Ordering::Release);
                wakers.push(entry.waker);
            } else {
                index += 1;
            }
        }
        wakers
    };
    let retired_opencode = opencode::take_idle_for_retire(&retire);
    drop(_evict);
    for waker in wake_settling {
        waker.wake();
    }
    drop(retired_idle);
    drop(retired_opencode);
}
pub(super) fn key(request: &Request) -> String {
    let mut settings = request.settings.clone();
    settings.turns.clear();
    settings.attachments.clear();
    settings.revision = 0;
    settings.handoff = None;
    settings.pending_provider_switch = None;
    json!([
        process::owner(),
        request.kind.id(),
        request.binary,
        request.cwd,
        request.provider_id,
        request.model,
        settings,
        request.settings.environment,
        request
            .settings
            .mono
            .as_ref()
            .map(|mono| (&mono.root, &mono.mono.id)),
        request.settings.disable_claude_hooks,
        crate::accounts::claude_entrypoint()
    ])
    .to_string()
}
pub(super) fn take(key: &str) -> Option<Parked> {
    if idle_limit() == 0 {
        return None;
    }
    let mut parked = {
        let mut pool = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
        let ix = pool.iter().position(|p| p.key == key)?;
        pool.remove(ix)
    };
    if parked.at.elapsed() >= IDLE_TTL || parked.wire.child.try_wait().ok().flatten().is_some() {
        return None;
    }
    process::mark_idle(parked.wire.child.id(), false);
    Some(parked)
}

fn prepare_for_park(protocol: &mut Protocol) -> String {
    let key = key(&protocol.request);
    protocol.release_turn_caches();
    std::mem::take(&mut protocol.request.prompt);
    std::mem::take(&mut protocol.request.settings.attachments);
    std::mem::take(&mut protocol.request.settings.turns);
    key
}

fn reap_expired_idle(ttl: Duration) -> Option<Duration> {
    let limit = idle_limit();
    let (retired, next) = {
        let mut pool = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut ix = 0;
        let mut next: Option<Duration> = None;
        while ix < pool.len() {
            let elapsed = pool[ix].at.elapsed();
            if limit == 0
                || elapsed >= ttl
                || pool[ix].wire.child.try_wait().ok().flatten().is_some()
            {
                retired.push(pool.remove(ix));
            } else {
                let remaining = ttl.saturating_sub(elapsed);
                next = Some(match next {
                    Some(cur) => cur.min(remaining),
                    None => remaining,
                });
                ix += 1;
            }
        }
        (retired, next)
    };
    drop(retired);
    next
}

fn reap_expired_settling(ttl: Duration) -> Option<Duration> {
    let limit = idle_limit();
    let (wakers, next) = {
        let mut pool = settling_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut wakers = Vec::new();
        let mut ix = 0;
        let mut next: Option<Duration> = None;
        while ix < pool.len() {
            let elapsed = pool[ix].at.elapsed();
            if limit == 0 || elapsed >= ttl {
                let entry = pool.remove(ix);
                entry.evicted.store(true, Ordering::Release);
                wakers.push(entry.waker);
            } else {
                let remaining = ttl.saturating_sub(elapsed);
                next = Some(match next {
                    Some(cur) => cur.min(remaining),
                    None => remaining,
                });
                ix += 1;
            }
        }
        (wakers, next)
    };
    for waker in wakers {
        waker.wake();
    }
    next
}

pub(super) fn wake_watch() {
    static WATCH: OnceLock<thread::Thread> = OnceLock::new();
    let watch = WATCH.get_or_init(|| {
        thread::spawn(|| {
            loop {
                // Sleep until the earliest expiry across parked, settling, and
                // OpenCode idle pools (or at most 15s to reap exited children)
                // instead of spawning one sleep thread per parked process.
                let next_idle = reap_expired_idle(IDLE_TTL);
                let next_settling = reap_expired_settling(IDLE_TTL);
                let next_opencode = opencode::reap_expired_idle(IDLE_TTL);
                enforce_idle_limit();
                let wait = [next_idle, next_settling, next_opencode]
                    .into_iter()
                    .flatten()
                    .min();
                match wait {
                    None => thread::park(),
                    Some(remaining) => thread::park_timeout(remaining.min(WATCH_POLL_CAP)),
                }
            }
        })
        .thread()
        .clone()
    });
    watch.unpark();
}

pub(super) fn put(mut wire: Wire, mut protocol: Protocol) {
    if idle_limit() == 0
        || protocol.request.provider_id.is_none()
        || wire.child.try_wait().ok().flatten().is_some()
    {
        return;
    }
    let key = prepare_for_park(&mut protocol);
    process::mark_idle(wire.child.id(), true);
    let mut pool = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
    pool.push(Parked {
        token: next_token(),
        wire,
        protocol,
        key,
        at: Instant::now(),
        owner: process::owner(),
    });
    drop(pool);
    enforce_idle_limit();
    wake_watch();
}

struct SettlingGuard {
    token: u64,
    active: bool,
}
impl Drop for SettlingGuard {
    fn drop(&mut self) {
        if self.active {
            let mut pool = settling_pool().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ix) = pool.iter().position(|entry| entry.token == self.token) {
                pool.remove(ix);
            }
        }
    }
}

/// Stop settles after the provider interrupt is written/acknowledged. Keep the
/// old pipe muted until its terminal frame before making it reusable; otherwise
/// that frame could complete a new user prompt on the same process.
pub(super) fn settle_cancelled(mut wire: Wire, mut protocol: Protocol) {
    if idle_limit() == 0
        || protocol.request.provider_id.is_none()
        || (protocol.request.kind == Kind::Codex && protocol.active_turn.is_none())
        || (protocol.request.kind == Kind::Claude && !protocol.claude_prompt_sent)
        || wire.child.try_wait().ok().flatten().is_some()
    {
        return;
    }
    let owner = process::owner();
    let binding = Binding::request(&protocol.request);
    let token = next_token();
    let evicted = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    process::mark_idle(wire.child.id(), true);
    {
        let mut pool = settling_pool().lock().unwrap_or_else(|e| e.into_inner());
        pool.push(Settling {
            token,
            at: started,
            owner,
            binding,
            evicted: evicted.clone(),
            waker: wire.rx.waker(),
        });
    }
    enforce_idle_limit();
    if evicted.load(Ordering::Acquire) {
        return;
    }
    wake_watch();
    thread::spawn(move || {
        let settle = move || {
            let mut guard = SettlingGuard {
                token,
                active: true,
            };
            // This is the existing idle-child retention period after Stop,
            // not a deadline on an active provider conversation.
            while started.elapsed() < IDLE_TTL
                && idle_limit() > 0
                && !evicted.load(Ordering::Acquire)
            {
                let wait = IDLE_TTL
                    .saturating_sub(started.elapsed())
                    .min(SETTLING_POLL);
                match wire.rx.recv_timeout(wait) {
                    Ok(Ok(bytes)) => {
                        if evicted.load(Ordering::Acquire) {
                            return;
                        }
                        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                            continue;
                        };
                        let kind = protocol.request.kind;
                        let turn = value["params"]["turnId"]
                            .as_str()
                            .or_else(|| value["params"]["turn"]["id"].as_str());
                        let thread = value["params"]["threadId"].as_str();
                        let codex_terminal = kind == Kind::Codex
                            && matches!(
                                value["method"].as_str(),
                                Some("turn/completed" | "turn/aborted")
                            )
                            && turn.is_none_or(|id| Some(id) == protocol.active_turn.as_deref())
                            && thread.is_none_or(|id| {
                                Some(id) == protocol.request.provider_id.as_deref()
                            });
                        let claude_terminal =
                            kind == Kind::Claude && super::claude_turn_result(&value);
                        if codex_terminal || claude_terminal {
                            protocol.done = true;
                            guard.active = false;
                            promote_settled(token, wire, protocol, owner);
                            return;
                        }
                        if kind == Kind::Codex
                            && matches!(
                                value["method"].as_str(),
                                Some("turn/completed" | "turn/aborted")
                            )
                        {
                            continue;
                        }
                        // A stopped tool may still ask for input while it
                        // unwinds. Resolve it without resurfacing a UI card.
                        if let Ok(events) = protocol.frame(value, &mut wire.stdin) {
                            for event in events {
                                let id = match event {
                                    Event::Approval(approval) => Some(approval.id),
                                    Event::Question(question) => Some(question.id),
                                    _ => None,
                                };
                                if let Some(id) = id {
                                    let _ = protocol.respond(
                                        Control {
                                            id,
                                            decision: Decision::Deny,
                                        },
                                        &mut wire.stdin,
                                    );
                                }
                            }
                        }
                        if protocol.request.kind.is_pi() {
                            let _ = protocol.pi_tick(&mut wire.stdin);
                        }
                        if protocol.done {
                            guard.active = false;
                            promote_settled(token, wire, protocol, owner);
                            return;
                        }
                    }
                    Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if evicted.load(Ordering::Acquire) {
                            return;
                        }
                        if !matches!(wire.child.try_wait(), Ok(None)) {
                            return;
                        }
                        if protocol.request.kind.is_pi() {
                            let _ = protocol.pi_tick(&mut wire.stdin);
                            if protocol.done {
                                guard.active = false;
                                promote_settled(token, wire, protocol, owner);
                                return;
                            }
                        }
                    }
                }
            }
        };
        if let Some(owner) = owner {
            process::owned_by(owner, settle)
        } else {
            settle()
        }
    });
}

fn promote_settled(token: u64, mut wire: Wire, mut protocol: Protocol, owner: Option<i64>) {
    if idle_limit() == 0
        || !wire.rx.drained_after_stop()
        || protocol.request.provider_id.is_none()
        || wire.child.try_wait().ok().flatten().is_some()
    {
        let mut settling = settling_pool().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ix) = settling.iter().position(|entry| entry.token == token) {
            settling.remove(ix);
        }
        return;
    }
    let key = prepare_for_park(&mut protocol);
    let (promoted, retired) = {
        // Hold `settling_pool` across insertion into `idle_pool` so a
        // concurrent `discard_session`, `forget_session`, or `discard_worktree`
        // cannot miss the handoff and leave a stale process parked.
        let mut settling = settling_pool().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ix) = settling.iter().position(|entry| entry.token == token) {
            let entry = settling.remove(ix);
            if !entry.evicted.load(Ordering::Acquire) {
                let mut idle = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
                idle.push(Parked {
                    token: next_token(),
                    wire,
                    protocol,
                    key,
                    at: Instant::now(),
                    owner,
                });
                (true, None)
            } else {
                (false, Some((wire, protocol)))
            }
        } else {
            (false, Some((wire, protocol)))
        }
    };
    drop(retired);
    if promoted {
        enforce_idle_limit();
        wake_watch();
    }
}

fn evict_settling(mut predicate: impl FnMut(&Settling) -> bool) -> Vec<LineWaker> {
    let mut pool = settling_pool().lock().unwrap_or_else(|e| e.into_inner());
    let mut wakers = Vec::new();
    let mut ix = 0;
    while ix < pool.len() {
        if predicate(&pool[ix]) {
            let entry = pool.remove(ix);
            entry.evicted.store(true, Ordering::Release);
            wakers.push(entry.waker);
        } else {
            ix += 1;
        }
    }
    wakers
}

pub fn discard_worktree(path: &Path) {
    let root = path.to_string_lossy();
    let wakers = evict_settling(|entry| {
        crate::files::is_equal_or_inside(&entry.binding.cwd.to_string_lossy(), &root)
    });
    let retired = {
        let mut pool = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut ix = 0;
        while ix < pool.len() {
            if crate::files::is_equal_or_inside(
                &pool[ix].protocol.request.cwd.to_string_lossy(),
                &root,
            ) {
                retired.push(pool.remove(ix));
            } else {
                ix += 1;
            }
        }
        retired
    };
    for waker in wakers {
        waker.wake();
    }
    drop(retired);
}

pub(super) fn forget_session(kind: Kind, session: &str, account: &str, cwd: &Path) {
    let binding = Binding {
        kind,
        session: Some(session.into()),
        account: account.into(),
        cwd: cwd.into(),
    };
    let wakers = evict_settling(|entry| entry.binding == binding);
    let retired = {
        let mut pool = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut ix = 0;
        while ix < pool.len() {
            if Binding::request(&pool[ix].protocol.request) == binding {
                retired.push(pool.remove(ix));
            } else {
                ix += 1;
            }
        }
        retired
    };
    for waker in wakers {
        waker.wake();
    }
    if !retired.is_empty() {
        thread::spawn(move || drop(retired));
    }
}

/// A rewind changes provider context independently of the next launch options.
/// Evict every warm configuration for that binding, including an older model
/// or permission mode which the exact launch-key lookup would miss.
pub(super) fn discard_session(request: &Request) {
    let binding = Binding::request(request);
    let wakers = evict_settling(|entry| entry.binding == binding);
    let retired = {
        let mut pool = idle_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut ix = 0;
        while ix < pool.len() {
            let old = &pool[ix].protocol.request;
            if old.kind == request.kind
                && old.provider_id == request.provider_id
                && old.cwd == request.cwd
                && old.settings.account.id == request.settings.account.id
            {
                retired.push(pool.remove(ix));
            } else {
                ix += 1;
            }
        }
        retired
    };
    for waker in wakers {
        waker.wake();
    }
    drop(retired);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parked_keys_separate_mono_identity_and_private_storage_from_regular_sessions() {
        let mut request = Request {
            kind: Kind::Codex,
            binary: PathBuf::from("codex"),
            cwd: PathBuf::from("/project"),
            prompt: "hello".into(),
            provider_id: Some("saved-thread".into()),
            model: None,
            settings: Settings::default(),
        };
        let regular = key(&request);
        request.settings.mono = Some(crate::agent::MonoContext {
            mono: crate::mono::Mono {
                id: "first-mono".into(),
                ..Default::default()
            },
            root: PathBuf::from("/desktop/monos"),
            executable: PathBuf::from("monocode"),
        });
        let first = key(&request);
        assert_ne!(regular, first);
        request.settings.mono.as_mut().unwrap().mono.id = "other-mono".into();
        assert_ne!(first, key(&request));
        request.settings.mono.as_mut().unwrap().mono.id = "first-mono".into();
        request.settings.mono.as_mut().unwrap().root = PathBuf::from("/isolated/monos");
        assert_ne!(first, key(&request));
    }

    #[test]
    fn reuses_only_the_same_conversation_and_launch_configuration() {
        const CHILD: &str = "MONOCODE_PARKED_REUSE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // The idle limit and pool are process-wide. Other provider tests
            // must not park competing children while this test checks reuse.
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "provider::parked::tests::reuses_only_the_same_conversation_and_launch_configuration",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("provider");
        let trace = dir.path().join("starts");
        std::fs::write(
            &binary,
            format!(
                r#"#!/usr/bin/env python3
import json,os,sys
with open({:?},'a') as f: f.write(str(os.getpid())+'\n')
def send(v): print(json.dumps(v),flush=True)
for line in sys.stdin:
 v=json.loads(line)
 if v.get('id')==1: send({{'id':1,'result':{{}}}})
 elif v.get('id')==2: send({{'id':2,'result':{{'thread':{{'id':'settings-thread'}}}}}})
 elif v.get('id')==3:
  send({{'method':'item/agentMessage/delta','params':{{'itemId':'answer','delta':'ok'}}}})
  send({{'method':'turn/completed','params':{{'turn':{{'status':'completed'}}}}}})
"#,
                trace.to_str().unwrap()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        configure(1);
        let mut request = Request {
            kind: Kind::Codex,
            binary,
            cwd: dir.path().into(),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Settings::default(),
        };
        run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| Ok(()),
        )
        .unwrap();
        request.provider_id = Some("settings-thread".into());
        run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().count(), 1);
        request.model = Some("different-model".into());
        run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().count(), 2);
        let original = key(&request);
        request.settings.account.id = "isolated-account".into();
        assert_ne!(original, key(&request));
        request.settings.account = Default::default();
        request.cwd = dir.path().join("other");
        assert_ne!(original, key(&request));
        configure(0);
        idle_pool().lock().unwrap().clear();
    }

    #[test]
    fn select_evictions_counts_settling_processes_and_caps_visible_owner_sparing() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);
        let t3 = t0 + Duration::from_secs(3);

        // Unspared settling processes are counted in the budget and evicted
        // ahead of ready idle processes.
        let entries = vec![
            PoolEntry {
                token: 1,
                at: t0,
                owner: Some(10),
                kind: PoolKind::Idle,
            },
            PoolEntry {
                token: 2,
                at: t1,
                owner: Some(20),
                kind: PoolKind::Idle,
            },
            PoolEntry {
                token: 3,
                at: t2,
                owner: Some(30),
                kind: PoolKind::Settling,
            },
        ];
        assert_eq!(
            select_evictions(&entries, 2, &[10]),
            std::collections::HashSet::from([3])
        );

        // A single visible session can spare at most one process (preferring
        // ready idle or the newest entry), so repeated cancels cannot leak.
        let repeated = vec![
            PoolEntry {
                token: 11,
                at: t0,
                owner: Some(42),
                kind: PoolKind::Settling,
            },
            PoolEntry {
                token: 12,
                at: t1,
                owner: Some(42),
                kind: PoolKind::Settling,
            },
            PoolEntry {
                token: 13,
                at: t2,
                owner: Some(42),
                kind: PoolKind::Settling,
            },
        ];
        assert_eq!(
            select_evictions(&repeated, 1, &[42]),
            std::collections::HashSet::from([11, 12])
        );

        let mut split = repeated.clone();
        for entry in &mut split {
            entry.owner = Some(entry.token as i64);
        }
        assert_eq!(
            select_evictions(&split, 1, &[11, 12, 13]),
            std::collections::HashSet::from([11, 12])
        );

        // When a visible session has both a ready idle process and a settling
        // one, the settling process is evicted first.
        let mixed_owner = vec![
            PoolEntry {
                token: 21,
                at: t0,
                owner: Some(42),
                kind: PoolKind::Idle,
            },
            PoolEntry {
                token: 22,
                at: t3,
                owner: Some(42),
                kind: PoolKind::Settling,
            },
        ];
        assert_eq!(
            select_evictions(&mixed_owner, 1, &[42]),
            std::collections::HashSet::from([22])
        );

        // Limit 0 spares nothing, even for visible sessions.
        assert_eq!(
            select_evictions(&mixed_owner, 0, &[42]),
            std::collections::HashSet::from([21, 22])
        );
    }

    #[test]
    fn settling_cancelled_processes_respect_idle_budget_and_do_not_leak_old_frames() {
        const CHILD: &str = "MONOCODE_PARKED_SETTLE_BUDGET_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "provider::parked::tests::settling_cancelled_processes_respect_idle_budget_and_do_not_leak_old_frames",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("provider");
        let pids_path = dir.path().join("pids");
        let retired_dir = dir.path().join("retired");
        std::fs::create_dir_all(&retired_dir).unwrap();
        std::fs::write(
            &binary,
            format!(
                r#"#!/usr/bin/env python3
import json, os, sys
pid = os.getpid()
with open({:?}, 'a') as f:
    f.write(f"{{pid}}\n")
def send(v):
    print(json.dumps(v), flush=True)
thread_id = 'thread'
for line in sys.stdin:
    v = json.loads(line)
    if v.get('id') == 1:
        send({{'id': 1, 'result': {{}}}})
    elif v.get('id') == 2:
        thread_id = v.get('params', {{}}).get('threadId') or 'thread'
        send({{'id': 2, 'result': {{'thread': {{'id': thread_id}}}}}})
    elif v.get('id') == 3:
        prompt = ''
        for item in v.get('params', {{}}).get('input', []):
            if isinstance(item, dict) and item.get('type') == 'text':
                prompt += item.get('text', '')
        send({{'id': 3, 'result': {{'turn': {{'id': f'turn-{{pid}}'}}}}}})
        if 'complete' in prompt:
            send({{'method': 'item/agentMessage/delta', 'params': {{'itemId': f'ans-{{pid}}', 'delta': f'fresh-{{thread_id}}'}}}})
            send({{'method': 'turn/completed', 'params': {{'threadId': thread_id, 'turnId': f'turn-{{pid}}', 'turn': {{'id': f'turn-{{pid}}', 'status': 'completed'}}}}}})
    elif v.get('method') == 'turn/interrupt':
        # Acknowledge interrupt without finishing the turn so the child enters
        # settle_cancelled and stays alive until stdin closes or evicted.
        send({{'id': v['id'], 'result': {{}}}})
        send({{'method': 'item/agentMessage/delta', 'params': {{'itemId': 'old', 'delta': 'stale'}}}})
# Graceful stdin-EOF exit (retire_pid lets this run before any signal).
with open(os.path.join({:?}, str(pid)), 'w') as f:
    f.write('eof\n')
"#,
                pids_path.to_str().unwrap(),
                retired_dir.to_str().unwrap(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        configure(1);
        keep(Vec::new());
        const CANCELS: usize = 20;
        for index in 0..CANCELS {
            let cancel = Arc::new(AtomicBool::new(false));
            let stop = cancel.clone();
            let request = Request {
                kind: Kind::Codex,
                binary: binary.clone(),
                cwd: dir.path().into(),
                prompt: format!("hang-{index}"),
                provider_id: Some(format!("session-{index}")),
                model: None,
                settings: Settings::default(),
            };
            let result = run(request, cancel, move |events| {
                if events.iter().any(|event| matches!(event, Event::TurnId(_))) {
                    stop.store(true, Ordering::Relaxed);
                }
                Ok(())
            });
            assert_eq!(result.unwrap_err(), "Stopped");
            let total_pooled =
                settling_pool().lock().unwrap().len() + idle_pool().lock().unwrap().len();
            assert!(
                total_pooled <= 1,
                "cancelling processes must count toward idle limit 1, got {total_pooled}"
            );
        }

        let pids: Vec<i32> = std::fs::read_to_string(&pids_path)
            .unwrap()
            .lines()
            .filter_map(|line| line.trim().parse::<i32>().ok())
            .collect();
        assert_eq!(pids.len(), CANCELS);
        // Earlier evicted settling children must exit gracefully via stdin EOF.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let retired_count = pids[..CANCELS - 1]
                .iter()
                .filter(|pid| retired_dir.join(pid.to_string()).exists())
                .count();
            if retired_count == CANCELS - 1 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        for pid in &pids[..CANCELS - 1] {
            assert!(
                retired_dir.join(pid.to_string()).exists(),
                "evicted settling pid {pid} should retire gracefully on stdin EOF"
            );
        }

        // Retrying the last cancelled session immediately supersedes its
        // settling process and delivers only the fresh turn's response.
        let mut reply = String::new();
        let retry = Request {
            kind: Kind::Codex,
            binary,
            cwd: dir.path().into(),
            prompt: "complete".into(),
            provider_id: Some(format!("session-{}", CANCELS - 1)),
            model: None,
            settings: Settings::default(),
        };
        run(retry, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::Text(text) = event {
                    reply.push_str(&text);
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(reply, format!("fresh-session-{}", CANCELS - 1));
        assert!(
            settling_pool().lock().unwrap().is_empty(),
            "superseded settling process must not remain registered"
        );

        configure(0);
        enforce_idle_limit();
        assert!(idle_pool().lock().unwrap().is_empty());
        assert!(settling_pool().lock().unwrap().is_empty());
    }

    #[test]
    fn read_line_limited_handles_fragmented_valid_lines_and_rejects_oversized_before_eof() {
        struct CountingChunkReader<R> {
            inner: R,
            chunk: usize,
            read_bytes: usize,
        }
        impl<R: Read> Read for CountingChunkReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let max = buf.len().min(self.chunk);
                let n = self.inner.read(&mut buf[..max])?;
                self.read_bytes += n;
                Ok(n)
            }
        }

        // Fragmented valid lines, exact limit line, and trailing EOF without \n.
        let data = b"hello\n123456789\ntail";
        let mut reader = BufReader::with_capacity(
            4,
            CountingChunkReader {
                inner: std::io::Cursor::new(&data[..]),
                chunk: 2,
                read_bytes: 0,
            },
        );
        assert_eq!(
            read_line_limited(&mut reader, 10),
            Ok(Some(b"hello\n".to_vec()))
        );
        assert_eq!(
            read_line_limited(&mut reader, 10),
            Ok(Some(b"123456789\n".to_vec()))
        );
        assert_eq!(
            read_line_limited(&mut reader, 10),
            Ok(Some(b"tail".to_vec()))
        );
        assert_eq!(read_line_limited(&mut reader, 10), Ok(None));

        // 1 GiB unterminated line stops immediately once the limit is crossed.
        let limit = 64 * 1024;
        let mut huge = BufReader::with_capacity(
            8 * 1024,
            CountingChunkReader {
                inner: std::io::repeat(b'x').take(1024 * 1024 * 1024),
                chunk: 8 * 1024,
                read_bytes: 0,
            },
        );
        assert_eq!(
            read_line_limited(&mut huge, limit),
            Err(LineReadError::Exceeded { limit })
        );
        assert!(
            huge.get_ref().read_bytes <= limit + 16 * 1024,
            "oversized line must fail before reading the whole stream, read {} bytes",
            huge.get_ref().read_bytes
        );

        // Valid line followed by an oversized terminated line preserves the
        // valid line and explicitly rejects the oversized one.
        let mut mixed = b"{\"ok\":true}\n".to_vec();
        mixed.extend(std::iter::repeat(b'a').take(64));
        mixed.push(b'\n');
        let mut mixed_reader = BufReader::new(std::io::Cursor::new(mixed));
        assert_eq!(
            read_line_limited(&mut mixed_reader, 32),
            Ok(Some(b"{\"ok\":true}\n".to_vec()))
        );
        assert_eq!(
            read_line_limited(&mut mixed_reader, 32),
            Err(LineReadError::Exceeded { limit: 32 })
        );
    }

    #[test]
    fn line_channel_enforces_byte_budget_prioritizes_wake_and_unblocks_on_close() {
        let (tx, rx) = line_channel(4, 16);
        let waker = rx.waker();

        // A single frame equal to max_bytes is admitted on an empty queue.
        tx.send(Ok(vec![b'a'; 16])).unwrap();

        // A second frame blocks on the byte budget until the first is read or
        // the receiver closes.
        let sent_second = Arc::new(AtomicBool::new(false));
        let sent_flag = sent_second.clone();
        let producer = thread::spawn(move || {
            tx.send(Ok(vec![b'b'; 8])).unwrap();
            sent_flag.store(true, Ordering::Release);
            // Third send exceeds budget again and will be unblocked by close().
            tx.send(Ok(vec![b'c'; 12]))
        });
        thread::sleep(Duration::from_millis(30));
        assert!(
            !sent_second.load(Ordering::Acquire),
            "second frame must wait while byte budget is full"
        );

        // Wake interrupts recv_timeout even while a frame is queued.
        waker.wake();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );

        // Popping the 16-byte frame releases budget for the 8-byte frame.
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(vec![b'a'; 16]))
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !sent_second.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(sent_second.load(Ordering::Acquire));

        // Closing immediately releases a sender blocked on budget or capacity.
        thread::sleep(Duration::from_millis(30));
        rx.close();
        assert_eq!(producer.join().unwrap(), Err(Ok(vec![b'c'; 12])));
    }

    #[test]
    fn wire_reports_oversized_stdout_line_explicitly_without_dropping_prior_text() {
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("oversized-provider");
        std::fs::write(
            &binary,
            r#"#!/usr/bin/env python3
import json, sys
def send(v):
    print(json.dumps(v), flush=True)
for line in sys.stdin:
    v = json.loads(line)
    if v.get('id') == 1:
        send({'id': 1, 'result': {}})
    elif v.get('id') == 2:
        send({'id': 2, 'result': {'thread': {'id': 'oversized-thread'}}})
    elif v.get('id') == 3:
        send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'ans', 'delta': 'before-limit'}})
        chunk = 'x' * (1024 * 1024)
        for _ in range(18):
            try:
                sys.stdout.write(chunk)
                sys.stdout.flush()
            except BrokenPipeError:
                break
        break
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let request = Request {
            kind: Kind::Codex,
            binary,
            cwd: dir.path().into(),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Settings::default(),
        };
        let mut text = String::new();
        let error = run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::Text(delta) = event {
                    text.push_str(&delta);
                }
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(text, "before-limit");
        assert!(error.contains("exceeded"), "{error}");
        assert!(error.contains(&MAX_LINE_BYTES.to_string()), "{error}");
    }

    #[test]
    fn parallel_provider_lines_keep_large_frames_intact_and_fail_before_32_mib() {
        const MIB: usize = 1024 * 1024;
        let workers = [b'a', b'b'].map(|marker| {
            thread::spawn(move || {
                let mut input = BufReader::with_capacity(
                    8191,
                    std::io::repeat(marker)
                        .take(MIB as u64)
                        .chain(&b"\n"[..])
                        .chain(std::io::repeat(marker).take(8 * MIB as u64))
                        .chain(&b"\n"[..])
                        .chain(std::io::repeat(marker).take(32 * MIB as u64)),
                );
                for size in [MIB, 8 * MIB] {
                    let line = read_line_limited(&mut input, MAX_LINE_BYTES)
                        .unwrap()
                        .unwrap();
                    assert_eq!(line.len(), size + 1);
                    assert!(line[..size].iter().all(|&b| b == marker));
                    assert_eq!(line[size], b'\n');
                }
                assert_eq!(
                    read_line_limited(&mut input, MAX_LINE_BYTES),
                    Err(LineReadError::Exceeded {
                        limit: MAX_LINE_BYTES
                    })
                );
            })
        });
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    fn full_line_queue_closes_on_drop_and_failed_drain_prevents_reuse() {
        let (tx, rx) = line_channel(1, 32);
        tx.send(Ok(vec![1])).unwrap();
        let blocked = thread::spawn(move || tx.send(Ok(vec![2])));
        drop(rx);
        assert_eq!(blocked.join().unwrap(), Err(Ok(vec![2])));

        let (tx, rx) = line_channel(2, 32);
        tx.send(Ok(vec![1])).unwrap();
        tx.send(Err("line exceeded".into())).unwrap();
        assert!(!rx.drained_after_stop());
    }

    #[test]
    fn delayed_park_after_stop_releases_turn_caches_and_preserves_reuse_fields() {
        const CHILD: &str = "MONOCODE_DELAYED_PARK_CACHE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "provider::parked::tests::delayed_park_after_stop_releases_turn_caches_and_preserves_reuse_fields",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("delayed-abort-provider");
        std::fs::write(
            &binary,
            r#"#!/usr/bin/env python3
import json, sys, time
time.sleep(0.05)
print(json.dumps({"method": "turn/aborted", "params": {"threadId": "t-abort", "turnId": "turn-abort"}}), flush=True)
sys.stdin.read()
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let request = Request {
            kind: Kind::Codex,
            binary: binary.clone(),
            cwd: dir.path().into(),
            prompt: "large prompt payload".into(),
            provider_id: Some("t-abort".into()),
            model: None,
            settings: Settings::default(),
        };
        let expected_key = key(&request);
        let mut command = Command::new(&binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let wire = Wire::spawn(&mut command, &request).unwrap();
        let mut protocol = Protocol::new(request);
        protocol.active_turn = Some("turn-abort".into());
        protocol
            .tools
            .insert("cmd-1".into(), ToolCall::new("cmd-1", "Bash"));
        protocol.tool_outputs.insert(
            "cmd-1".into(),
            crate::tool::OutputRing::from_existing("captured tool output", 64),
        );
        protocol.tool_raw_output_lens.insert("cmd-1".into(), 4096);
        protocol
            .emitted
            .insert("msg-1".into(), "partial reply".into());
        protocol
            .approvals
            .insert("app-1".into(), (json!("app-1"), "codex".into(), json!({})));
        protocol.settled_tools.insert("old-tool".into());
        protocol
            .claude_tools
            .insert(0, ClaudeToolInput::new("c".into()));
        protocol.question_order.push_back("q-1".into());
        protocol.async_question_items.insert("q-1".into());

        configure(1);
        settle_cancelled(wire, protocol);
        let deadline = Instant::now() + Duration::from_secs(3);
        let parked = loop {
            if let Some(parked) = take(&expected_key) {
                break parked;
            }
            assert!(
                Instant::now() < deadline,
                "cancelled provider did not promote to idle pool after turn/aborted"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(parked.protocol.tools.is_empty());
        assert!(parked.protocol.tool_outputs.is_empty());
        assert!(parked.protocol.tool_raw_output_lens.is_empty());
        assert!(parked.protocol.emitted.is_empty());
        assert!(parked.protocol.approvals.is_empty());
        assert!(parked.protocol.questions.is_empty());
        assert!(parked.protocol.question_order.is_empty());
        assert!(parked.protocol.settled_tools.is_empty());
        assert!(parked.protocol.claude_tools.is_empty());
        assert!(parked.protocol.async_question_items.is_empty());
        assert!(parked.protocol.request.prompt.is_empty());
        assert_eq!(parked.protocol.active_turn.as_deref(), Some("turn-abort"));
        assert_eq!(
            parked.protocol.request.provider_id.as_deref(),
            Some("t-abort")
        );
        drop(parked);
        configure(0);
        idle_pool().lock().unwrap().clear();
    }
}
