//! The project's Git status, shared by the right panel and the title bar:
//! GitChangesPanel's `useDiffIndex`, useGitFileStatuses and
//! useProjectDiffStats over one off-thread reader. Reads never overlap; a
//! read requested meanwhile runs once the current one returns, and only a
//! changed snapshot notifies.
use gpui::{Context, EventEmitter, Task};
use monocode_core::scm::{self, DiffIndex, DiffStats};
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::pin,
    task::Poll,
    time::{Duration, Instant},
};

/// Without a file watcher, visible status polls on this interval.
const POLL: Duration = Duration::from_secs(2);
const RESUME_TTL: Duration = Duration::from_secs(30);
/// A burst of writes settles into one read this long after the last.
fn settle(elapsed: Duration) -> Duration {
    (elapsed * 2).clamp(Duration::from_millis(300), Duration::from_secs(1))
}
/// Watched status falls back to a quiet repair read only after this much
/// silence, in case an OS file event went missing.
const REPAIR: Duration = Duration::from_secs(120);

async fn wait_change_or_repair(
    changes: &async_channel::Receiver<()>,
    repair: impl Future<Output = ()>,
) -> Option<bool> {
    let mut recv = pin!(changes.recv());
    let mut repair = pin!(repair);
    std::future::poll_fn(|cx| match recv.as_mut().poll(cx) {
        Poll::Ready(Ok(())) => Poll::Ready(Some(true)),
        Poll::Ready(Err(_)) => Poll::Ready(None),
        Poll::Pending => match repair.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Some(false)),
            Poll::Pending => Poll::Pending,
        },
    })
    .await
}

/// A disk or Git change: Changes, History and the Explorer reread.
pub(crate) struct GitChanged;

/// Independent of Git status equality (e.g. a second new ignored file).
pub(crate) struct WorktreePaths(pub Option<Vec<PathBuf>>);
impl EventEmitter<WorktreePaths> for ProjectGit {}

#[derive(Default, Clone, PartialEq)]
pub(crate) struct StatusMap {
    pub files: HashMap<String, String>,
    pub dirs: HashMap<String, String>,
}
fn priority(status: &str) -> u8 {
    match status {
        "modified" => 3,
        "deleted" => 2,
        "added" | "untracked" => 1,
        _ => 0,
    }
}
/// useGitFileStatuses's `buildStatusMaps`: each folder takes its most
/// significant descendant status.
pub(crate) fn status_maps(index: &DiffIndex, root: &str) -> StatusMap {
    let mut map = StatusMap::default();
    for file in &index.files {
        map.files.insert(file.path.clone(), file.status.clone());
        let prio = priority(&file.status);
        if prio == 0 {
            continue;
        }
        let mut dir = parent(&file.path);
        while dir.len() > root.len() {
            let existing = map.dirs.get(dir).map_or(0, |s| priority(s));
            if prio <= existing {
                break;
            }
            map.dirs.insert(dir.to_owned(), file.status.clone());
            dir = parent(dir);
        }
    }
    map
}
fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

pub(crate) struct ProjectGit {
    /// The active session's working folder (its worktree, if it has one):
    /// Sidebar.tsx's `gitRoot`.
    project: String,
    pub root: String,
    pub index: Option<DiffIndex>,
    pub stats: Option<DiffStats>,
    pub statuses: StatusMap,
    /// Bumped on every observed change, for views that reread on it.
    pub epoch: u64,
    pub review_cache: crate::review::ReviewCache,
    pub(crate) diff_interest: std::sync::Arc<()>,
    reader: scm::StatusReader,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    last_read: Duration,
    refresh_sync: bool,
    versions: Option<HashMap<String, scm::FileDiffVersion>>,
    remembered: HashMap<String, (u64, DiffIndex)>,
    clock: u64,
    in_flight: bool,
    pending: bool,
    stats_loaded: Option<Instant>,
    /// Reads while status is visible: a file watcher, or a timer without one.
    poll: Option<Task<()>>,
    pub(crate) watching: bool,
}
impl EventEmitter<GitChanged> for ProjectGit {}
impl Drop for ProjectGit {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl ProjectGit {
    pub(crate) fn new(project: String, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            root: project.clone(),
            project: String::new(),
            index: None,
            stats: None,
            statuses: StatusMap::default(),
            epoch: 0,
            review_cache: Default::default(),
            diff_interest: Default::default(),
            reader: Default::default(),
            cancel: Default::default(),
            last_read: Duration::ZERO,
            refresh_sync: false,
            versions: None,
            remembered: HashMap::new(),
            clock: 0,
            in_flight: false,
            pending: false,
            stats_loaded: None,
            poll: None,
            watching: false,
        };
        this.set_project(project, cx);
        this
    }
    pub(crate) fn project(&self) -> &str {
        &self.project
    }
    pub(crate) fn available(&self) -> bool {
        !self.project.is_empty() && self.project != "~"
    }
    /// The first frame of a switch already shows the new checkout's last
    /// snapshot, never the previous one's files and actions.
    pub(crate) fn set_project(&mut self, project: String, cx: &mut Context<Self>) {
        if project == self.project {
            return;
        }
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.watching = false;
        self.project = project.clone();
        self.root = project.clone();
        self.index = self.remembered.get(&project).map(|(_, i)| i.clone());
        self.stats = self.index.as_ref().map(stats_of);
        self.statuses = self
            .index
            .as_ref()
            .map(|i| status_maps(i, &self.root))
            .unwrap_or_default();
        self.stats_loaded = None;
        self.versions = None;
        self.reader = Default::default();
        self.epoch += 1;
        cx.emit(GitChanged);
        cx.notify();
        self.warm_choices(cx);
        if self.poll.take().is_some() {
            // Watch the new checkout instead; this reads it straight away.
            self.set_polling(true, cx);
        } else {
            self.reload(cx);
        }
    }
    /// While the project's Git status is visible, read it again whenever the
    /// checkout or its Git directory changes on disk, and fall back to a quiet
    /// 120s repair check only after sustained silence. Without a file watcher,
    /// poll every 2s instead (without running a second repair timer).
    pub(crate) fn set_polling(&mut self, polling: bool, cx: &mut Context<Self>) {
        if polling == self.poll.is_some() {
            return;
        }
        if !polling {
            self.poll = None;
            self.watching = false;
            return;
        }
        self.reload(cx);
        let project = PathBuf::from(&self.project);
        self.poll = Some(cx.spawn(async move |this, cx| {
            let watch = cx
                .background_executor()
                .spawn(async move {
                    let mut roots = vec![project.clone()];
                    roots.extend(
                        scm::git_dirs(&project)
                            .into_iter()
                            .filter(|dir| !dir.starts_with(&project)),
                    );
                    crate::fs_watch::watch(&roots)
                })
                .await;
            let Some((watch, changes)) = watch else {
                loop {
                    let delay = if cx.update(crate::pulse::app_visible) {
                        POLL
                    } else {
                        Duration::from_secs(15)
                    };
                    cx.background_executor().timer(delay).await;
                    if this.update(cx, |this, cx| this.reload(cx)).is_err() {
                        return;
                    }
                }
            };
            if this.update(cx, |this, _| this.watching = true).is_err() {
                return;
            }
            while let Some(from_event) =
                wait_change_or_repair(&changes, cx.background_executor().timer(REPAIR)).await
            {
                if from_event {
                    let Ok(delay) = this.update(cx, |this, _| settle(this.last_read)) else {
                        return;
                    };
                    cx.background_executor().timer(delay).await;
                    while changes.try_recv().is_ok() {}
                } else if !cx.update(crate::pulse::app_visible) {
                    // App is hidden; `resume()` will reload when it returns to focus.
                    continue;
                }
                let paths = if from_event { watch.take_paths() } else { None };
                if this
                    .update(cx, |this, cx| {
                        cx.emit(WorktreePaths(paths));
                        this.reload(cx);
                    })
                    .is_err()
                {
                    return;
                }
            }
        }));
    }
    /// useProjectDiffStats reads again on focus once its snapshot is 30s old.
    pub(crate) fn resume(&mut self, cx: &mut Context<Self>) {
        if self
            .stats_loaded
            .is_none_or(|at| at.elapsed() >= RESUME_TTL)
            || self.poll.is_some()
        {
            self.warm_choices(cx);
            self.reload(cx);
        }
    }
    /// A mutation or file operation: reread now and tell every view.
    pub(crate) fn changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_sync = true;
        self.epoch += 1;
        cx.emit(GitChanged);
        self.warm_choices(cx);
        self.reload(cx);
    }
    /// Project selection warms both menus before the user opens either one.
    fn warm_choices(&self, cx: &Context<Self>) {
        if !self.available() {
            return;
        }
        let project = self.project.clone();
        cx.background_executor()
            .spawn(async move {
                crate::git_cache::warm(std::path::Path::new(&project));
            })
            .detach();
    }
    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        if !self.available() {
            return;
        }
        if self.in_flight {
            self.pending = true;
            return;
        }
        self.in_flight = true;
        let project = self.project.clone();
        let path = PathBuf::from(&project);
        self.cancel = Default::default();
        let cancel = self.cancel.clone();
        let mut reader = std::mem::take(&mut self.reader);
        if std::mem::take(&mut self.refresh_sync) {
            reader.invalidate_sync();
        }
        let diff_open = std::sync::Arc::strong_count(&self.diff_interest) > 1;
        let work = cx.background_executor().spawn(async move {
            let start = Instant::now();
            let result = monocode_core::process::with_git_cancel(cancel, || {
                reader.read(&path).map(|index| {
                    let versions = if diff_open {
                        scm::file_diff_versions(&path, &index).ok()
                    } else {
                        None
                    };
                    (index, versions)
                })
            });
            (reader, result, start.elapsed())
        });
        cx.spawn(async move |this, cx| {
            let (reader, result, elapsed) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.in_flight = false;
                if this.project == project {
                    this.reader = reader;
                    this.last_read = elapsed;
                }
                // A slow or unavailable checkout keeps its last snapshot, and
                // never takes another checkout's.
                if this.project == project
                    && let Ok((next, versions)) = result
                {
                    this.stats_loaded = Some(Instant::now());
                    this.remember(&project, &next);
                    if this.index.as_ref() != Some(&next) || this.versions != versions {
                        let had = this.index.is_some();
                        this.stats = Some(stats_of(&next));
                        this.statuses = status_maps(&next, &this.root);
                        this.index = Some(next);
                        this.versions = versions;
                        if had {
                            this.epoch += 1;
                            cx.emit(GitChanged);
                        }
                        cx.notify();
                    }
                }
                if std::mem::take(&mut this.pending) {
                    this.reload(cx);
                }
            });
        })
        .detach();
    }
    /// rememberIndex: recent checkouts open on their last snapshot, within 24
    /// checkouts and 20,000 files.
    fn remember(&mut self, project: &str, index: &DiffIndex) {
        self.clock += 1;
        self.remembered
            .insert(project.to_owned(), (self.clock, index.clone()));
        let mut files: usize = self.remembered.values().map(|(_, i)| i.files.len()).sum();
        while self.remembered.len() > 24 || files > 20_000 {
            let Some(oldest) = self
                .remembered
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, gone)) = self.remembered.remove(&oldest) {
                files -= gone.files.len();
            }
        }
    }
    pub(crate) fn has_changes(&self) -> bool {
        self.stats.as_ref().is_some_and(|s| s.files > 0)
    }
}
fn stats_of(index: &DiffIndex) -> DiffStats {
    DiffStats {
        files: index.files.len() as i64,
        additions: index.additions,
        deletions: index.deletions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::scm::ChangedFile;
    fn file(path: &str, status: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            relative: path.trim_start_matches("/r/").into(),
            status: status.into(),
            additions: 0,
            deletions: 0,
            staged: false,
            unstaged: true,
        }
    }
    #[test]
    fn folders_take_their_most_significant_status() {
        let index = DiffIndex {
            files: vec![
                file("/r/a/b/new.rs", "untracked"),
                file("/r/a/b/old.rs", "modified"),
                file("/r/a/gone.rs", "deleted"),
            ],
            ..Default::default()
        };
        let map = status_maps(&index, "/r");
        assert_eq!(map.dirs["/r/a/b"], "modified");
        assert_eq!(map.dirs["/r/a"], "modified");
        assert!(!map.dirs.contains_key("/r"));
        assert_eq!(map.files["/r/a/gone.rs"], "deleted");
    }
}

#[test]
fn slow_status_reads_back_off_within_one_second() {
    assert_eq!(settle(Duration::ZERO).as_millis(), 300);
    assert_eq!(settle(Duration::from_millis(400)).as_millis(), 800);
    assert_eq!(settle(Duration::from_secs(3)).as_millis(), 1000);
}
