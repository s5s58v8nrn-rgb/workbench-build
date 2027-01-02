//! Recursive file-system change signals for a checkout, so Git status reads
//! again when something on disk changed instead of on a fixed timer.
//!
//! Every relevant event collapses into one pending signal; build output,
//! dependency folders and Git's object store never wake a reader.
use monocode_core::files::name_key;
use notify::{RecursiveMode, Watcher};
use std::path::{Component, Path, PathBuf};

/// Folders whose churn never changes what Git status shows.
const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".next",
    ".turbo",
    ".cache",
    "__pycache__",
    ".venv",
    "DerivedData",
];
/// Parts of a Git directory that change without changing status.
const IGNORED_GIT_DIRS: &[&str] = &["objects", "logs", "lfs", "hooks"];

#[derive(Default)]
struct Pending {
    paths: std::collections::HashSet<PathBuf>,
    overflow: bool,
}

pub(crate) struct Watch {
    pending: std::sync::Arc<std::sync::Mutex<Pending>>,
    _watcher: notify::RecommendedWatcher,
}

impl Watch {
    pub(crate) fn take_paths(&self) -> Option<Vec<PathBuf>> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let batch = std::mem::take(&mut *pending);
        (!batch.overflow).then(|| batch.paths.into_iter().collect())
    }
}

/// Watches each existing root recursively. The receiver holds at most one
/// pending signal however many files changed. None if the platform watcher
/// can't start, so callers fall back to polling.
pub(crate) fn watch(roots: &[PathBuf]) -> Option<(Watch, async_channel::Receiver<()>)> {
    let watched: Vec<_> = roots
        .iter()
        .flat_map(|path| std::iter::once(path.clone()).chain(path.canonicalize().ok()))
        .collect();
    let (tx, rx) = async_channel::bounded(1);
    let pending = std::sync::Arc::new(std::sync::Mutex::new(Pending::default()));
    let queue = pending.clone();
    let project = roots.first()?.clone();
    let real = project.canonicalize().unwrap_or_else(|_| project.clone());
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let mut touched = false;
        let mut batch = queue.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            Ok(event) if event.kind.is_access() => return,
            Ok(event) if !event.paths.is_empty() => {
                for path in event.paths {
                    if !relevant_under(&watched, &path) {
                        continue;
                    }
                    touched = true;
                    if batch.paths.len() >= 4096 {
                        batch.overflow = true;
                        break;
                    }
                    let normalized = path
                        .strip_prefix(&real)
                        .map(|rel| project.join(rel))
                        .unwrap_or(path);
                    batch.paths.insert(normalized);
                }
            }
            _ => batch.overflow = true,
        }
        if batch.overflow || touched {
            let _ = tx.try_send(());
        }
    })
    .ok()?;
    let mut watching = false;
    for root in roots {
        if root.exists() && watcher.watch(root, RecursiveMode::Recursive).is_ok() {
            watching = true;
        }
    }
    watching.then_some((
        Watch {
            _watcher: watcher,
            pending,
        },
        rx,
    ))
}

/// Watches a single file by monitoring its parent directory non-recursively so
/// atomic rename replacements (such as DOCX saves) wake readers without polling.
pub(crate) fn watch_file(path: &Path) -> Option<(Watch, async_channel::Receiver<()>)> {
    let (names, parents) = watched_names(path)?;
    let watched = parents.clone();
    let (tx, rx) = async_channel::bounded(1);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let relevant = match event {
            Ok(event) => {
                !event.kind.is_access()
                    && (event.paths.is_empty()
                        || event.paths.iter().any(|p| concerns(p, &names, &parents)))
            }
            Err(_) => true,
        };
        if relevant {
            let _ = tx.try_send(());
        }
    })
    .ok()?;
    for parent in &watched {
        watcher.watch(parent, RecursiveMode::NonRecursive).ok()?;
    }
    Some((
        Watch {
            _watcher: watcher,
            pending: Default::default(),
        },
        rx,
    ))
}

/// The names `path` goes by, for comparison, and the folders they are in.
fn watched_names(path: &Path) -> Option<(Vec<String>, Vec<PathBuf>)> {
    // A symlink changes where it points as well as where it is.
    let mut files = vec![path.to_path_buf()];
    files.extend(path.canonicalize().ok().filter(|real| real != path));
    let mut names = Vec::new();
    let mut parents: Vec<PathBuf> = Vec::new();
    for file in &files {
        names.push(name_key(file.file_name()?));
        let parent = file.parent()?.canonicalize().ok()?;
        if !parents.contains(&parent) {
            parents.push(parent);
        }
    }
    Some((names, parents))
}

/// Whether an event at `path` is about a watched file, or about its folder as
/// a whole. The program that replaces a file may spell its name differently.
fn concerns(path: &Path, names: &[String], parents: &[PathBuf]) -> bool {
    path.file_name()
        .is_some_and(|name| names.contains(&name_key(name)))
        || parents
            .iter()
            .any(|parent| name_key(parent.as_os_str()) == name_key(path.as_os_str()))
}

fn relevant_under(roots: &[PathBuf], path: &Path) -> bool {
    let Some(root) = roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.components().count())
    else {
        return relevant(path);
    };
    let relative = path.strip_prefix(root).unwrap_or(path);
    // A separately watched common Git directory also owns objects/logs.
    if root
        .file_name()
        .is_some_and(|n| n.to_string_lossy().ends_with(".git"))
    {
        return relevant(&Path::new(".git").join(relative));
    }
    relevant(relative)
}

fn relevant(path: &Path) -> bool {
    if path
        .file_name()
        .is_some_and(|name| name == "index.lock" || name == ".DS_Store")
    {
        return false;
    }
    let mut in_git = false;
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let Some(name) = name.to_str() else {
            continue;
        };
        if in_git && IGNORED_GIT_DIRS.contains(&name) {
            return false;
        }
        if IGNORED_DIRS.contains(&name) {
            return false;
        }
        // A main checkout's `.git`, or a common dir such as `repo.git`.
        in_git = name == ".git" || name.ends_with(".git");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::relevant;
    use std::path::Path;

    #[test]
    fn source_index_and_refs_wake_readers_but_build_output_does_not() {
        assert!(relevant(Path::new("/repo/src/main.rs")));
        assert!(relevant(Path::new("/repo/.git/index")));
        assert!(relevant(Path::new("/repo/.git/HEAD")));
        assert!(relevant(Path::new("/repo/.git/refs/heads/main")));
        assert!(!relevant(Path::new("/repo/.git/objects/ab/cdef")));
        assert!(!relevant(Path::new("/repo/.git/index.lock")));
        assert!(!relevant(Path::new("/repo/target/debug/app")));
        assert!(!relevant(Path::new("/repo/web/node_modules/x/index.js")));
    }

    #[test]
    fn ignored_ancestors_do_not_hide_project_or_linked_git_changes() {
        let roots = [
            Path::new("/tmp/.cache/demo").to_owned(),
            Path::new("/tmp/target/repo.git").to_owned(),
        ];
        for path in ["/tmp/.cache/demo/src/a.rs", "/tmp/target/repo.git/HEAD"] {
            assert!(super::relevant_under(&roots, Path::new(path)));
        }
        for path in [
            "/tmp/.cache/demo/.cache/out",
            "/tmp/.cache/demo/target/debug",
            "/tmp/target/repo.git/objects/ab/c",
        ] {
            assert!(!super::relevant_under(&roots, Path::new(path)));
        }
    }

    #[test]
    fn an_edit_signals_once_and_build_output_stays_quiet() {
        use std::time::Duration;
        let root = std::env::temp_dir().join(format!("monocode-fs-watch-{}", std::process::id()));
        std::fs::create_dir_all(root.join("target")).unwrap();
        // Canonical, as FSEvents reports /private/var for /var.
        let root = root.canonicalize().unwrap();
        let (_watch, changes) = super::watch(std::slice::from_ref(&root)).unwrap();
        // FSEvents starts delivering shortly after the stream opens.
        std::thread::sleep(Duration::from_millis(300));
        while changes.try_recv().is_ok() {}

        std::fs::write(root.join("target/out.o"), "build").unwrap();
        std::thread::sleep(Duration::from_millis(800));
        assert!(
            changes.try_recv().is_err(),
            "build output must not wake readers"
        );

        for n in 0..5 {
            std::fs::write(root.join("main.rs"), format!("fn main() {{ {n} }}")).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while changes.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            changes.len(),
            1,
            "a burst of edits leaves one pending signal"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn single_file_watch_catches_atomic_rename_and_ignores_siblings() {
        use std::time::Duration;
        let root = std::env::temp_dir().join(format!("monocode-file-watch-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let target = root.join("doc.docx");
        std::fs::write(&target, "v1").unwrap();
        let (_watch, changes) = super::watch_file(&target).unwrap();
        // Wait for FSEvents to become live and flush setup writes before checking sibling isolation.
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(&target, "v1-warm").unwrap();
        let warm_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while changes.is_empty() && std::time::Instant::now() < warm_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!changes.is_empty(), "watcher must deliver warmup target write");
        std::thread::sleep(Duration::from_millis(400));
        while changes.try_recv().is_ok() {}

        std::fs::write(root.join("other.txt"), "noise").unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            changes.try_recv().is_err(),
            "unrelated sibling writes must not wake file watchers"
        );

        let tmp = root.join("doc.tmp");
        std::fs::write(&tmp, "v2").unwrap();
        std::fs::rename(&tmp, &target).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while changes.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(changes.len(), 1, "atomic rename must signal file watcher");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A Japanese name typed in one form and stored in the other, as archives
    /// and sync clients leave it, is one file to the volume.
    #[cfg(target_os = "macos")]
    #[test]
    fn single_file_watch_knows_its_file_by_either_unicode_form() {
        use std::time::Duration;
        let composed = "が合成É.docx";
        let decomposed = "か\u{3099}合成E\u{301}.docx";
        let root = std::env::temp_dir().join(format!("monocode-form-watch-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for (opened, written) in [(composed, decomposed), (decomposed, composed)] {
            let (names, parents) = super::watched_names(&root.join(opened)).unwrap();
            assert!(super::concerns(&root.join(written), &names, &parents));
            assert!(super::concerns(&root, &names, &parents));
            assert!(!super::concerns(
                &root.join("か合成.docx"),
                &names,
                &parents
            ));

            let target = root.join(opened);
            std::fs::write(&target, "v1").unwrap();
            let (_watch, changes) = super::watch_file(&target).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            while changes.try_recv().is_ok() {}
            // Removed and written again, the file keeps the new spelling.
            std::fs::remove_file(&target).unwrap();
            std::thread::sleep(Duration::from_millis(400));
            while changes.try_recv().is_ok() {}
            std::fs::write(root.join(written), "v2").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while changes.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(changes.len(), 1, "a rewrite under the other form signals");
            drop(_watch);
            std::fs::remove_file(root.join(written)).unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn single_file_watch_follows_a_symlink_to_its_target() {
        use std::time::Duration;
        let root = std::env::temp_dir().join(format!("monocode-link-watch-{}", std::process::id()));
        std::fs::create_dir_all(root.join("real")).unwrap();
        let root = root.canonicalize().unwrap();
        let target = root.join("real/shared.md");
        std::fs::write(&target, "v1").unwrap();
        let link = root.join("NOTES.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (_watch, changes) = super::watch_file(&link).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        while changes.try_recv().is_ok() {}

        std::fs::write(&target, "v2").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while changes.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            changes.len(),
            1,
            "a write to the target must signal the link"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
