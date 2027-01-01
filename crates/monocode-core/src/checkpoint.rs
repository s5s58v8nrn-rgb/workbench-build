//! Git-backed recordings of workspace changes during a turn, ported from
//! src-tauri/src/checkpoint/turn.rs. These snapshots record what changed.
//! A turn's baseline keeps the previous turn's pending files as they were
//! before it, so the latest recording covers the session's outstanding work.
//! Shared reviews require successful edit evidence for each displayed file,
//! without inferring which process owns individual lines. Synchronous: callers
//! run these on a background executor.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::ThreadId;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::scm::{MAX_TEXT_FILE_BYTES, expand_home, path_to_js};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointFile {
    pub path: String,
    pub relative: String,
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
    /// True when an exact recorded before/after diff is available.
    pub exact: bool,
    /// False when restoring could overwrite a change made outside this session.
    pub undoable: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointStatus {
    pub files: Vec<CheckpointFile>,
}

enum FileState {
    Contents(Vec<u8>),
    Missing,
    Skipped,
}

#[derive(Default)]
struct RepoLockState {
    owner: std::sync::Weak<ThreadId>,
    poisoned: bool,
}

#[derive(Default)]
struct RepoLock {
    state: Mutex<RepoLockState>,
    available: Condvar,
    indexes: Mutex<BTreeSet<PathBuf>>,
    sessions: Mutex<BTreeSet<PathBuf>>,
    #[cfg(test)]
    warm_snapshots: AtomicUsize,
    #[cfg(test)]
    cold_snapshots: AtomicUsize,
    #[cfg(test)]
    poison_recoveries: AtomicUsize,
}

#[derive(Clone)]
struct RepoLockGuard {
    lock: Arc<RepoLock>,
    owner: Arc<ThreadId>,
}

impl Drop for RepoLockGuard {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock().unwrap_or_else(|e| e.into_inner());
        if std::thread::panicking() {
            state.poisoned = true;
        }
        if Arc::strong_count(&self.owner) == 1 {
            state.owner = std::sync::Weak::new();
            self.lock.available.notify_one();
        }
    }
}

impl RepoLock {
    fn acquire(self: &Arc<Self>) -> Result<RepoLockGuard, String> {
        let me = std::thread::current().id();
        let mut acquired = self.state.lock();
        let (owner, needs_recovery) = loop {
            let mut state = acquired.unwrap_or_else(|error| {
                // A poisoned bookkeeping mutex does not imply that an outer
                // repository guard has gone away. Only live guards own the id.
                let mut state = error.into_inner();
                state.poisoned = true;
                self.state.clear_poison();
                state
            });
            if let Some(owner) = state.owner.upgrade() {
                if *owner == me {
                    break (owner, false);
                }
                // Do not keep another thread's ownership alive while waiting.
                drop(owner);
                acquired = self.available.wait(state);
            } else {
                let owner = Arc::new(me);
                state.owner = Arc::downgrade(&owner);
                break (owner, state.poisoned);
            }
        };
        let guard = RepoLockGuard {
            lock: Arc::clone(self),
            owner,
        };
        if needs_recovery {
            self.recover_after_poison()?;
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.poisoned = false;
        }
        Ok(guard)
    }

    fn recover_after_poison(&self) -> Result<(), String> {
        // Invalidate private index caches touched under this lock and remove
        // any stale `.lock` files left behind by an interrupted Git command.
        let index_paths: Vec<PathBuf> = {
            // Keep the paths until recovery succeeds, including on an I/O error.
            let indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
            indexes.iter().cloned().collect()
        };
        for index_path in index_paths {
            remove_if_exists(&index_lock_path(&index_path))?;
            remove_if_exists(&index_path)?;
        }

        // Remove stale temporary metadata files and validate persisted session
        // review state so subsequent operations start from a consistent state.
        let session_dirs: Vec<PathBuf> = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions.iter().cloned().collect()
        };
        let mut missing = Vec::new();
        for session_dir in session_dirs {
            if !session_dir.exists() {
                missing.push(session_dir);
                continue;
            }
            cleanup_and_validate_session_dir(&session_dir)?;
        }
        if !missing.is_empty() {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            for dir in missing {
                sessions.remove(&dir);
            }
        }
        #[cfg(test)]
        self.poison_recoveries.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn note_index(&self, path: &Path) {
        let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
        indexes.insert(path.to_path_buf());
    }

    fn note_session(&self, dir: &Path) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.insert(dir.to_path_buf());
    }
}

/// Per-session recordings under the app's data directory. Operations serialize
/// per repository so distinct repositories can snapshot and query concurrently.
pub struct Store {
    root: PathBuf,
    repos: Arc<Mutex<HashMap<PathBuf, Arc<RepoLock>>>>,
    scope: Option<OnceLock<RepoLockGuard>>,
}

impl Clone for Store {
    fn clone(&self) -> Self {
        // A clone may escape the callback or be sent to another thread.
        Self {
            root: self.root.clone(),
            repos: Arc::clone(&self.repos),
            scope: None,
        }
    }
}

static STORE: OnceLock<Store> = OnceLock::new();

/// Install the app's store once, at `data_dir/checkpoints`.
pub fn init(root: PathBuf) {
    let _ = STORE.set(Store::new(root));
}

pub fn store() -> Option<&'static Store> {
    STORE.get()
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            repos: Arc::new(Mutex::new(HashMap::new())),
            scope: None,
        }
    }

    /// The first repository access identifies the lock to keep until the
    /// callback returns or unwinds. In particular, capture and begin/finish
    /// form one operation even though this interface does not take a cwd.
    pub fn exclusive<T>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut scoped = self.clone();
        scoped.scope = Some(OnceLock::new());
        operation(&scoped)
    }

    /// Runs `operation` while holding the re-entrant lock for `cwd`'s repository.
    pub fn exclusive_for<T>(
        &self,
        cwd: &str,
        operation: impl FnOnce(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = self.lock_cwd_best_effort(cwd, None)?;
        operation(self)
    }

    fn repo_lock_for_key(&self, key: PathBuf) -> Arc<RepoLock> {
        let (mut repos, was_poisoned) = match self.repos.lock() {
            Ok(guard) => (guard, false),
            Err(poisoned) => (poisoned.into_inner(), true),
        };
        if was_poisoned {
            for lock in repos.values() {
                let mut state = lock.state.lock().unwrap_or_else(|e| e.into_inner());
                state.poisoned = true;
            }
            self.repos.clear_poison();
        }
        Arc::clone(repos.entry(key).or_default())
    }

    fn lock_key(&self, key: PathBuf, session_id: Option<&str>) -> Result<RepoLockGuard, String> {
        let lock = self.repo_lock_for_key(key);
        let guard = lock.acquire()?;
        if let Some(scope) = &self.scope {
            scope.get_or_init(|| guard.clone());
        }
        if let Some(id) = session_id {
            guard.lock.note_session(&self.session_dir(id));
        }
        Ok(guard)
    }

    fn lock_path(&self, root: &Path, session_id: Option<&str>) -> Result<RepoLockGuard, String> {
        self.lock_key(repo_lock_key(root), session_id)
    }

    fn lock_cwd_best_effort(
        &self,
        cwd: &str,
        session_id: Option<&str>,
    ) -> Result<RepoLockGuard, String> {
        let key = repo_lock_key_for_cwd(cwd);
        self.lock_key(key, session_id)
    }

    #[cfg(test)]
    fn snapshot_counts(&self, cwd: &str) -> (usize, usize) {
        let key = repo_lock_key_for_cwd(cwd);
        let lock = self.repo_lock_for_key(key);
        (
            lock.cold_snapshots.load(Ordering::Relaxed),
            lock.warm_snapshots.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    fn poison_recovery_count(&self, cwd: &str) -> usize {
        let key = repo_lock_key_for_cwd(cwd);
        let lock = self.repo_lock_for_key(key);
        lock.poison_recoveries.load(Ordering::Relaxed)
    }

    fn session_dir(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id)
    }

    /// Successful structured edits by this session's running turn.
    pub fn capture(&self, session_id: &str, cwd: &str, paths: &[String]) -> Result<(), String> {
        validate_id(session_id, "session")?;
        if paths.is_empty() && self.scope.is_none() {
            return Ok(());
        }
        let _guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        if paths.is_empty() {
            return Ok(());
        }
        self.capture_turn_paths(session_id, cwd, paths).map(|_| ())
    }

    pub fn status(&self, session_id: &str, cwd: &str) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        let _guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        Ok(self.turn_status(session_id, cwd)?.unwrap_or_default())
    }

    /// A presentation-only read, without persisting newly resolved paths.
    pub fn status_readonly(&self, session_id: &str, cwd: &str) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        let _guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        Ok(self
            .turn_status_inner(session_id, cwd, false)?
            .unwrap_or_default())
    }

    /// Native UI handles and desktop UUIDs can name the same conversation.
    /// Read its newest recording in place, without migrating either directory.
    pub fn status_readonly_aliases(
        &self,
        session_ids: &[String],
        cwd: &str,
    ) -> Result<CheckpointStatus, String> {
        for id in session_ids {
            validate_id(id, "session")?;
        }
        let _guard = self.lock_cwd_best_effort(cwd, None)?;
        let latest = session_ids
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                let modified = std::fs::metadata(self.session_dir(id).join("turn-review.json"))
                    .ok()?
                    .modified()
                    .ok()?;
                Some((modified, std::cmp::Reverse(index), id))
            })
            .max_by_key(|(modified, index, _)| (*modified, *index));
        latest.map_or_else(
            || Ok(CheckpointStatus::default()),
            |(_, _, id)| self.status_readonly(id, cwd),
        )
    }

    pub fn file_diff(
        &self,
        session_id: &str,
        cwd: &str,
        relative: &str,
    ) -> Result<crate::scm::FileDiff, String> {
        validate_id(session_id, "session")?;
        let _guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        self.turn_file_diff(session_id, cwd, relative)?
            .ok_or_else(|| "Session changes are no longer available".into())
    }

    pub fn undo(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        let _guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        Ok(self
            .undo_turn(session_id, cwd, relative)?
            .unwrap_or_default())
    }

    pub fn keep(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<CheckpointStatus, String> {
        validate_id(session_id, "session")?;
        let _guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        Ok(self
            .keep_turn(session_id, cwd, relative)?
            .unwrap_or_default())
    }

    pub fn forget(&self, session_id: &str) -> Result<(), String> {
        validate_id(session_id, "session")?;
        let keys = self.session_repo_lock_keys(session_id);
        let mut guards = Vec::with_capacity(keys.len());
        for key in keys {
            guards.push(self.lock_key(key, Some(session_id))?);
        }
        self.forget_turns(session_id)?;
        let dir = self.session_dir(session_id);
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
        }
        drop(guards);
        Ok(())
    }

    fn session_repo_lock_keys(&self, session_id: &str) -> BTreeSet<PathBuf> {
        let dir = self.session_dir(session_id);
        let mut keys = BTreeSet::new();
        if let Ok(Some(review)) = read_review(&dir) {
            let target = if !review.repo.is_empty() {
                review.repo
            } else {
                review.cwd
            };
            if !target.is_empty() {
                keys.insert(repo_lock_key(Path::new(&target)));
            }
        }
        let history = dir.join("turns");
        if let Ok(entries) = std::fs::read_dir(history) {
            for entry in entries.flatten() {
                if let Ok(bytes) = std::fs::read(entry.path()) {
                    if let Ok(saved) = serde_json::from_slice::<SavedTurn>(&bytes) {
                        let target = if !saved.repo.is_empty() {
                            saved.repo
                        } else {
                            saved.cwd
                        };
                        if !target.is_empty() {
                            keys.insert(repo_lock_key(Path::new(&target)));
                        }
                    }
                }
            }
        }
        keys
    }

    pub fn begin_turn(&self, session_id: &str, cwd: &str, id: &str) -> Result<(), String> {
        validate_id(session_id, "session")?;
        validate_id(id, "turn")?;
        let root = std::fs::canonicalize(project_root(cwd)?).map_err(|e| e.to_string())?;
        let guard = self.lock_path(&root, Some(session_id))?;
        let discovered = run_git(&root, &["rev-parse", "--show-toplevel"]);
        if let Err(error) = &discovered {
            if error.contains("not a git repository")
                && read_review(&self.session_dir(session_id))?.is_none()
            {
                // Folders without Git have no recorded review.
                return Ok(());
            }
        }
        let dir = self.session_dir(session_id);
        let mut review = read_review(&dir)?
            .filter(|saved| saved.cwd == path_to_js(&root))
            .unwrap_or(TurnReview {
                cwd: path_to_js(&root),
                repo: String::new(),
                active: None,
                latest: None,
            });
        let pending = review
            .active
            .clone()
            .filter(|turn| turn.before.is_some() && turn.error.is_none());
        if let Some(pending) = &pending {
            // A reload can interrupt checkpoint completion after the provider
            // already wrote files. Continue from that original boundary.
            self.finish_turn(session_id, cwd, &pending.id)?;
            review = read_review(&dir)?.ok_or("Missing continued turn review")?;
        }
        // Work the previous turn left pending keeps its original contents in
        // this turn's baseline, so the review covers the session until it is
        // kept, undone or committed. Every other file starts fresh.
        let carried = if pending.is_none() {
            self.pending_baseline(session_id, cwd, &review)
        } else {
            Carried::default()
        };
        let mut turn = RecordedTurn {
            id: id.into(),
            before: pending.as_ref().and_then(|turn| turn.before.clone()),
            after: None,
            head: if let Some(pending) = &pending {
                pending.head.clone()
            } else {
                run_git(&root, &["rev-parse", "--verify", "HEAD"])
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
            },
            shared: pending.as_ref().is_some_and(|turn| turn.shared) || carried.shared,
            owner: Some(TurnOwner::current()),
            error: None,
            dismissed: BTreeSet::new(),
            edited: pending
                .as_ref()
                .map(|turn| turn.edited.clone())
                .unwrap_or_else(|| carried.edited.clone()),
        };
        // Publish the pending state first. A failed baseline must not leave the
        // previous turn's card underneath the new response.
        review.active = Some(turn.clone());
        write_review(&dir, &review)?;
        let capture = (|| {
            review.repo = String::from_utf8(discovered?)
                .map_err(|e| e.to_string())?
                .trim_end_matches(['\r', '\n'])
                .to_string();
            // Shared checkouts can include another session's writes. Keep the
            // recorded diff exact, but never offer to restore those turns.
            for (other_dir, mut other) in self.active_turns(&root, session_id)? {
                turn.shared = true;
                if let Some(active) = other.active.as_mut() {
                    active.shared = true;
                }
                write_review(&other_dir, &other)?;
            }
            let reference = turn_ref(session_id, id, "before");
            if let Some(before) = &turn.before {
                run_git(&root, &["update-ref", &reference, before])?;
                Ok(before.clone())
            } else {
                let fresh = capture_workspace(&self.root, &guard.lock, &root, &reference)?;
                if carried.files.is_empty() {
                    Ok(fresh)
                } else {
                    overlay_baseline(&root, &fresh, &carried.files, &reference)
                }
            }
        })();
        match capture {
            Ok(oid) => turn.before = Some(oid),
            Err(error) => turn.error = Some(error),
        }
        review.active = Some(turn.clone());
        write_review(&dir, &review)?;
        match turn.error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn finish_turn(&self, session_id: &str, cwd: &str, id: &str) -> Result<(), String> {
        validate_id(session_id, "session")?;
        validate_id(id, "turn")?;
        let guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        let dir = self.session_dir(session_id);
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(());
        };
        let Some(mut turn) = review.active.take().filter(|turn| turn.id == id) else {
            return Ok(());
        };
        if turn.before.is_some() {
            match capture_workspace(
                &self.root,
                &guard.lock,
                Path::new(&review.cwd),
                &turn_ref(session_id, id, "after"),
            ) {
                Ok(oid) => turn.after = Some(oid),
                Err(error) => turn.error = Some(error),
            }
        }
        let error = turn.error.clone();
        write_json(
            &dir.join("turns").join(format!("{id}.json")),
            &SavedTurn {
                cwd: review.cwd.clone(),
                repo: review.repo.clone(),
                turn: turn.clone(),
            },
        )?;
        review.latest = Some(turn);
        write_review(&dir, &review)?;
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The previous turn's still-pending files with their contents before it,
    /// as its review shows them: not kept, undone or committed.
    fn pending_baseline(&self, session_id: &str, cwd: &str, review: &TurnReview) -> Carried {
        let Some(previous) = review.latest.as_ref().filter(|_| review.active.is_none()) else {
            return Carried::default();
        };
        let Ok(Some(status)) = self.turn_status_inner(session_id, cwd, false) else {
            return Carried::default();
        };
        let pending: HashSet<_> = status.files.iter().map(|f| f.relative.as_str()).collect();
        let Ok(recorded) = changes(Path::new(&review.cwd), previous) else {
            return Carried::default();
        };
        let files: Vec<_> = recorded
            .into_iter()
            .filter(|change| pending.contains(change.relative.as_str()))
            .map(|change| (change.relative, change.before))
            .collect();
        Carried {
            shared: previous.shared && !files.is_empty(),
            edited: previous
                .edited
                .iter()
                .filter(|path| pending.contains(path.as_str()))
                .cloned()
                .collect(),
            files,
        }
    }

    fn capture_turn_paths(
        &self,
        session_id: &str,
        cwd: &str,
        paths: &[String],
    ) -> Result<bool, String> {
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(false);
        };
        let Some(active) = review.active.as_mut() else {
            // Late tool events must not change the last completed turn.
            return Ok(true);
        };
        let workspace = project_root(cwd)?;
        let mut dirty = false;
        for path in paths {
            if let Ok(relative) = resolve_edit_path(&workspace, Path::new(&review.cwd), path) {
                dirty |= active.edited.insert(relative);
            }
        }
        if dirty {
            write_review(&self.session_dir(session_id), &review)?;
        }
        Ok(true)
    }

    /// Repair the interrupted-turn state left by versions that replaced its
    /// baseline on Continue. Only transcript-confirmed edits can be recovered.
    pub fn recover_orphaned_turn(
        &self,
        session_id: &str,
        cwd: &str,
        paths: &[String],
    ) -> Result<(), String> {
        validate_id(session_id, "session")?;
        if paths.is_empty() {
            return Ok(());
        }
        let _guard = self.lock_cwd_best_effort(cwd, Some(session_id))?;
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(());
        };
        if review.active.is_some() {
            return Ok(());
        }
        let turn = completed_turn(&review)?;
        let root = Path::new(&review.cwd);
        if !turn.edited.is_empty() || !changes(root, turn)?.is_empty() {
            return Ok(());
        }
        let workspace = project_root(cwd)?;
        let edited: BTreeSet<_> = paths
            .iter()
            .filter_map(|path| resolve_edit_path(&workspace, root, path).ok())
            .collect();
        if edited.is_empty() {
            return Ok(());
        }
        let prefix = format!("refs/monocode/checkpoints/{session_id}/");
        let refs = run_git(
            root,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname) %(objectname)",
                &prefix,
            ],
        )?;
        let refs: Vec<_> = String::from_utf8_lossy(&refs)
            .lines()
            .filter_map(|line| {
                line.split_once(' ')
                    .map(|(name, oid)| (name.to_string(), oid.to_string()))
            })
            .collect();
        let names: HashSet<_> = refs.iter().map(|(name, _)| name.as_str()).collect();
        let dir = self.session_dir(session_id);
        for (reference, before) in &refs {
            let Some(id) = reference
                .strip_prefix(&prefix)
                .and_then(|name| name.strip_suffix("/before"))
            else {
                continue;
            };
            if id == turn.id
                || names.contains(turn_ref(session_id, id, "after").as_str())
                || dir.join("turns").join(format!("{id}.json")).exists()
            {
                continue;
            }
            validate_id(id, "turn")?;
            let mut recovered = turn.clone();
            recovered.before = Some(before.clone());
            recovered.edited = edited.clone();
            // The orphan lost its original HEAD and overlap metadata. Review
            // remains available, but recovery must never make Undo available.
            recovered.head = None;
            recovered.shared = true;
            if !changes(root, &recovered)?
                .iter()
                .any(|change| edited.contains(&change.relative))
            {
                continue;
            }
            let mut archived = recovered.clone();
            archived.id = id.into();
            for saved in [archived, recovered.clone()] {
                write_json(
                    &dir.join("turns").join(format!("{}.json", saved.id)),
                    &SavedTurn {
                        cwd: review.cwd.clone(),
                        repo: review.repo.clone(),
                        turn: saved,
                    },
                )?;
            }
            review.latest = Some(recovered);
            return write_review(&dir, &review);
        }
        Ok(())
    }

    fn matching_turn_review(
        &self,
        session_id: &str,
        cwd: &str,
    ) -> Result<Option<TurnReview>, String> {
        let Some(review) = read_review(&self.session_dir(session_id))? else {
            return Ok(None);
        };
        let root = std::fs::canonicalize(project_root(cwd)?).map_err(|e| e.to_string())?;
        Ok((review.cwd == path_to_js(&root)).then_some(review))
    }

    fn active_turns(
        &self,
        root: &Path,
        except: &str,
    ) -> Result<Vec<(PathBuf, TurnReview)>, String> {
        let root = review_comparison_path(root);
        let mut active = Vec::new();
        if !self.root.exists() {
            return Ok(active);
        }
        for entry in std::fs::read_dir(&self.root).map_err(|e| e.to_string())? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            };
            let name = entry.file_name();
            if name == except || name.to_string_lossy().starts_with('.') {
                continue;
            }
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if let Ok(Some(review)) = read_review(&entry.path()) {
                let other = review_comparison_path(Path::new(&review.cwd));
                // A turn whose process exited never finishes; it must not
                // mark this checkout's later turns as shared.
                let running = review
                    .active
                    .as_ref()
                    .is_some_and(|turn| turn.owner.as_ref().is_some_and(TurnOwner::running));
                if running && (root.starts_with(&other) || other.starts_with(&root)) {
                    active.push((entry.path(), review));
                }
            }
        }
        Ok(active)
    }

    fn turn_status(&self, session_id: &str, cwd: &str) -> Result<Option<CheckpointStatus>, String> {
        self.turn_status_inner(session_id, cwd, true)
    }

    fn turn_status_inner(
        &self,
        session_id: &str,
        cwd: &str,
        persist_resolved: bool,
    ) -> Result<Option<CheckpointStatus>, String> {
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let turn = completed_turn(&review)?;
        let root = PathBuf::from(&review.cwd);
        let head = run_git(&root, &["rev-parse", "--verify", "HEAD"])
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string());
        let recorded = changes(&root, turn)?;
        let mut resolved = resolved_turn_paths(&root, turn, &recorded, head.as_deref())?;
        // Discarded outside the app, as from the changes panel: the file is
        // back to its contents before the session, so nothing is pending.
        resolved.extend(
            recorded
                .iter()
                .filter(|change| {
                    !turn.dismissed.contains(&change.relative)
                        && !resolved.contains(&change.relative)
                        && reverted(&root, change)
                })
                .map(|change| change.relative.clone())
                .collect::<Vec<_>>(),
        );
        if !resolved.is_empty() {
            // Dismiss accepted work durably so later edits cannot resurrect
            // this turn's card. Its saved snapshots remain available to review.
            review.latest.as_mut().unwrap().dismissed.extend(resolved);
            if persist_resolved {
                write_review(&self.session_dir(session_id), &review)?;
            }
        }
        let turn = completed_turn(&review)?;
        let can_restore =
            !turn.shared && head == turn.head && self.active_turns(&root, session_id)?.is_empty();
        let files = recorded
            .into_iter()
            .filter(|change| !turn.dismissed.contains(&change.relative))
            .filter(|change| !turn.shared || turn.edited.contains(&change.relative))
            .map(|change| {
                let undoable = can_restore && restorable(&root, &change);
                CheckpointFile {
                    path: path_to_js(&root.join(&change.relative)),
                    relative: change.relative,
                    status: change.status,
                    additions: change.additions,
                    deletions: change.deletions,
                    exact: true,
                    undoable,
                }
            })
            .collect();
        Ok(Some(CheckpointStatus { files }))
    }

    fn turn_file_diff(
        &self,
        session_id: &str,
        cwd: &str,
        relative: &str,
    ) -> Result<Option<crate::scm::FileDiff>, String> {
        let Some(review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let turn = completed_turn(&review)?;
        let root = Path::new(&review.cwd);
        let relative = resolve_turn_path(relative)?;
        let change = changes(root, turn)?
            .into_iter()
            .find(|change| change.relative == relative)
            .ok_or("This file did not change during the recorded turn")?;
        let original = read_blob(root, change.before.as_ref())?;
        let current = read_blob(root, change.after.as_ref())?;
        let too_large =
            matches!(original, FileState::Skipped) || matches!(current, FileState::Skipped);
        let binary = state_is_binary(&original) || state_is_binary(&current);
        let (original, current) = if too_large || binary {
            (String::new(), String::new())
        } else {
            (state_text(original), state_text(current))
        };
        Ok(Some(crate::scm::FileDiff {
            path: path_to_js(&root.join(&relative)),
            relative,
            status: change.status,
            original,
            current,
            binary,
            too_large,
        }))
    }

    fn keep_turn(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<Option<CheckpointStatus>, String> {
        let Some(mut review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let recorded = completed_turn(&review)?;
        let root = Path::new(&review.cwd);
        let dismissed = match relative {
            Some(relative) => vec![resolve_turn_path(relative)?],
            None => changes(root, recorded)?
                .into_iter()
                .map(|change| change.relative)
                .collect(),
        };
        review.latest.as_mut().unwrap().dismissed.extend(dismissed);
        write_review(&self.session_dir(session_id), &review)?;
        self.turn_status(session_id, cwd)
    }

    fn undo_turn(
        &self,
        session_id: &str,
        cwd: &str,
        relative: Option<&str>,
    ) -> Result<Option<CheckpointStatus>, String> {
        let Some(review) = self.matching_turn_review(session_id, cwd)? else {
            return Ok(None);
        };
        let status = self.turn_status(session_id, cwd)?.unwrap();
        let root = Path::new(&review.cwd);
        let relative = relative.map(resolve_turn_path).transpose()?;
        let selected: Vec<_> = status
            .files
            .iter()
            .filter(|file| {
                relative
                    .as_ref()
                    .is_none_or(|relative| *relative == file.relative)
            })
            .collect();
        if selected.iter().any(|file| !file.undoable) {
            return Err("Cannot safely undo this turn: the workspace was shared, the branch moved, or a recorded file changed afterward".into());
        }
        let turn = completed_turn(&review)?;
        let selected: HashSet<_> = selected.iter().map(|file| file.relative.as_str()).collect();
        let changes: Vec<_> = changes(root, turn)?
            .into_iter()
            .filter(|change| selected.contains(change.relative.as_str()))
            .collect();
        // Validate all paths again before restoring any, preserving later edits
        // and refusing symlink traversal. The user's Git index is never reset.
        if changes.iter().any(|change| !restorable(root, change)) {
            return Err("Cannot safely undo: a recorded file changed after the checkpoint".into());
        }
        for change in changes {
            if change.before.is_some() {
                run_git(
                    root,
                    &[
                        "restore",
                        "--source",
                        turn.before.as_deref().unwrap(),
                        "--worktree",
                        "--",
                        &change.relative,
                    ],
                )?;
            } else {
                std::fs::remove_file(root.join(&change.relative)).map_err(|e| e.to_string())?;
            }
        }
        self.keep_turn(session_id, cwd, relative.as_deref())
    }

    fn forget_turns(&self, session_id: &str) -> Result<(), String> {
        let dir = self.session_dir(session_id);
        let mut repos = BTreeSet::new();
        if let Some(review) = read_review(&dir)? {
            repos.insert(review.repo);
        }
        let history = dir.join("turns");
        if history.exists() {
            for entry in std::fs::read_dir(history).map_err(|e| e.to_string())? {
                let saved: SavedTurn = serde_json::from_slice(
                    &std::fs::read(entry.map_err(|e| e.to_string())?.path())
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                repos.insert(saved.repo);
            }
        }
        let prefix = format!("refs/monocode/checkpoints/{session_id}/");
        for repo in repos {
            if !Path::new(&repo).is_dir() {
                continue;
            }
            let refs = run_git(
                Path::new(&repo),
                &["for-each-ref", "--format=%(refname)", &prefix],
            )?;
            for reference in String::from_utf8_lossy(&refs)
                .lines()
                .filter(|reference| reference.starts_with(&prefix))
            {
                run_git(Path::new(&repo), &["update-ref", "-d", reference])?;
            }
        }
        Ok(())
    }
}

fn review_comparison_path(path: &Path) -> PathBuf {
    // path_to_js replaces Windows separators, including in canonical verbatim
    // paths. Restore native separators before comparing path components.
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    } else {
        path.to_path_buf()
    }
}

fn completed_turn(review: &TurnReview) -> Result<&RecordedTurn, String> {
    let turn = review
        .active
        .as_ref()
        .or(review.latest.as_ref())
        .ok_or("No recorded turn is available")?;
    if let Some(error) = &turn.error {
        return Err(format!("Could not record workspace changes: {error}"));
    }
    if review.active.is_some() {
        return Err("The turn ended without a final workspace checkpoint".into());
    }
    if turn.before.is_none() || turn.after.is_none() {
        return Err("The turn's workspace checkpoints are incomplete".into());
    }
    Ok(turn)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedTurn {
    id: String,
    before: Option<String>,
    after: Option<String>,
    head: Option<String>,
    shared: bool,
    /// The process recording the active turn. Older recordings have none and
    /// count as abandoned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<TurnOwner>,
    error: Option<String>,
    #[serde(default)]
    dismissed: BTreeSet<String>,
    /// Files reported by this session's successful structured edit tools.
    /// Older shared snapshots have no attribution evidence and stay out of the card.
    #[serde(default)]
    edited: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct TurnOwner {
    pid: u32,
    /// Tells this launch apart from an earlier process that had the same pid.
    launch: String,
}

impl TurnOwner {
    fn current() -> Self {
        Self {
            pid: std::process::id(),
            launch: launch_id().to_owned(),
        }
    }

    fn running(&self) -> bool {
        if self.pid == std::process::id() {
            return self.launch == launch_id();
        }
        process_running(self.pid)
    }
}

fn launch_id() -> &'static str {
    static LAUNCH: OnceLock<String> = OnceLock::new();
    LAUNCH.get_or_init(new_turn_id)
}

#[cfg(unix)]
fn process_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 only checks that the process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Without a cheap check, another process's turn stays shared.
#[cfg(not(unix))]
fn process_running(_pid: u32) -> bool {
    true
}

#[derive(Serialize, Deserialize)]
struct TurnReview {
    cwd: String,
    repo: String,
    active: Option<RecordedTurn>,
    latest: Option<RecordedTurn>,
}

#[derive(Serialize, Deserialize)]
struct SavedTurn {
    cwd: String,
    repo: String,
    turn: RecordedTurn,
}

#[derive(Clone, PartialEq, Eq)]
struct Blob {
    mode: String,
    oid: String,
}

struct Change {
    relative: String,
    before: Option<Blob>,
    after: Option<Blob>,
    status: String,
    additions: i64,
    deletions: i64,
}

fn turn_ref(session: &str, turn: &str, side: &str) -> String {
    format!("refs/monocode/checkpoints/{session}/{turn}/{side}")
}

// Git's NUL-delimited output already contains literal paths. Never trim them
// or interpret rename notation: those characters can be part of a filename.
fn resolve_turn_path(relative: &str) -> Result<String, String> {
    if relative.is_empty()
        || relative.contains('\0')
        || Path::new(relative).is_absolute()
        || Path::new(relative)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        || relative
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".." | ".git"))
    {
        return Err("Invalid checkpoint path".into());
    }
    Ok(relative.into())
}

fn resolve_edit_path(workspace: &Path, root: &Path, path: &str) -> Result<String, String> {
    let path = expand_home(Path::new(path));
    let relative = if path.is_absolute() {
        let relative = path
            .strip_prefix(workspace)
            .or_else(|_| path.strip_prefix(root))
            .map_err(|_| "Path is outside the project")?;
        path_to_js(relative)
    } else {
        path_to_js(&path)
    };
    resolve_turn_path(&relative)
}

fn git_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .args(["--no-pager", "-C"])
        .arg(root)
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("PATH", crate::scm::shell::cached_gui_search_path());
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        command.env_remove(name);
    }
    command
}

fn checked_output(command: &mut Command) -> Result<Vec<u8>, String> {
    let output = command.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(output.stdout)
}

fn checked_output_with_stdin(command: &mut Command, stdin_bytes: &[u8]) -> Result<Vec<u8>, String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let stdin = child.stdin.take();
    let output = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            if let Some(mut pipe) = stdin {
                let _ = pipe.write_all(stdin_bytes);
            }
        });
        let result = child.wait_with_output().map_err(|e| e.to_string());
        let _ = writer.join();
        result
    })?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(output.stdout)
}

fn run_git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    checked_output(&mut git_command(root, args))
}

fn index_lock_path(index: &Path) -> PathBuf {
    let mut path = index.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

fn remove_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn cleanup_and_validate_session_dir(dir: &Path) -> Result<(), String> {
    remove_if_exists(&dir.join("turn-review.json.tmp"))?;
    let turns_dir = dir.join("turns");
    if let Ok(entries) = std::fs::read_dir(&turns_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".json.tmp") {
                remove_if_exists(&entry.path())?;
            }
        }
    }
    let Ok(Some(mut review)) = read_review(dir) else {
        return Ok(());
    };
    if review.cwd.is_empty() {
        return Ok(());
    }
    let mut needs_write = false;
    if let Some(active) = review.active.as_mut() {
        if validate_id(&active.id, "turn").is_ok()
            && active.before.is_none()
            && active.error.is_none()
            && active.owner.as_ref().is_some_and(TurnOwner::running)
        {
            // A thread in this process panicked after publishing a pending
            // active turn and before finishing baseline capture. Mark it
            // interrupted so callers see an explicit error and never fall back
            // to an older turn's card.
            active.error = Some("Checkpoint interrupted while recovering lock".into());
            needs_write = true;
        }
    }
    if needs_write {
        write_review(dir, &review)?;
    }
    Ok(())
}

fn private_index_path(store_root: &Path, root: &Path) -> PathBuf {
    let normalized = path_to_js(&review_comparison_path(root));
    let digest = format!("{:x}", Sha256::digest(normalized.as_bytes()));
    store_root.join(".indexes").join(format!("{digest}.index"))
}

fn repo_lock_key_for_cwd(cwd: &str) -> PathBuf {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return PathBuf::from(trimmed);
    }
    let expanded = expand_home(Path::new(trimmed));
    repo_lock_key(&expanded)
}

fn repo_lock_key(root: &Path) -> PathBuf {
    let normalized = review_comparison_path(root);
    let start = std::fs::canonicalize(&normalized).unwrap_or(normalized);
    discover_git_common_dir(&start).unwrap_or(start)
}

fn discover_git_common_dir(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some(std::fs::canonicalize(&dot_git).unwrap_or(dot_git));
        }
        if meta.is_file() {
            let Ok(text) = std::fs::read_to_string(&dot_git) else {
                continue;
            };
            let Some(raw) = text
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("gitdir:"))
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            let git_dir = {
                let candidate = Path::new(raw);
                if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    dir.join(candidate)
                }
            };
            let git_dir = std::fs::canonicalize(&git_dir).unwrap_or(git_dir);
            if let Ok(common_raw) = std::fs::read_to_string(git_dir.join("commondir")) {
                let common_trimmed = common_raw.trim();
                if !common_trimmed.is_empty() {
                    let common_path = {
                        let candidate = Path::new(common_trimmed);
                        if candidate.is_absolute() {
                            candidate.to_path_buf()
                        } else {
                            git_dir.join(candidate)
                        }
                    };
                    return Some(std::fs::canonicalize(&common_path).unwrap_or(common_path));
                }
            }
            return Some(git_dir);
        }
    }
    None
}

#[cfg(unix)]
fn bytes_to_path(bytes: &[u8]) -> Option<&Path> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    Some(Path::new(OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: &[u8]) -> Option<&Path> {
    std::str::from_utf8(bytes).ok().map(Path::new)
}

struct PrivateIndex(PathBuf);
impl Drop for PrivateIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(index_lock_path(&self.0));
    }
}

fn capture_workspace(
    store_root: &Path,
    repo_lock: &RepoLock,
    root: &Path,
    reference: &str,
) -> Result<String, String> {
    if run_git(root, &["config", "--bool", "core.sparseCheckout"])
        .ok()
        .is_some_and(|bytes| bytes.starts_with(b"true"))
    {
        return Err("Workspace checkpoints are unavailable for sparse checkouts".into());
    }
    let index_path = private_index_path(store_root, root);
    if let Some(parent) = index_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    repo_lock.note_index(&index_path);
    let lock_path = index_lock_path(&index_path);
    remove_if_exists(&lock_path)?;

    let has_head = run_git(root, &["rev-parse", "--verify", "HEAD"]).is_ok();
    if index_path.is_file() {
        match capture_with_index(root, &index_path, reference, has_head, false) {
            Ok(commit) => {
                #[cfg(test)]
                repo_lock.warm_snapshots.fetch_add(1, Ordering::Relaxed);
                return Ok(commit);
            }
            Err(_) => {
                // Rebuild a corrupt or incompatible private index cleanly from
                // HEAD/empty without touching the user's real Git index.
                let _ = remove_if_exists(&lock_path);
                let _ = remove_if_exists(&index_path);
            }
        }
    }
    let result = capture_with_index(root, &index_path, reference, has_head, true);
    if result.is_err() {
        let _ = remove_if_exists(&lock_path);
    } else {
        #[cfg(test)]
        repo_lock.cold_snapshots.fetch_add(1, Ordering::Relaxed);
    }
    result
}

fn capture_with_index(
    root: &Path,
    index_path: &Path,
    reference: &str,
    has_head: bool,
    rebuild: bool,
) -> Result<String, String> {
    let make_cmd = |args: &[&str]| {
        let full_args = [&["-c", "core.splitIndex=false"][..], args].concat();
        let mut cmd = git_command(root, &full_args);
        cmd.env("GIT_INDEX_FILE", index_path)
            .env("GIT_AUTHOR_NAME", "MonoCode")
            .env("GIT_AUTHOR_EMAIL", "checkpoint@monocode.local")
            .env("GIT_COMMITTER_NAME", "MonoCode")
            .env("GIT_COMMITTER_EMAIL", "checkpoint@monocode.local");
        cmd
    };
    let run = |args: &[&str]| checked_output(&mut make_cmd(args));
    let run_stdin =
        |args: &[&str], input: &[u8]| checked_output_with_stdin(&mut make_cmd(args), input);

    if rebuild {
        if has_head {
            run(&["read-tree", "HEAD"])?;
        } else {
            run(&["read-tree", "--empty"])?;
        }
    } else {
        sync_reused_index_ignores(root, has_head, &run, &run_stdin)?;
    }

    let durable = [
        "-c",
        "core.fsync=objects,reference",
        "-c",
        "core.fsyncMethod=fsync",
    ];
    run(&[durable.as_slice(), &["add", "-A", "--", "."]].concat())?;
    let tree = String::from_utf8(run(&[durable.as_slice(), &["write-tree"]].concat())?)
        .map_err(|e| e.to_string())?;
    let commit = String::from_utf8(run(&[
        durable.as_slice(),
        &[
            "commit-tree",
            tree.trim(),
            "-m",
            "MonoCode workspace checkpoint",
        ],
    ]
    .concat())?)
    .map_err(|e| e.to_string())?;
    run(&[
        durable.as_slice(),
        &["update-ref", reference, commit.trim()],
    ]
    .concat())?;
    Ok(commit.trim().to_string())
}

fn sync_reused_index_ignores(
    root: &Path,
    has_head: bool,
    run: &impl Fn(&[&str]) -> Result<Vec<u8>, String>,
    run_stdin: &impl Fn(&[&str], &[u8]) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    let cached_ignored = run(&[
        "ls-files",
        "--cached",
        "--ignored",
        "--exclude-standard",
        "-z",
        "--",
        ".",
    ])?;
    if !cached_ignored.is_empty() {
        let head_tracked: HashSet<Vec<u8>> = if has_head {
            run_git(
                root,
                &["ls-tree", "-r", "--name-only", "-z", "HEAD", "--", "."],
            )?
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| p.to_vec())
            .collect()
        } else {
            HashSet::new()
        };
        let mut to_remove = Vec::new();
        for path in cached_ignored.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            if !head_tracked.contains(path) {
                to_remove.extend_from_slice(path);
                to_remove.push(0);
            }
        }
        if !to_remove.is_empty() {
            run_stdin(
                &[
                    "rm",
                    "-f",
                    "-r",
                    "--cached",
                    "--quiet",
                    "--ignore-unmatch",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                &to_remove,
            )?;
        }
    }

    if has_head {
        let missing_from_index = run(&[
            "diff",
            "--cached",
            "--relative",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--diff-filter=D",
            "--name-only",
            "-z",
            "HEAD",
            "--",
            ".",
        ])?;
        if !missing_from_index.is_empty() {
            let mut to_add = Vec::new();
            for path in missing_from_index
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
            {
                if let Some(rel) = bytes_to_path(path) {
                    if let Ok(meta) = std::fs::symlink_metadata(root.join(rel)) {
                        if !meta.is_dir() {
                            to_add.extend_from_slice(path);
                            to_add.push(0);
                        }
                    }
                }
            }
            if !to_add.is_empty() {
                run_stdin(
                    &[
                        "-c",
                        "core.fsync=objects,reference",
                        "-c",
                        "core.fsyncMethod=fsync",
                        "add",
                        "-f",
                        "--pathspec-from-file=-",
                        "--pathspec-file-nul",
                    ],
                    &to_add,
                )?;
            }
        }
    }
    Ok(())
}

/// Files carried into a new turn's baseline from the turn before it.
#[derive(Default)]
struct Carried {
    files: Vec<(String, Option<Blob>)>,
    edited: BTreeSet<String>,
    shared: bool,
}

/// `fresh` with each carried file put back as it was before the session's
/// pending work: its earlier blob, or absent when the session created it.
fn overlay_baseline(
    root: &Path,
    fresh: &str,
    files: &[(String, Option<Blob>)],
    reference: &str,
) -> Result<String, String> {
    let index =
        PrivateIndex(std::env::temp_dir().join(format!("monocode-checkpoint-{}", unique_id())));
    let run = |args: &[&str]| {
        checked_output(
            git_command(root, args)
                .env("GIT_INDEX_FILE", &index.0)
                .env("GIT_AUTHOR_NAME", "MonoCode")
                .env("GIT_AUTHOR_EMAIL", "checkpoint@monocode.local")
                .env("GIT_COMMITTER_NAME", "MonoCode")
                .env("GIT_COMMITTER_EMAIL", "checkpoint@monocode.local"),
        )
    };
    run(&["read-tree", fresh])?;
    for (relative, blob) in files {
        match blob {
            Some(blob) => run(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("{},{},{relative}", blob.mode, blob.oid),
            ])?,
            None => run(&["update-index", "--force-remove", "--", relative])?,
        };
    }
    let durable = [
        "-c",
        "core.fsync=objects,reference",
        "-c",
        "core.fsyncMethod=fsync",
    ];
    let tree = String::from_utf8(run(&[durable.as_slice(), &["write-tree"]].concat())?)
        .map_err(|e| e.to_string())?;
    let commit = String::from_utf8(run(&[
        durable.as_slice(),
        &[
            "commit-tree",
            tree.trim(),
            "-m",
            "MonoCode workspace checkpoint",
        ],
    ]
    .concat())?)
    .map_err(|e| e.to_string())?;
    run(&[
        durable.as_slice(),
        &["update-ref", reference, commit.trim()],
    ]
    .concat())?;
    Ok(commit.trim().to_string())
}

fn changes(root: &Path, turn: &RecordedTurn) -> Result<Vec<Change>, String> {
    let before = turn.before.as_deref().ok_or("Missing turn baseline")?;
    let after = turn.after.as_deref().ok_or("Missing turn result")?;
    let args = [
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--no-abbrev",
        "-z",
    ];
    let raw = run_git(
        root,
        &[args.as_slice(), &["--raw", before, after, "--", "."]].concat(),
    )?;
    let numstat = run_git(
        root,
        &[args.as_slice(), &["--numstat", before, after, "--", "."]].concat(),
    )?;
    let mut stats = BTreeMap::new();
    for row in numstat
        .split(|byte| *byte == 0)
        .filter(|row| !row.is_empty())
    {
        let mut fields = row.splitn(3, |byte| *byte == b'\t');
        let additions = fields.next().ok_or("Invalid checkpoint line counts")?;
        let deletions = fields.next().ok_or("Invalid checkpoint line counts")?;
        let path = fields.next().ok_or("Invalid checkpoint path")?;
        let count = |bytes: &[u8]| -> Result<i64, String> {
            if bytes == b"-" {
                return Ok(0);
            }
            String::from_utf8_lossy(bytes)
                .parse()
                .map_err(|_| "Invalid checkpoint line counts".into())
        };
        stats.insert(path.to_vec(), (count(additions)?, count(deletions)?));
    }
    let mut records = raw.split(|byte| *byte == 0).filter(|row| !row.is_empty());
    let mut out = Vec::new();
    while let Some(header) = records.next() {
        let path = records.next().ok_or("Invalid checkpoint path")?;
        let fields: Vec<_> = std::str::from_utf8(header)
            .map_err(|e| e.to_string())?
            .split_whitespace()
            .collect();
        if fields.len() != 5 || !fields[0].starts_with(':') {
            return Err("Invalid checkpoint file status".into());
        }
        let blob = |mode: &str, oid: &str| {
            (mode != "000000").then(|| Blob {
                mode: mode.into(),
                oid: oid.into(),
            })
        };
        let (additions, deletions) = stats.remove(path).ok_or("Missing checkpoint line counts")?;
        out.push(Change {
            relative: String::from_utf8(path.to_vec()).map_err(|e| e.to_string())?,
            before: blob(&fields[0][1..], fields[2]),
            after: blob(fields[1], fields[3]),
            status: match fields[4] {
                "A" => "added",
                "D" => "deleted",
                _ => "modified",
            }
            .into(),
            additions,
            deletions,
        });
    }
    out.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(out)
}

fn resolved_turn_paths(
    root: &Path,
    turn: &RecordedTurn,
    recorded: &[Change],
    head: Option<&str>,
) -> Result<Vec<String>, String> {
    let Some(head) = head.filter(|head| Some(*head) != turn.head.as_deref()) else {
        return Ok(Vec::new());
    };
    if recorded
        .iter()
        .all(|change| turn.dismissed.contains(&change.relative))
    {
        return Ok(Vec::new());
    }
    let diff = [
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--name-only",
        "-z",
    ];
    let after = turn.after.as_deref().ok_or("Missing turn result")?;
    let differs_from_result =
        git_paths(root, &[diff.as_slice(), &[after, head, "--", "."]].concat())?;
    let mut pending = git_paths(root, &[diff.as_slice(), &[head, "--", "."]].concat())?;
    pending.extend(git_paths(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    )?);
    // A file is resolved when its recorded result is in HEAD, even if someone
    // edited it again, or when it is clean after a commit that included more edits.
    Ok(recorded
        .iter()
        .filter(|change| {
            !turn.dismissed.contains(&change.relative)
                && (!differs_from_result.contains(&change.relative)
                    || !pending.contains(&change.relative))
        })
        .map(|change| change.relative.clone())
        .collect())
}

fn git_paths(root: &Path, args: &[&str]) -> Result<HashSet<String>, String> {
    run_git(root, args)?
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8(path.to_vec()).map_err(|e| e.to_string()))
        .collect()
}

/// The file is back to its recorded baseline: absent when the session
/// created it, or a regular file with the earlier blob and mode.
fn reverted(root: &Path, change: &Change) -> bool {
    if path_contains_symlink(root, &change.relative) {
        return false;
    }
    workspace_matches(root, &change.relative, change.before.as_ref())
}

fn workspace_matches(root: &Path, relative: &str, blob: Option<&Blob>) -> bool {
    let path = root.join(relative);
    match (blob, std::fs::symlink_metadata(&path)) {
        (None, Err(error)) => error.kind() == std::io::ErrorKind::NotFound,
        (Some(blob), Ok(meta)) if meta.is_file() => {
            if !matches!(blob.mode.as_str(), "100644" | "100755") {
                return false;
            }
            let mode = if file_mode(&path).is_some_and(|mode| mode & 0o111 != 0) {
                "100755"
            } else {
                "100644"
            };
            mode == blob.mode
                && run_git(
                    root,
                    &["hash-object", &format!("--path={relative}"), "--", relative],
                )
                .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).trim() == blob.oid)
        }
        _ => false,
    }
}

fn restorable(root: &Path, change: &Change) -> bool {
    if path_contains_symlink(root, &change.relative)
        || [change.before.as_ref(), change.after.as_ref()]
            .into_iter()
            .flatten()
            .any(|blob| !matches!(blob.mode.as_str(), "100644" | "100755"))
    {
        return false;
    }
    workspace_matches(root, &change.relative, change.after.as_ref())
}

fn read_blob(root: &Path, blob: Option<&Blob>) -> Result<FileState, String> {
    let Some(blob) = blob else {
        return Ok(FileState::Missing);
    };
    if blob.mode == "160000" {
        return Ok(FileState::Contents(
            format!("Subproject commit {}\n", blob.oid).into_bytes(),
        ));
    }
    let size = run_git(root, &["cat-file", "-s", &blob.oid])?;
    let size: u64 = String::from_utf8_lossy(&size)
        .trim()
        .parse()
        .map_err(|_| "Invalid checkpoint blob size")?;
    if size > MAX_TEXT_FILE_BYTES {
        return Ok(FileState::Skipped);
    }
    Ok(FileState::Contents(run_git(
        root,
        &["cat-file", "blob", &blob.oid],
    )?))
}

fn read_review(dir: &Path) -> Result<Option<TurnReview>, String> {
    match std::fs::read(dir.join("turn-review.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn write_review(dir: &Path, review: &TurnReview) -> Result<(), String> {
    write_json(&dir.join("turn-review.json"), review)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let parent = path.parent().ok_or("Invalid checkpoint metadata path")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(tmp, path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn unique_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// A turn id for `begin_turn`.
pub fn new_turn_id() -> String {
    unique_id()
}

fn project_root(cwd: &str) -> Result<PathBuf, String> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return Err("cwd is required".into());
    }
    let root = expand_home(Path::new(trimmed));
    if !root.is_dir() {
        return Err(format!("{}: Not a directory", root.display()));
    }
    Ok(root)
}

fn validate_id(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!("Invalid {label} id"));
    }
    Ok(())
}

fn path_contains_symlink(root: &Path, relative: &str) -> bool {
    let mut current = root.to_path_buf();
    for part in relative.split('/') {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

#[cfg(unix)]
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.is_file() && !meta.file_type().is_symlink())
        .map(|meta| meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn file_mode(_path: &Path) -> Option<u32> {
    None
}

fn state_is_binary(state: &FileState) -> bool {
    matches!(state, FileState::Contents(bytes) if bytes.contains(&0))
}

fn state_text(state: FileState) -> String {
    match state {
        FileState::Contents(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        FileState::Missing | FileState::Skipped => String::new(),
    }
}
