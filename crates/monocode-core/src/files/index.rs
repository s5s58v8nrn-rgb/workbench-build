//! Bounded, cancellable project listing shared by mentions and Quick Open.
//! Ported from the retired Tauri filesystem service.
use super::Ignore;
use crate::scm::{expand_home, git_cmd, path_to_js, shell::dirs_home};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
const MAX_PROJECT_FILES: usize = 20_000;
const MAX_WALK_DIRS: usize = 4_000;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFile {
    pub name: String,
    pub path: String,
    pub relative: String,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectFileIndex {
    pub files: Vec<ProjectFile>,
    pub truncated: bool,
}

// Keep a small number of last successful Git listings, with a shared
// entry budget. A timeout must never start a more expensive tree walk.
#[derive(Default)]
struct LastListings(std::collections::VecDeque<(PathBuf, ProjectFileIndex)>);
impl LastListings {
    fn remember(&mut self, root: &Path, index: &ProjectFileIndex) {
        self.0.retain(|(key, _)| key != root);
        self.0.push_back((root.to_owned(), index.clone()));
        while self.0.len() > 4
            || self.0.iter().map(|(_, i)| i.files.len()).sum::<usize>() > MAX_PROJECT_FILES
        {
            self.0.pop_front();
        }
    }
    fn timed_out(&self, root: &Path) -> Result<ProjectFileIndex, String> {
        let mut previous = self
            .0
            .iter()
            .find(|(p, _)| p == root)
            .map(|(_, i)| i.clone())
            .ok_or("Git file listing timed out")?;
        previous.truncated = true;
        Ok(previous)
    }
}

/// Workspace files for Quick Open. Prefer `git ls-files` (gitignore-aware,
/// index-backed); otherwise a bounded walk that never descends into vendor dirs.
pub fn list_project_files(cwd: &str) -> Result<Vec<ProjectFile>, String> {
    list_project_files_sync_cancellable(cwd, None)
}

/// Same listing, but aborts as soon as `cancel` is set.
///
/// Both halves of the enumeration can outlast a cancelled search on their own,
/// so both take the flag: `git ls-files` and the walk it falls back to. The
/// walk is the one that can run for minutes, but the listing is the one that
/// can hold a hundred megabytes, so neither is left uninterruptible.
pub fn list_project_files_sync_cancellable(
    cwd: &str,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<ProjectFile>, String> {
    project_file_index(cwd, cancel).map(|index| index.files)
}

pub fn project_file_index(
    cwd: &str,
    cancel: Option<&AtomicBool>,
) -> Result<ProjectFileIndex, String> {
    let cancelled = || cancel.is_some_and(|token| token.load(Ordering::Acquire));
    if cancelled() {
        return Ok(ProjectFileIndex::default());
    }
    if super::remote::is_remote(Path::new(cwd)) {
        let files: Vec<ProjectFile> =
            super::remote::command("list_project_files", serde_json::json!({"cwd":cwd}))?;
        return Ok(if cancelled() {
            ProjectFileIndex::default()
        } else {
            ProjectFileIndex {
                truncated: files.len() >= MAX_PROJECT_FILES,
                files,
            }
        });
    }
    let root = expand_home(Path::new(cwd));
    if !root.is_dir() {
        return Err(format!("{}: Not a directory", root.display()));
    }
    if !is_indexable_root(&root) || cancelled() {
        return Ok(ProjectFileIndex::default());
    }
    static LAST: std::sync::LazyLock<std::sync::Mutex<LastListings>> =
        std::sync::LazyLock::new(Default::default);
    local_index(&root, cancel, &LAST, Duration::from_secs(5))
}

fn local_index(
    root: &Path,
    cancel: Option<&AtomicBool>,
    last: &std::sync::Mutex<LastListings>,
    timeout: Duration,
) -> Result<ProjectFileIndex, String> {
    let result = git_read(
        root,
        &["ls-files", "-co", "--exclude-standard", "-z"],
        MAX_LS_FILES_BYTES,
        cancel,
        timeout,
    );
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Ok(ProjectFileIndex::default());
    }
    match result {
        GitRead::TimedOut => last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .timed_out(root),
        GitRead::Unavailable => Ok(walk_project_files(root, cancel.into())),
        GitRead::Output(bytes, truncated) => {
            let index = parse_listing(root, &bytes, truncated, cancel);
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Ok(ProjectFileIndex::default());
            }
            last.lock()
                .unwrap_or_else(|e| e.into_inner())
                .remember(root, &index);
            Ok(index)
        }
    }
}

const MAX_LS_FILES_BYTES: usize = 8 * 1024 * 1024;

fn parse_listing(
    root: &Path,
    raw: &[u8],
    mut truncated: bool,
    cancel: Option<&AtomicBool>,
) -> ProjectFileIndex {
    // A byte cap can land in the middle of a filename.
    let raw = if truncated {
        &raw[..raw.iter().rposition(|b| *b == 0).map_or(0, |i| i + 1)]
    } else {
        raw
    };
    let mut files = Vec::new();
    for rel in raw.split(|b| *b == 0) {
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            return ProjectFileIndex::default();
        }
        if rel.is_empty() {
            continue;
        }
        let relative = path_to_js(Path::new(String::from_utf8_lossy(rel).as_ref()));
        if relative.ends_with('/') || path_has_skipped_dir(&relative) {
            continue;
        }
        let path = root.join(&relative);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == ".DS_Store" {
            continue;
        }
        files.push(ProjectFile {
            name: name.to_string(),
            path: path_to_js(&path),
            relative,
        });
        if files.len() > MAX_PROJECT_FILES {
            files.pop();
            truncated = true;
            break;
        }
    }
    ProjectFileIndex { files, truncated }
}

pub(crate) fn git_output_capped(
    root: &Path,
    args: &[&str],
    max_bytes: usize,
    cancel: Option<&AtomicBool>,
) -> Option<(Vec<u8>, bool)> {
    match git_read(root, args, max_bytes, cancel, Duration::from_secs(5)) {
        GitRead::Output(data, truncated) => Some((data, truncated)),
        _ => None,
    }
}

enum GitRead {
    Output(Vec<u8>, bool),
    TimedOut,
    Unavailable,
}

fn git_read(
    root: &Path,
    args: &[&str],
    max_bytes: usize,
    cancel: Option<&AtomicBool>,
    timeout: Duration,
) -> GitRead {
    let mut command = git_cmd();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    crate::process::configure_background_child(&mut command);
    let Ok(mut child) = command
        .arg("--no-pager")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return GitRead::Unavailable;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return GitRead::Unavailable;
    };
    let (sender, receiver) = mpsc::sync_channel(8);
    let reader = thread::Builder::new()
        .name("git-output-reader".to_string())
        .spawn(move || {
            let mut chunk = vec![0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => {
                        let _ = sender.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(read) => {
                        if sender.send(Ok(chunk[..read].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        });
    let mut reader = match reader {
        Ok(reader) => Some(reader),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return GitRead::Unavailable;
        }
    };
    let stop = |child: &mut std::process::Child, reader: &mut Option<thread::JoinHandle<()>>| {
        crate::process::terminate(child);
        // Dropping the handle detaches the reader. A killed git process can leave
        // a shell descendant holding the pipe, so joining here would re-block the
        // cancelled search until that unrelated descendant exits.
        reader.take();
    };

    let mut buf = Vec::new();
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if std::time::Instant::now() >= deadline {
            stop(&mut child, &mut reader);
            return GitRead::TimedOut;
        }
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            stop(&mut child, &mut reader);
            return GitRead::Unavailable;
        }
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(chunk)) if chunk.is_empty() => break,
            Ok(Ok(chunk)) => {
                let remaining = max_bytes.saturating_sub(buf.len());
                if chunk.len() > remaining {
                    buf.extend_from_slice(&chunk[..remaining]);
                    stop(&mut child, &mut reader);
                    return GitRead::Output(buf, true);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(Err(_)) => {
                stop(&mut child, &mut reader);
                return GitRead::Unavailable;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
                    stop(&mut child, &mut reader);
                    return GitRead::Unavailable;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop(&mut child, &mut reader);
                return GitRead::Unavailable;
            }
        }
    }
    let _ = reader.take().map(thread::JoinHandle::join);
    // A helper can close stdout before exiting. Keep the same deadline
    // and cancellation checks even after EOF.
    loop {
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            stop(&mut child, &mut reader);
            return GitRead::Unavailable;
        }
        if std::time::Instant::now() >= deadline {
            stop(&mut child, &mut reader);
            return GitRead::TimedOut;
        }
        match child.try_wait() {
            Ok(Some(status)) if git_status_ok(&status, args) => return GitRead::Output(buf, false),
            Ok(Some(_)) => return GitRead::Unavailable,
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(_) => {
                stop(&mut child, &mut reader);
                return GitRead::Unavailable;
            }
        }
    }
}

fn git_status_ok(status: &std::process::ExitStatus, args: &[&str]) -> bool {
    status.success()
        || (status.code() == Some(1) && matches!(args.first().copied(), Some("diff" | "grep")))
}

/// When a file walk should stop early.
///
/// The flag variant is what a search uses. `AfterEntries` exists so the
/// per-entry check can be tested without a thread and a sleep: setting the flag
/// from outside only proves the walk stops *somewhere*, which the up-front
/// check would satisfy on its own, and timing a real cancellation is flaky on
/// loaded CI.
#[derive(Clone, Copy)]
enum WalkStop<'a> {
    Never,
    Flag(&'a AtomicBool),
}

impl<'a> WalkStop<'a> {
    fn stopped(&self, _entries: usize) -> bool {
        match self {
            WalkStop::Never => false,
            WalkStop::Flag(flag) => flag.load(Ordering::Acquire),
        }
    }
}

impl<'a> From<Option<&'a AtomicBool>> for WalkStop<'a> {
    fn from(cancel: Option<&'a AtomicBool>) -> Self {
        match cancel {
            Some(flag) => WalkStop::Flag(flag),
            None => WalkStop::Never,
        }
    }
}

fn walk_project_files(root: &Path, stop: WalkStop<'_>) -> ProjectFileIndex {
    let ignore = Ignore::load(root);
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    let mut visited = 0usize;
    let mut seen = 0usize;

    while let Some(dir) = dirs.pop() {
        if stop.stopped(seen) {
            break;
        }
        visited += 1;
        if visited > MAX_WALK_DIRS {
            return ProjectFileIndex {
                files,
                truncated: true,
            };
        }
        let Ok(reader) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in reader {
            seen += 1;
            if stop.stopped(seen) {
                return ProjectFileIndex::default();
            }
            let Ok(ent) = ent else { continue };
            let name = ent.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == ".DS_Store" {
                continue;
            }
            let path = ent.path();
            let is_dir = match ent.file_type() {
                Ok(t) if t.is_symlink() => continue,
                Ok(t) => t.is_dir(),
                Err(_) => path.is_dir(),
            };
            if is_dir {
                if skip_walk_dir_name(name) || ignore.matches(name) || is_private_dir(&path) {
                    continue;
                }
                dirs.push(path);
                continue;
            }
            if ignore.matches(name) {
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let relative = path_to_js(relative);
            files.push(ProjectFile {
                name: name.to_string(),
                path: path_to_js(&path),
                relative,
            });
            if files.len() > MAX_PROJECT_FILES {
                files.pop();
                return ProjectFileIndex {
                    files,
                    truncated: true,
                };
            }
        }
    }
    ProjectFileIndex {
        files,
        truncated: false,
    }
}

fn skip_walk_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | "out"
            | ".next"
            | ".nuxt"
            | ".output"
            | ".cache"
            | ".turbo"
            | ".parcel-cache"
            | ".vercel"
            | ".svelte-kit"
            | "coverage"
            | "__pycache__"
            | ".venv"
            | "venv"
            | ".tox"
            | ".mypy_cache"
            | ".pytest_cache"
            | ".gradle"
            | ".idea"
            | "Pods"
            | "vendor"
            | "bower_components"
            | ".yarn"
            | ".pnpm-store"
    )
}

fn path_has_skipped_dir(relative: &str) -> bool {
    relative
        .split(std::path::is_separator)
        .any(skip_walk_dir_name)
}

/// Directories the OS guards behind a consent prompt. macOS pops "would like to
/// access data from other apps" the first time a process reads another app's
/// container, and the grant is per-folder — so a walk that brushes past a few of
/// them prompts again on every launch. Nothing in here is a user project, so the
/// indexer treats them as if they did not exist.
fn is_private_dir(path: &Path) -> bool {
    if path.extension().is_some_and(|ext| ext == "app") {
        return true;
    }
    if !cfg!(target_os = "macos") {
        return false;
    }
    let guarded = [
        dirs_home().map(|home| PathBuf::from(home).join("Library")),
        dirs_home().map(|home| PathBuf::from(home).join(".Trash")),
        Some(PathBuf::from("/Library")),
        Some(PathBuf::from("/System")),
    ];
    guarded
        .iter()
        .flatten()
        .any(|guarded| path == guarded.as_path())
}

/// Roots too broad to index. Walking a home or volume root is never useful for
/// Quick Open — it buries project files under tens of thousands of dotfiles and
/// caches — and it is the one thing guaranteed to reach a private dir.
pub(crate) fn is_indexable_root(root: &Path) -> bool {
    if is_private_dir(root) {
        return false;
    }
    if root.parent().is_none() {
        return false;
    }
    let too_broad = [
        dirs_home().map(PathBuf::from),
        Some(PathBuf::from("/Users")),
        Some(PathBuf::from("/Applications")),
        Some(PathBuf::from("/Volumes")),
        Some(PathBuf::from("/home")),
    ];
    !too_broad
        .iter()
        .flatten()
        .any(|broad| root == broad.as_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_listing_reports_truncation_and_drops_partial_names() {
        let dir = tempfile::tempdir().unwrap();
        let raw = (0..30000)
            .map(|n| format!("src/file-{n}.rs\0"))
            .collect::<String>();
        let index = parse_listing(dir.path(), raw.as_bytes(), false, None);
        assert!(index.truncated);
        assert_eq!(index.files.len(), MAX_PROJECT_FILES);
        let index = parse_listing(dir.path(), b"one\0part", true, None);
        assert!(index.truncated);
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].relative, "one");
    }

    #[test]
    fn timeout_keeps_previous_listing_without_walking_or_crossing_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(git_cmd()
            .arg("init")
            .arg("-q")
            .arg(root)
            .status()
            .unwrap()
            .success());
        let cache = std::sync::Mutex::new(LastListings::default());
        std::fs::write(root.join("old"), "x").unwrap();
        let first = local_index(root, None, &cache, Duration::from_secs(5)).unwrap();
        assert!(!first.truncated);
        std::fs::write(root.join("new"), "y").unwrap();
        let stale = local_index(root, None, &cache, Duration::ZERO).unwrap();
        assert!(stale.truncated);
        assert_eq!(stale.files.len(), 1);
        assert_eq!(stale.files[0].relative, "old");
        assert!(cache
            .lock()
            .unwrap()
            .timed_out(&root.join("other"))
            .is_err());
    }

    #[test]
    fn indexes_untracked_files_respects_ignores_and_cancels() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(git_cmd()
            .arg("init")
            .arg("-q")
            .arg(root)
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("visible.txt"), "context").unwrap();
        std::fs::write(root.join("ignored.txt"), "ignore").unwrap();
        let files = list_project_files(root.to_str().unwrap()).unwrap();
        assert!(files.iter().any(|file| file.relative == "visible.txt"));
        assert!(!files.iter().any(|file| file.relative == "ignored.txt"));
        let cancel = AtomicBool::new(true);
        assert!(
            list_project_files_sync_cancellable(root.to_str().unwrap(), Some(&cancel))
                .unwrap()
                .is_empty()
        );
    }
}
