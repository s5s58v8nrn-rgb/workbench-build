//! Settings worktree guards; removal keeps the branch and commits.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

const MAX_STATUS_CONCURRENCY: usize = 4;

pub fn default_root(main: &Path) -> PathBuf {
    main.with_file_name(format!(
        "{}-worktrees",
        main.file_name().unwrap_or_default().to_string_lossy()
    ))
}

fn parse_locked_paths(porcelain: &str) -> HashSet<String> {
    porcelain
        .split("\0\0")
        .filter_map(|block| {
            let mut parts = block.split('\0');
            let path = parts.next()?.strip_prefix("worktree ")?;
            let locked = parts.any(|v| v == "locked" || v.starts_with("locked "));
            locked.then(|| path.to_owned())
        })
        .collect()
}

pub fn locked_paths(cwd: &Path) -> HashSet<String> {
    crate::git::git(cwd, &["worktree", "list", "--porcelain", "-z"])
        .ok()
        .map(|s| parse_locked_paths(&s))
        .unwrap_or_default()
}

pub fn status_with_locked(
    tree: &crate::git::Worktree,
    locked: bool,
) -> (bool, Option<bool>, usize) {
    let dirty = dirty(Path::new(&tree.path)).ok();
    let unpushed = crate::git::git(
        Path::new(&tree.path),
        &["rev-list", "--count", "HEAD", "--not", "--remotes"],
    )
    .ok()
    .and_then(|s| s.trim().parse().ok())
    .unwrap_or(0);
    (locked, dirty, unpushed)
}

/// Fetches `git worktree list` once for the repository, then queries per-worktree
/// dirty/unpushed status with bounded concurrency while preserving input order.
pub fn statuses(cwd: &Path, trees: &[crate::git::Worktree]) -> Vec<(bool, Option<bool>, usize)> {
    if trees.is_empty() {
        return Vec::new();
    }
    let locked = locked_paths(cwd);
    if trees.len() == 1 {
        let tree = &trees[0];
        return vec![status_with_locked(tree, locked.contains(&tree.path))];
    }
    let workers = trees.len().min(MAX_STATUS_CONCURRENCY);
    let next = AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<(bool, Option<bool>, usize)>>> = (0..trees.len())
        .map(|_| std::sync::Mutex::new(None))
        .collect();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= trees.len() {
                    break;
                }
                let tree = &trees[idx];
                let entry = status_with_locked(tree, locked.contains(&tree.path));
                *results[idx].lock().unwrap_or_else(|e| e.into_inner()) = Some(entry);
            });
        }
    });
    results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or((false, None, 0))
        })
        .collect()
}

pub fn status(cwd: &Path, tree: &crate::git::Worktree) -> (bool, Option<bool>, usize) {
    let locked = locked_paths(cwd).contains(&tree.path);
    status_with_locked(tree, locked)
}
pub fn check(cwd: &Path, path: &Path) -> Result<crate::git::Worktree, String> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let key = crate::files::path_key(&canonical.to_string_lossy());
    let tree = crate::git::snapshot(cwd)?
        .worktrees
        .into_iter()
        .find(|t| {
            let canonical = Path::new(&t.path)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(&t.path));
            crate::files::path_key(&canonical.to_string_lossy()) == key
        })
        .ok_or("This path is not a registered worktree of this repository")?;
    if tree.main {
        return Err("The main working copy cannot be deleted".into());
    }
    if tree.branch.is_none() {
        return Err("Create a branch for this detached worktree before deleting it.".into());
    }
    if status(cwd, &tree).0 {
        return Err("This worktree is locked. Unlock it in Git before deleting it.".into());
    }
    Ok(tree)
}
fn dirty(path: &Path) -> Result<bool, String> {
    // Git would otherwise silently delete ignored files such as local .envs.
    let status = crate::git::git(
        path,
        &[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignored=matching",
            "--ignore-submodules=none",
        ],
    )?;
    Ok(!status.is_empty())
}

pub fn remove(cwd: &Path, path: &Path) -> Result<(), String> {
    let tree = check(cwd, path)?;
    // A stale dialog is not consent to discard new changes. Check again at
    // the boundary and keep Git's own final dirty/locked checks enabled.
    if dirty(Path::new(&tree.path))? {
        return Err("Worktree contains local changes".into());
    }
    crate::git::git(cwd, &["worktree", "remove", "--", &tree.path])?;
    crate::provider::discard_worktree(Path::new(&tree.path));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| crate::git::git(dir.path(), args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "user.name", "Fixture"]);
        std::fs::write(dir.path().join("file"), "before").unwrap();
        git(&["add", "file"]);
        git(&["commit", "-m", "Initial"]);
        dir
    }
    #[test]
    fn removal_guards_and_branch_retention() {
        let dir = repo();
        assert!(check(dir.path(), dir.path()).unwrap_err().contains("main"));
        let tree = crate::git::create_named_worktree(dir.path(), "settings-parity").unwrap();
        let path = Path::new(&tree.path);
        std::fs::write(path.join("untracked"), "discard in disposable test").unwrap();
        assert_eq!(status(dir.path(), &tree).1, Some(true));
        crate::git::git(dir.path(), &["worktree", "lock", "--", &tree.path]).unwrap();
        assert!(check(dir.path(), path).unwrap_err().contains("locked"));
        crate::git::git(dir.path(), &["worktree", "unlock", "--", &tree.path]).unwrap();
        assert!(remove(dir.path(), path).is_err());
        assert!(path.join("untracked").exists());
        std::fs::remove_file(path.join("untracked")).unwrap();
        remove(dir.path(), path).unwrap();
        assert!(!path.exists());
        assert!(crate::git::git(
            dir.path(),
            &["show-ref", "--verify", "refs/heads/settings-parity"]
        )
        .is_ok());
        let _ = std::fs::remove_dir(default_root(dir.path()));
    }
    #[test]
    fn edits_after_preflight_and_unreadable_indexes_abort_removal() {
        let dir = repo();
        let path = dir.path().join("late");
        crate::git::git(dir.path(), &["worktree", "add", "-b", "late", "late"]).unwrap();
        let tree = check(dir.path(), &path).unwrap();
        assert_eq!(status(dir.path(), &tree).1, Some(false));
        std::fs::write(path.join("file"), "late edit").unwrap();
        assert!(remove(dir.path(), &path).is_err());
        assert_eq!(
            std::fs::read_to_string(path.join("file")).unwrap(),
            "late edit"
        );
        let index = crate::git::git(&path, &["rev-parse", "--git-path", "index"]).unwrap();
        std::fs::write(path.join(index.trim()), "invalid index").unwrap();
        assert!(remove(dir.path(), &path).is_err());
        assert!(path.join("file").exists());
    }
    #[test]
    fn detached_commits_cannot_be_orphaned() {
        let dir = repo();
        let path = dir.path().join("detached");
        crate::git::git(
            dir.path(),
            &[
                "worktree",
                "add",
                "--detach",
                path.to_str().unwrap(),
                "HEAD",
            ],
        )
        .unwrap();
        assert!(remove(dir.path(), &path).unwrap_err().contains("detached"));
        crate::git::git(
            dir.path(),
            &["worktree", "remove", "--force", path.to_str().unwrap()],
        )
        .unwrap();
    }

    #[test]
    fn batched_statuses_matches_per_worktree_status_and_parses_locks_once() {
        let parsed = parse_locked_paths(
            "worktree /a\0HEAD 111\0branch refs/heads/main\0\0\
             worktree /b\0HEAD 222\0locked reason\0\0\
             worktree /c\0HEAD 333\0locked\0\0",
        );
        assert!(!parsed.contains("/a"));
        assert!(parsed.contains("/b"));
        assert!(parsed.contains("/c"));

        let dir = repo();
        let mut created = Vec::new();
        for name in ["wt-batch-1", "wt-batch-2", "wt-batch-3"] {
            created.push(crate::git::create_named_worktree(dir.path(), name).unwrap());
        }
        std::fs::write(Path::new(&created[0].path).join("dirty.txt"), "x").unwrap();
        crate::git::git(dir.path(), &["worktree", "lock", "--", &created[1].path]).unwrap();

        let batch = statuses(dir.path(), &created);
        assert_eq!(batch.len(), created.len());
        assert_eq!(batch[0].0, false);
        assert_eq!(batch[0].1, Some(true));
        assert_eq!(batch[1].0, true);
        assert_eq!(batch[1].1, Some(false));
        assert_eq!(batch[2].0, false);
        assert_eq!(batch[2].1, Some(false));
        for (tree, got) in created.iter().zip(batch.iter()) {
            assert_eq!(*got, status(dir.path(), tree));
        }

        crate::git::git(dir.path(), &["worktree", "unlock", "--", &created[1].path]).unwrap();
        for tree in &created {
            let _ = crate::git::git(dir.path(), &["worktree", "remove", "--force", &tree.path]);
        }
        let _ = std::fs::remove_dir(default_root(dir.path()));
    }
}
