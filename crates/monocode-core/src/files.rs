//! Explorer filesystem operations, ported from src-tauri/src/fs.rs, plus the
//! pure name and path helpers from the files feature model.
pub mod document;
pub mod docx;
mod index;
pub(crate) use index::{git_output_capped, is_indexable_root};
pub use index::{
    list_project_files, list_project_files_sync_cancellable, project_file_index, ProjectFile,
    ProjectFileIndex,
};
mod name;
mod paths;
pub mod remote;
pub mod text_merge;
pub use remote::run_remote_command;

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::scm::{expand_home, path_to_js};
pub use name::{
    leaf_name, name_key, validate_file_name, well_formed_file_name, NameIssue, NameIssueKind,
    Severity,
};
pub use paths::{
    create_parent_of, dirs_touched_by_create, dirs_touched_by_move, display_path,
    is_equal_or_inside, join_path, parent_path, path_key, rebase_path,
};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub ignored: bool,
}

/// Immediate children of `path` (project tree). Folders first, then natural name order.
pub fn list_dir(path: &Path) -> Result<Vec<DirEntry>, String> {
    if remote::is_remote(path) {
        return remote::command("list_dir", serde_json::json!({"path":path}));
    }
    list_dirs(path, &[path.to_path_buf()]).pop().unwrap()
}

/// Read one refresh group under a checkout and ask Git about its entries
/// once. Remote paths retain the host's existing single-directory protocol.
pub fn list_dirs(root: &Path, paths: &[PathBuf]) -> Vec<Result<Vec<DirEntry>, String>> {
    if remote::is_remote(root) {
        return paths.iter().map(|p| list_dir(p)).collect();
    }
    let root = expand_home(root);
    let dirs: Vec<_> = paths.iter().map(|p| expand_home(p)).collect();
    let mut results: Vec<_> = dirs.iter().map(|dir| read_children(dir)).collect();
    let relative = |entry: &DirEntry| {
        Path::new(&entry.path)
            .strip_prefix(&root)
            .ok()
            .map(path_to_js)
    };
    let paths: Vec<_> = results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .flatten()
        .filter_map(relative)
        .collect();
    let names: Vec<_> = paths.iter().map(String::as_str).collect();
    let ignored = git_ignored_names(&root, &names);
    for (result, dir) in results.iter_mut().zip(dirs) {
        let Ok(entries) = result else {
            continue;
        };
        let fallback = ignored.is_none().then(|| Ignore::load(&dir));
        for entry in entries {
            entry.ignored = entry.name == ".git"
                || match (&ignored, relative(entry)) {
                    (Some(names), Some(rel)) => names.contains(&rel),
                    _ => fallback
                        .as_ref()
                        .is_some_and(|rules| rules.matches(&entry.name)),
                };
        }
    }
    results
}

fn read_children(dir: &Path) -> Result<Vec<DirEntry>, String> {
    let reader = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;

    let mut out = Vec::new();
    for ent in reader {
        let Ok(ent) = ent else { continue };
        let name = ent.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == ".DS_Store" {
            continue;
        }
        let path = ent.path();
        let is_dir = ent
            .file_type()
            .map(|t| t.is_dir() || (t.is_symlink() && path.is_dir()))
            .unwrap_or_else(|_| path.is_dir());
        out.push(DirEntry {
            ignored: false,
            name: name.to_string(),
            path: path_to_js(&path),
            is_dir,
        });
    }

    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| compare_natural_names(&a.name, &b.name))
    });
    Ok(out)
}

/// Case-insensitive order where digit runs compare by numeric value.
pub fn compare_natural_names(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let a_start = i;
            let b_start = j;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let a_digits = &a[a_start..i];
            let b_digits = &b[b_start..j];
            let a_value = a_digits
                .iter()
                .position(|digit| *digit != b'0')
                .map_or(&a_digits[a_digits.len()..], |start| &a_digits[start..]);
            let b_value = b_digits
                .iter()
                .position(|digit| *digit != b'0')
                .map_or(&b_digits[b_digits.len()..], |start| &b_digits[start..]);
            let order = a_value
                .len()
                .cmp(&b_value.len())
                .then_with(|| a_value.cmp(b_value));
            if order != Ordering::Equal {
                return order;
            }
        } else {
            let order = a[i].to_ascii_lowercase().cmp(&b[j].to_ascii_lowercase());
            if order != Ordering::Equal {
                return order;
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j)).then_with(|| a.cmp(b))
}

const CHECK_IGNORE_SOME_MATCHED: i32 = 0;
const CHECK_IGNORE_NONE_MATCHED: i32 = 1;

fn git_ignored_names(dir: &Path, names: &[&str]) -> Option<HashSet<String>> {
    if names.is_empty() {
        return Some(HashSet::new());
    }
    let mut command = crate::scm::git_cmd();
    crate::process::configure_background_child(&mut command);
    command
        .arg("-C")
        .arg(dir)
        .args(["check-ignore", "--stdin", "-z"])
        .env("GIT_OPTIONAL_LOCKS", "0");
    let mut input = Vec::with_capacity(names.iter().map(|n| n.len() + 1).sum());
    for name in names {
        input.extend_from_slice(name.as_bytes());
        input.push(0);
    }
    let output = crate::process::git_output(&mut command, Some(&input)).ok()?;
    if !matches!(
        output.status.code(),
        Some(CHECK_IGNORE_SOME_MATCHED | CHECK_IGNORE_NONE_MATCHED)
    ) {
        return None;
    }
    Some(
        output
            .stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}

/// Name-only `.gitignore` subset for directories outside a git repository.
/// Inside a repository `git check-ignore` is the source of truth.
struct Ignore {
    exact: HashSet<String>,
    suffixes: Vec<String>,
}

impl Ignore {
    fn load(from: &Path) -> Self {
        let mut exact = HashSet::from([".git".into()]);
        let mut suffixes = Vec::new();
        let root = project_root(from);
        if let Ok(text) = std::fs::read_to_string(root.join(".gitignore")) {
            for raw in text.lines() {
                let line = raw.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                    continue;
                }
                let line = line.trim_end_matches('/');
                if line.contains('/') {
                    continue;
                }
                if let Some(ext) = line.strip_prefix("*.") {
                    if !ext.is_empty() && !ext.contains('*') {
                        suffixes.push(format!(".{ext}"));
                    }
                    continue;
                }
                exact.insert(line.to_string());
            }
        }
        Self { exact, suffixes }
    }

    fn matches(&self, name: &str) -> bool {
        self.exact.contains(name) || self.suffixes.iter().any(|s| name.ends_with(s))
    }
}

fn project_root(start: &Path) -> PathBuf {
    let mut dir = start;
    loop {
        if dir.join(".git").exists() || dir.join(".gitignore").exists() {
            return dir.to_path_buf();
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => return start.to_path_buf(),
        }
    }
}

fn resolve_under(parent: &Path, name: &str) -> Result<PathBuf, String> {
    if name.starts_with('/') || name.starts_with('\\') {
        return Err("A file or folder name cannot start with a slash.".into());
    }

    let trimmed = name.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.chars().all(char::is_whitespace) {
        return Err("A file or folder name must be provided.".into());
    }

    let mut dest = parent.to_path_buf();
    for segment in trimmed.split(['/', '\\']) {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || segment.len() > 255 {
            return Err(format!(
                "The name {trimmed} is not valid as a file or folder name. Please choose a different name."
            ));
        }
        dest.push(segment);
    }

    if !dest.starts_with(parent) {
        return Err("Invalid path".into());
    }
    Ok(dest)
}

fn file_label(path: &Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback)
        .to_string()
}

fn already_exists(label: &str) -> String {
    format!(
        "A file or folder {label} already exists at this location. Please choose a different name."
    )
}

fn missing(path: &Path) -> String {
    format!("{}: No such file or directory", path.display())
}

/// Create a file or folder under `parent`. `name` may contain `/` or `\` to
/// nest. Returns the created path.
pub fn create_path(parent: &Path, name: &str, is_dir: bool) -> Result<String, String> {
    if remote::is_remote(parent) {
        return remote::command(
            "create_path",
            serde_json::json!({"parent":parent,"name":name,"isDir":is_dir}),
        );
    }
    let parent_dir = expand_home(parent);
    let dest = resolve_under(&parent_dir, name)?;
    let label = file_label(&dest, name);

    if dest.exists() {
        return Err(already_exists(&label));
    }

    if is_dir {
        std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    } else {
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::File::create_new(&dest).map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                already_exists(&label)
            } else {
                e.to_string()
            }
        })?;
    }

    Ok(dest.to_string_lossy().into_owned())
}

/// Rename `path` to `name` (relative to the current parent; `/` nests).
pub fn rename_path(path: &Path, name: &str) -> Result<String, String> {
    if remote::is_remote(path) {
        return remote::command("rename_path", serde_json::json!({"path":path,"name":name}));
    }
    let from = expand_home(path);
    if std::fs::symlink_metadata(&from).is_err() {
        return Err(missing(&from));
    }
    let parent = from
        .parent()
        .ok_or_else(|| "File has no parent directory.".to_string())?;
    let dest = resolve_under(parent, name)?;
    if same_entry(&from, &dest) {
        if from == dest {
            return Ok(from.to_string_lossy().into_owned());
        }
        // Case-only rename on a case-insensitive filesystem.
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = parent.join(format!(
            ".{}.monocode-rename-{stamp}",
            file_label(&from, "tmp")
        ));
        document::rename_if_free(&from, &tmp).map_err(|e| e.to_string())?;
        if let Err(e) = document::rename_if_free(&tmp, &dest) {
            if let Err(rollback) = document::rename_if_free(&tmp, &from) {
                return Err(format!(
                    "{e}; original kept at {}: {rollback}",
                    tmp.display()
                ));
            }
            return Err(e.to_string());
        }
        return Ok(dest.to_string_lossy().into_owned());
    }
    if dest.exists() {
        return Err(already_exists(&file_label(&dest, name)));
    }
    if dest.starts_with(&from) {
        return Err("Cannot move a folder into itself.".into());
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    move_exclusive(&from, &dest)?;
    Ok(dest.to_string_lossy().into_owned())
}

/// The native frontend supplies the platform trash operation. Never fall
/// back to permanent removal if a local volume cannot provide a trash can.
pub fn delete_path(
    path: &Path,
    trash: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    if remote::is_remote(path) {
        return remote::command("delete_path", serde_json::json!({"path":path}));
    }
    let path = expand_home(path);
    std::fs::symlink_metadata(&path).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            missing(&path)
        } else {
            e.to_string()
        }
    })?;
    trash(&path)
}

/// Copy `from` into `dest_parent`, naming collisions `name copy.ext`,
/// `name copy 2.ext`, …. Returns the new path.
pub fn copy_path(from: &Path, dest_parent: &Path) -> Result<String, String> {
    if remote::is_remote(from) || remote::is_remote(dest_parent) {
        return remote::command(
            "copy_path",
            serde_json::json!({"from":from,"destParent":dest_parent}),
        );
    }
    let from = expand_home(from);
    if std::fs::symlink_metadata(&from).is_err() {
        return Err(missing(&from));
    }
    let dest_parent = expand_home(dest_parent);
    if !dest_parent.is_dir() {
        return Err(format!("{} is not a folder", dest_parent.display()));
    }
    if !from.is_symlink() && from.is_dir() && dir_contains(&from, &dest_parent) {
        return Err("Cannot paste a folder into itself.".into());
    }
    let name = unique_name_in(
        &dest_parent,
        &file_label(&from, from.to_str().unwrap_or("copy")),
    );
    let dest = dest_parent.join(&name);
    copy_recursive(&from, &dest)?;
    Ok(dest.to_string_lossy().into_owned())
}

/// Move `from` into `dest_parent`, keeping its name. Returns the new path.
pub fn move_path(from: &Path, dest_parent: &Path) -> Result<String, String> {
    if remote::is_remote(from) || remote::is_remote(dest_parent) {
        return remote::command(
            "move_path",
            serde_json::json!({"from":from,"destParent":dest_parent}),
        );
    }
    let from = expand_home(from);
    if std::fs::symlink_metadata(&from).is_err() {
        return Err(missing(&from));
    }
    let dest_parent = expand_home(dest_parent);
    if !dest_parent.is_dir() {
        return Err(format!("{} is not a folder", dest_parent.display()));
    }
    if !from.is_symlink() && from.is_dir() && dir_contains(&from, &dest_parent) {
        return Err("Cannot paste a folder into itself.".into());
    }
    let name = file_label(&from, from.to_str().unwrap_or("item"));
    let dest = dest_parent.join(&name);
    if same_entry(&from, &dest) {
        return Ok(from.to_string_lossy().into_owned());
    }
    if dest.exists() {
        return Err(already_exists(&name));
    }
    move_exclusive(&from, &dest)?;
    Ok(dest.to_string_lossy().into_owned())
}

fn move_exclusive(from: &Path, dest: &Path) -> Result<(), String> {
    match document::rename_if_free(from, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            Err(already_exists(&file_label(dest, "item")))
        }
        Err(e) if e.kind() == ErrorKind::CrossesDevices => move_across_volumes(from, dest),
        Err(e) => Err(e.to_string()),
    }
}

fn move_across_volumes(from: &Path, dest: &Path) -> Result<(), String> {
    move_across_volumes_with(from, dest, &mut sync_dir_durable)
}

fn move_across_volumes_with(
    from: &Path,
    dest: &Path,
    sync_dir: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let parent = dest.parent().ok_or("Missing destination parent")?;
    if !from.is_symlink() && from.is_dir() && dir_contains(from, parent) {
        return Err("Cannot move a folder into itself.".into());
    }
    // Publish only a complete tree. A competing creator wins even if it
    // arrived during the copy, and no source is removed on verification error.
    let staging = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
    let copy = staging.path().join("copy");
    copy_recursive(from, &copy)?;
    let mut verified = VerifiedEntries::new();
    verify_copy_with(from, &copy, &mut verified, false, sync_dir)
        .map_err(|e| format!("{}: {e}", from.display()))?;
    document::rename_if_free(&copy, dest).map_err(|e| e.to_string())?;
    // Confirm the published entry (and moved directory's parent link) is durable
    // on the destination volume before unlinking any source entry.
    let publish_sync = std::fs::symlink_metadata(dest).and_then(|meta| {
        if meta.is_dir() {
            sync_dir(dest)?;
        }
        sync_dir(parent)
    });
    if let Err(e) = publish_sync {
        return Err(format!(
            "Copied to {}, but could not confirm directory sync on disk; source kept: {e}",
            dest.display()
        ));
    }
    // Recheck each entry before unlinking it. Never recursively erase new
    // files that arrived after verification.
    verify_copy_with(from, dest, &mut verified, true, &mut |_| Ok(()))
        .map_err(|e| format!("{}: {e}", from.display()))
}

#[cfg(unix)]
fn sync_dir_durable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)?;
    dir.sync_all()
}

#[cfg(not(unix))]
fn sync_dir_durable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

// A same-content replacement is not the entry we verified. Keep both
// identities across publication, including directories and symlinks.
#[derive(PartialEq, Eq)]
struct MoveEntry {
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
}

impl MoveEntry {
    fn capture(meta: &std::fs::Metadata) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            #[cfg(unix)]
            inode: (meta.dev(), meta.ino()),
            #[cfg(not(unix))]
            created: meta.created().ok(),
            // Moving a directory and removing its children can change its mtime.
            modified: if meta.is_dir() {
                None
            } else {
                Some(meta.modified()?)
            },
        })
    }
}

type VerifiedEntries = std::collections::HashMap<PathBuf, (MoveEntry, MoveEntry)>;

fn verify_copy(
    from: &Path,
    to: &Path,
    verified: &mut VerifiedEntries,
    remove: bool,
) -> std::io::Result<()> {
    verify_copy_with(from, to, verified, remove, &mut sync_dir_durable)
}

fn verify_copy_with(
    from: &Path,
    to: &Path,
    verified: &mut VerifiedEntries,
    remove: bool,
    sync_dir: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Read;
    let changed = || std::io::Error::other("Copy verification failed");
    let source = std::fs::symlink_metadata(from)?;
    let target = std::fs::symlink_metadata(to)?;
    if source.file_type() != target.file_type() {
        return Err(changed());
    }
    let pair = (MoveEntry::capture(&source)?, MoveEntry::capture(&target)?);
    if remove && verified.get(from) != Some(&pair) {
        return Err(changed());
    }
    if source.is_dir() {
        let names = |path: &Path| {
            std::fs::read_dir(path)?
                .map(|item| item.map(|entry| entry.file_name()))
                .collect::<std::io::Result<HashSet<_>>>()
        };
        let entries = names(from)?;
        if entries != names(to)? {
            return Err(changed());
        }
        for name in entries {
            verify_copy_with(
                &from.join(&name),
                &to.join(&name),
                verified,
                remove,
                sync_dir,
            )?;
        }
        if !remove {
            verify_dir_metadata(from, to)?;
            sync_dir(to)?;
        }
    } else if source.is_symlink() {
        if std::fs::read_link(from)? != std::fs::read_link(to)? {
            return Err(changed());
        }
    } else if source.is_file() && source.len() == target.len() {
        let mut left = std::fs::File::open(from)?;
        let mut right = std::fs::File::open(to)?;
        let (mut a, mut b) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
        loop {
            let n = left.read(&mut a)?;
            if n == 0 {
                break;
            }
            right.read_exact(&mut b[..n])?;
            if a[..n] != b[..n] {
                return Err(changed());
            }
        }
        if right.read(&mut b[..1])? != 0
            || (cfg!(unix) && !document::same_file(&left, from))
            || (cfg!(unix) && !document::same_file(&right, to))
            || left.metadata()?.modified()? != source.modified()?
            || right.metadata()?.modified()? != target.modified()?
        {
            return Err(changed());
        }
        if cfg!(unix) && !remove {
            right.sync_all()?;
        }
    } else {
        return Err(changed());
    }
    if !remove {
        verified.insert(from.to_owned(), pair);
        return Ok(());
    }
    if MoveEntry::capture(&std::fs::symlink_metadata(from)?)? != pair.0
        || MoveEntry::capture(&std::fs::symlink_metadata(to)?)? != pair.1
    {
        return Err(changed());
    }
    verified.remove(from);
    if source.is_dir() {
        std::fs::remove_dir(from)?;
    } else {
        std::fs::remove_file(from)?;
    }
    Ok(())
}

/// Open a local file with its registered application. Run off the UI thread.
pub fn open_path_with_default_app(path: &Path) -> Result<(), String> {
    if remote::is_remote(path) {
        return Err("This isn’t available for projects on another machine yet.".into());
    }
    let path = expand_home(path);
    if !path.exists() {
        return Err(missing(&path));
    }
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = Command::new("xdg-open");
    command.arg(&path);
    crate::process::configure_child(&mut command);
    let output = command.output().map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let reason = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if reason.is_empty() {
            "No application could open this file.".into()
        } else {
            reason
        })
    }
}

/// Show `path` in Finder / Explorer, or open its folder elsewhere.
/// Blocking on Linux, where `xdg-open` may wait for the file manager.
pub fn reveal_path(path: &Path) -> Result<(), String> {
    if remote::is_remote(path) {
        return Err("This isn’t available for projects on another machine yet.".into());
    }
    let path = expand_home(path);
    if !path.exists() {
        return Err(missing(&path));
    }
    #[cfg(target_os = "macos")]
    {
        let path_str = path.to_str().ok_or_else(|| "Invalid path".to_string())?;
        let mut command = Command::new("open");
        command.args(["-R", path_str]);
        crate::process::configure_child(&mut command);
        let status = command.status().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("Could not reveal in Finder.".into());
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // explorer.exe returns 1 even when it opened the folder.
        let path_str = path.to_string_lossy().replace('/', "\\");
        // Only the path may be quoted: explorer ignores a quoted `/select,` switch.
        let mut command = Command::new("explorer");
        command.raw_arg(format!("/select,\"{path_str}\""));
        crate::process::configure_child(&mut command);
        command.spawn().map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let parent = path
            .parent()
            .ok_or_else(|| "File has no parent directory.".to_string())?;
        let mut command = Command::new("xdg-open");
        command.arg(parent);
        crate::process::configure_child(&mut command);
        let status = command.status().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("Could not open the containing folder.".into());
        }
        Ok(())
    }
}

fn same_entry(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let Ok(a_meta) = std::fs::symlink_metadata(a) else {
        return false;
    };
    let Ok(b_meta) = std::fs::symlink_metadata(b) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a_meta.dev() == b_meta.dev() && a_meta.ino() == b_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a_meta, b_meta);
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
    }
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

fn unique_name_in(dir: &Path, name: &str) -> String {
    let (stem, ext) = split_stem_ext(name);
    let mut n = 0u32;
    loop {
        let candidate = match n {
            0 => name.to_string(),
            1 => format!("{stem} copy{ext}"),
            _ => format!("{stem} copy {n}{ext}"),
        };
        if !dir.join(&candidate).exists() && !dir.join(&candidate).is_symlink() {
            return candidate;
        }
        n += 1;
        if n > 1000 {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            return format!("{stem} copy {stamp}{ext}");
        }
    }
}

fn copy_recursive(from: &Path, to: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(from).map_err(|e| format!("{}: {e}", from.display()))?;
    if meta.is_symlink() {
        let target = std::fs::read_link(from).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(target, to);
        #[cfg(windows)]
        let result = {
            use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
            if meta.file_type().is_symlink_dir() {
                symlink_dir(target, to)
            } else {
                symlink_file(target, to)
            }
        };
        return result.map_err(|e| format!("{}: {e}", to.display()));
    }
    if meta.is_dir() {
        std::fs::create_dir(to).map_err(|e| format!("{}: {e}", to.display()))?;
        for ent in std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
            let ent = ent.map_err(|e| e.to_string())?;
            copy_recursive(&ent.path(), &to.join(ent.file_name()))?;
        }
        std::fs::set_permissions(to, meta.permissions()).map_err(|e| e.to_string())?;
        copy_dir_metadata(from, to).map_err(|e| format!("{}: {e}", to.display()))
    } else if meta.is_file() {
        copy_new_file(from, to).map_err(|e| format!("{}: {e}", to.display()))
    } else {
        Err(format!("Unsupported file type: {}", from.display()))
    }
}

#[cfg(target_os = "macos")]
fn open_dir_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(target_os = "macos")]
fn copy_dir_metadata(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let src = open_dir_nofollow(from)?;
    let dst = open_dir_nofollow(to)?;
    // Preserve Finder tags/extended attributes and ACLs after copying children
    // so restrictive source ACLs do not block populating the subtree.
    // SAFETY: both descriptors remain open for the entire call.
    if unsafe {
        libc::fcopyfile(
            src.as_raw_fd(),
            dst.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_XATTR | libc::COPYFILE_ACL,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn copy_dir_metadata(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn is_ephemeral_xattr(name: &[u8]) -> bool {
    matches!(
        name,
        b"com.apple.provenance" | b"com.apple.macl" | b"com.apple.decmpfs"
    )
}

#[cfg(target_os = "macos")]
fn read_dir_xattrs(
    fd: std::os::fd::RawFd,
) -> std::io::Result<std::collections::BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut attrs = std::collections::BTreeMap::new();
    // SAFETY: `fd` is an open directory descriptor; querying size passes null/0.
    let size = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) };
    if size < 0 {
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP)) {
            return Ok(attrs);
        }
        return Err(err);
    }
    if size == 0 {
        return Ok(attrs);
    }
    let mut names = vec![0u8; size as usize];
    // SAFETY: `names` is writable for `names.len()` bytes.
    let n = unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len(), 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    names.truncate(n as usize);
    for name in names.split(|&b| b == 0).filter(|name| !name.is_empty()) {
        if is_ephemeral_xattr(name) {
            continue;
        }
        let cname = std::ffi::CString::new(name)
            .map_err(|_| std::io::Error::other("Invalid extended attribute name"))?;
        // SAFETY: `cname` is NUL-terminated; querying size passes null/0.
        let len = unsafe { libc::fgetxattr(fd, cname.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
        if len < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut value = vec![0u8; len as usize];
        if len > 0 {
            // SAFETY: `value` is writable for `value.len()` bytes.
            let read = unsafe {
                libc::fgetxattr(
                    fd,
                    cname.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            };
            if read < 0 {
                return Err(std::io::Error::last_os_error());
            }
            value.truncate(read as usize);
        }
        attrs.insert(name.to_vec(), value);
    }
    Ok(attrs)
}

#[cfg(target_os = "macos")]
fn read_dir_acl(fd: std::os::fd::RawFd) -> std::io::Result<Option<String>> {
    const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
    extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_int) -> *mut libc::c_void;
        fn acl_to_text(acl: *mut libc::c_void, len_p: *mut libc::ssize_t) -> *mut libc::c_char;
        fn acl_free(obj_p: *mut libc::c_void) -> libc::c_int;
    }
    // SAFETY: `fd` is an open directory descriptor; every non-null allocation
    // returned by libSystem is freed with `acl_free`.
    let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTSUP | libc::EOPNOTSUPP) => Ok(None),
            _ => Err(err),
        };
    }
    let mut len: libc::ssize_t = 0;
    let text_ptr = unsafe { acl_to_text(acl, &mut len) };
    unsafe {
        acl_free(acl);
    }
    if text_ptr.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(text_ptr.cast::<u8>(), len.max(0) as usize) }.to_vec();
    unsafe {
        acl_free(text_ptr.cast());
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

#[cfg(target_os = "macos")]
fn verify_dir_metadata(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let src = open_dir_nofollow(from)?;
    let dst = open_dir_nofollow(to)?;
    let src_xattrs = read_dir_xattrs(src.as_raw_fd())?;
    if !src_xattrs.is_empty() {
        let dst_xattrs = read_dir_xattrs(dst.as_raw_fd())?;
        for (name, value) in &src_xattrs {
            if dst_xattrs.get(name) != Some(value) {
                return Err(std::io::Error::other(
                    "Destination could not preserve directory extended attributes",
                ));
            }
        }
    }
    if let Some(src_acl) = read_dir_acl(src.as_raw_fd())? {
        let dst_acl = read_dir_acl(dst.as_raw_fd())?;
        if dst_acl.as_deref() != Some(src_acl.as_str()) {
            return Err(std::io::Error::other(
                "Destination could not preserve directory ACL",
            ));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn verify_dir_metadata(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_new_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    let flags = libc::COPYFILE_DATA
        | libc::COPYFILE_METADATA
        | libc::COPYFILE_EXCL
        | libc::COPYFILE_NOFOLLOW;
    // SAFETY: both paths are NUL terminated. No callback state is needed.
    if unsafe { libc::copyfile(from.as_ptr(), to.as_ptr(), std::ptr::null_mut(), flags) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn copy_new_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut input = options.open(from)?;
    let mut output = std::fs::File::create_new(to)?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    output.set_permissions(input.metadata()?.permissions())
}

fn dir_contains(dir: &Path, dest_parent: &Path) -> bool {
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let dest_parent =
        std::fs::canonicalize(dest_parent).unwrap_or_else(|_| dest_parent.to_path_buf());
    dest_parent.starts_with(&dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn ignored_names(entries: &[DirEntry]) -> Vec<String> {
        entries
            .iter()
            .filter(|e| e.ignored)
            .map(|e| e.name.clone())
            .collect()
    }

    fn is_ignored(dir: &Path, name: &str) -> bool {
        ignored_names(&list_dir(dir).unwrap())
            .iter()
            .any(|n| n == name)
    }

    #[test]
    fn split_stem_ext_keeps_dotfiles_whole() {
        assert_eq!(split_stem_ext("foo.ts"), ("foo", ".ts"));
        assert_eq!(split_stem_ext("foo.d.ts"), ("foo.d", ".ts"));
        assert_eq!(split_stem_ext(".gitignore"), (".gitignore", ""));
        assert_eq!(split_stem_ext("Makefile"), ("Makefile", ""));
    }

    #[test]
    fn create_rename_delete_and_copy_round_trip() {
        let dir = tmp();
        let dir = dir.path();
        let created = create_path(dir, "docs/notes.md", false).unwrap();
        assert_eq!(PathBuf::from(&created), dir.join("docs/notes.md"));
        assert!(create_path(dir, "docs/notes.md", false)
            .unwrap_err()
            .contains("notes.md already exists"));
        assert!(create_path(dir, "/abs", false)
            .unwrap_err()
            .contains("cannot start with a slash"));
        assert!(create_path(dir, "  /", true).is_err());
        assert!(create_path(dir, "a/../b", true)
            .unwrap_err()
            .contains("is not valid"));
        assert!(Path::new(&create_path(dir, "nested/folder/", true).unwrap()).is_dir());

        let file = dir.join("notes.md");
        std::fs::write(&file, "hi\n").unwrap();
        let renamed = rename_path(&file, "readme.md").unwrap();
        assert!(Path::new(&renamed).ends_with("readme.md"));
        assert!(!file.exists());
        assert_eq!(std::fs::read_to_string(&renamed).unwrap(), "hi\n");

        let copied = copy_path(Path::new(&renamed), dir).unwrap();
        assert!(Path::new(&copied).ends_with("readme copy.md"));
        let again = copy_path(Path::new(&renamed), dir).unwrap();
        assert!(Path::new(&again).ends_with("readme copy 2.md"));
        assert_eq!(std::fs::read_to_string(&copied).unwrap(), "hi\n");

        let nested = dir.join("docs");
        let moved = move_path(Path::new(&copied), &nested).unwrap();
        assert!(Path::new(&moved).ends_with("docs/readme copy.md"));
        assert!(!Path::new(&copied).exists());
        assert_eq!(move_path(Path::new(&moved), &nested).unwrap(), moved);

        let trash = dir.join("trash");
        std::fs::create_dir(&trash).unwrap();
        let recycle = |path: &Path| move_path(path, &trash).map(|_| ());
        assert!(delete_path(Path::new(&renamed), |_| Err("offline".into())).is_err());
        assert_eq!(std::fs::read(&renamed).unwrap(), b"hi\n");
        delete_path(Path::new(&renamed), recycle).unwrap();
        assert_eq!(std::fs::read(trash.join("readme.md")).unwrap(), b"hi\n");
        assert!(!Path::new(&renamed).exists());
        delete_path(&nested, recycle).unwrap();
        assert!(!nested.exists());
        assert!(trash.join("docs/readme copy.md").is_file());
        move_path(&trash.join("docs"), dir).unwrap();
        assert!(nested.join("readme copy.md").is_file());
        delete_path(&nested, recycle).unwrap();
        assert!(delete_path(&nested, recycle)
            .unwrap_err()
            .ends_with("No such file or directory"));
    }

    #[test]
    fn late_collision_and_corrupt_copy_keep_the_source() {
        let root = tmp();
        let a = root.path().join("a");
        let b = root.path().join("b");
        std::fs::write(&a, "mine").unwrap();
        // Another process wins after the UI's existence check.
        std::fs::write(&b, "late").unwrap();
        assert!(move_exclusive(&a, &b).is_err());
        assert!(move_across_volumes(&a, &b).is_err());
        assert!(copy_recursive(&a, &b).is_err());
        assert!(verify_copy(&a, &b, &mut VerifiedEntries::new(), false).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"late");
        assert_eq!(std::fs::read(&a).unwrap(), b"mine");
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("large"), vec![42; 150_000]).unwrap();
        let moved = root.path().join("moved");
        move_across_volumes(&dir, &moved).unwrap();
        assert!(!dir.exists());
        assert_eq!(
            std::fs::read(moved.join("large")).unwrap(),
            vec![42; 150_000]
        );
    }

    #[test]
    fn cross_volume_move_syncs_directories_bottom_up_and_parent_before_removing_source() {
        let root = tmp();
        let src = root.path().join("src");
        let sub = src.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("leaf.txt"), b"payload").unwrap();
        let target_parent = root.path().join("target");
        std::fs::create_dir(&target_parent).unwrap();
        let dest = target_parent.join("moved");

        let mut synced = Vec::new();
        move_across_volumes_with(&src, &dest, &mut |path| {
            // Source must remain intact until every durability sync completes.
            assert!(src.join("sub/leaf.txt").is_file());
            synced.push(path.to_path_buf());
            sync_dir_durable(path)
        })
        .unwrap();

        assert!(!src.exists());
        assert_eq!(
            std::fs::read(dest.join("sub/leaf.txt")).unwrap(),
            b"payload"
        );
        assert_eq!(synced.len(), 4);
        assert!(synced[0].ends_with("copy/sub"));
        assert!(synced[1].ends_with("copy"));
        assert_eq!(synced[2], dest);
        assert_eq!(synced[3], target_parent);
    }

    #[test]
    fn cross_volume_move_keeps_source_when_directory_sync_fails() {
        let root = tmp();
        let src_dir = root.path().join("src_dir");
        std::fs::create_dir_all(src_dir.join("sub")).unwrap();
        std::fs::write(src_dir.join("sub/data.txt"), b"keep-me").unwrap();
        let target_parent = root.path().join("target");
        std::fs::create_dir(&target_parent).unwrap();

        // Failure while syncing a staged subdirectory prevents publication and keeps source.
        let unstaged_dest = target_parent.join("unstaged");
        let err = move_across_volumes_with(&src_dir, &unstaged_dest, &mut |path| {
            if path.ends_with("copy/sub") {
                return Err(std::io::Error::new(
                    ErrorKind::Unsupported,
                    "sync unsupported",
                ));
            }
            sync_dir_durable(path)
        })
        .unwrap_err();
        assert!(err.contains("sync unsupported"));
        assert!(!unstaged_dest.exists());
        assert_eq!(
            std::fs::read(src_dir.join("sub/data.txt")).unwrap(),
            b"keep-me"
        );

        // Failure while syncing the published parent keeps both the copy and the source.
        let dest = target_parent.join("moved_dir");
        let err = move_across_volumes_with(&src_dir, &dest, &mut |path| {
            if path == target_parent {
                return Err(std::io::Error::new(
                    ErrorKind::Unsupported,
                    "parent sync unsupported",
                ));
            }
            sync_dir_durable(path)
        })
        .unwrap_err();
        assert!(err.contains("source kept"));
        assert!(err.contains("parent sync unsupported"));
        assert_eq!(
            std::fs::read(src_dir.join("sub/data.txt")).unwrap(),
            b"keep-me"
        );
        assert_eq!(
            std::fs::read(dest.join("sub/data.txt")).unwrap(),
            b"keep-me"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cross_volume_move_preserves_directory_finder_tags_and_acls() {
        use std::os::fd::AsRawFd;
        let root = tmp();
        let src = root.path().join("tagged");
        let sub = src.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("note.txt"), b"hello").unwrap();

        let tag_key = b"com.apple.metadata:_kMDItemUserTags";
        let tag_value = b"Blue\n4";
        for dir in [&src, &sub] {
            let status = Command::new("xattr")
                .args(["-w", "com.apple.metadata:_kMDItemUserTags", "Blue\n4"])
                .arg(dir)
                .status()
                .unwrap();
            assert!(status.success());
            let status = Command::new("chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(dir)
                .status()
                .unwrap();
            assert!(status.success());
        }

        let expected_acl = read_dir_acl(open_dir_nofollow(&src).unwrap().as_raw_fd())
            .unwrap()
            .expect("source directory should have ACL");
        let dest = root.path().join("moved-tagged");
        move_across_volumes(&src, &dest).unwrap();

        assert!(!src.exists());
        assert_eq!(
            std::fs::read(dest.join("nested/note.txt")).unwrap(),
            b"hello"
        );
        for dir in [&dest, &dest.join("nested")] {
            let fd = open_dir_nofollow(dir).unwrap();
            let xattrs = read_dir_xattrs(fd.as_raw_fd()).unwrap();
            assert_eq!(
                xattrs.get(tag_key.as_slice()).map(Vec::as_slice),
                Some(tag_value.as_slice())
            );
            assert_eq!(
                read_dir_acl(fd.as_raw_fd()).unwrap().as_deref(),
                Some(expected_acl.as_str())
            );
            let _ = Command::new("chmod").arg("-N").arg(dir).status();
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cross_volume_move_rejects_lost_directory_xattr_or_acl_before_unlinking_source() {
        let root = tmp();
        let src = root.path().join("src");
        std::fs::create_dir(&src).unwrap();
        assert!(Command::new("xattr")
            .args(["-w", "com.apple.metadata:_kMDItemUserTags", "Red\n6"])
            .arg(&src)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("chmod")
            .args(["+a", "everyone allow readattr"])
            .arg(&src)
            .status()
            .unwrap()
            .success());

        // Case 1: destination lost the directory xattr.
        let staged_no_xattr = root.path().join("staged_no_xattr");
        copy_recursive(&src, &staged_no_xattr).unwrap();
        assert!(Command::new("xattr")
            .args(["-d", "com.apple.metadata:_kMDItemUserTags"])
            .arg(&staged_no_xattr)
            .status()
            .unwrap()
            .success());
        let err = verify_copy(&src, &staged_no_xattr, &mut VerifiedEntries::new(), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("extended attributes"));
        assert!(src.is_dir());

        // Case 2: destination lost the directory ACL.
        let staged_no_acl = root.path().join("staged_no_acl");
        copy_recursive(&src, &staged_no_acl).unwrap();
        assert!(Command::new("chmod")
            .arg("-N")
            .arg(&staged_no_acl)
            .status()
            .unwrap()
            .success());
        let err = verify_copy(&src, &staged_no_acl, &mut VerifiedEntries::new(), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ACL"));
        assert!(src.is_dir());

        let _ = Command::new("chmod").arg("-N").arg(&src).status();
        let _ = Command::new("chmod")
            .arg("-N")
            .arg(&staged_no_xattr)
            .status();
    }

    #[cfg(unix)]
    #[test]
    fn publishing_a_cross_volume_copy_never_unlinks_same_byte_replacements() {
        for replace_source in [true, false] {
            let root = tmp();
            let source = root.path().join("source");
            let staged = root.path().join("staged");
            let dest = root.path().join("dest");
            std::fs::write(&source, b"identical").unwrap();
            copy_recursive(&source, &staged).unwrap();
            let mut verified = VerifiedEntries::new();
            verify_copy(&source, &staged, &mut verified, false).unwrap();
            document::rename_if_free(&staged, &dest).unwrap();
            let replaced = if replace_source { &source } else { &dest };
            std::fs::rename(replaced, root.path().join("old")).unwrap();
            std::fs::write(replaced, b"identical").unwrap();
            assert!(verify_copy(&source, &dest, &mut verified, true).is_err());
            assert_eq!(std::fs::read(&source).unwrap(), b"identical");
            assert_eq!(std::fs::read(&dest).unwrap(), b"identical");
        }
    }

    #[test]
    fn rename_refuses_collisions_and_moving_into_itself() {
        let dir = tmp();
        let dir = dir.path();
        std::fs::write(dir.join("a.txt"), "").unwrap();
        std::fs::write(dir.join("b.txt"), "").unwrap();
        std::fs::create_dir(dir.join("src")).unwrap();
        assert!(rename_path(&dir.join("a.txt"), "b.txt")
            .unwrap_err()
            .contains("b.txt already exists"));
        assert_eq!(
            rename_path(&dir.join("src"), "src/inner").unwrap_err(),
            "Cannot move a folder into itself."
        );
        let nested = rename_path(&dir.join("a.txt"), "deep/er/a.txt").unwrap();
        assert!(Path::new(&nested).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn copying_a_cycle_and_dangling_links_preserves_the_links() {
        use std::os::unix::fs::symlink;
        let root = tmp();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        symlink(".", source.join("cycle")).unwrap();
        symlink("../gone", source.join("broken")).unwrap();
        let copy = PathBuf::from(copy_path(&source, root.path()).unwrap());
        assert_eq!(
            std::fs::read_link(copy.join("cycle")).unwrap(),
            Path::new(".")
        );
        assert_eq!(
            std::fs::read_link(copy.join("broken")).unwrap(),
            Path::new("../gone")
        );
        let link = copy_path(&source.join("broken"), &source).unwrap();
        assert_eq!(std::fs::read_link(link).unwrap(), Path::new("../gone"));
    }

    #[test]
    fn copy_folder_gets_a_unique_name_and_rejects_paste_into_self() {
        let dir = tmp();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn a() {}\n").unwrap();
        let copied = copy_path(&src, dir.path()).unwrap();
        assert!(Path::new(&copied).ends_with("src copy"));
        assert!(Path::new(&copied).join("a.rs").exists());
        assert!(copy_path(&src, &src).unwrap_err().contains("itself"));
        assert!(move_path(&src, &src).unwrap_err().contains("itself"));
        assert!(copy_path(&src, &src.join("a.rs"))
            .unwrap_err()
            .ends_with("is not a folder"));
    }

    #[cfg(unix)]
    #[test]
    fn copy_rejects_paste_into_self_through_a_symlink_alias() {
        let dir = tmp();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn a() {}\n").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&src, &alias).unwrap();
        assert!(copy_path(&src, &alias).unwrap_err().contains("itself"));
        assert!(move_path(&src, &alias).unwrap_err().contains("itself"));
    }

    #[test]
    fn list_dir_sorts_numbered_names_naturally_with_folders_first() {
        let dir = tmp();
        for name in [
            "chapter-100.md",
            "chapter-11.md",
            "chapter-09.md",
            "chapter-10.md",
            "Chapter-2.md",
            ".DS_Store",
        ] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        for name in ["volume-10", "volume-2"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let entries = list_dir(dir.path()).unwrap();
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "volume-2",
                "volume-10",
                "Chapter-2.md",
                "chapter-09.md",
                "chapter-10.md",
                "chapter-11.md",
                "chapter-100.md",
            ]
        );
        assert!(entries[0].is_dir && !entries[2].is_dir);
        assert_eq!(entries[0].path, path_to_js(&dir.path().join("volume-2")));
    }

    #[test]
    fn natural_name_sort_handles_multiple_and_large_numbers() {
        let mut names = [
            "part-2-chapter-10",
            "part-10-chapter-1",
            "part-2-chapter-2",
            "part-2-chapter-999999999999999999999999999999",
        ];
        names.sort_by(|a, b| compare_natural_names(a, b));
        assert_eq!(
            names,
            [
                "part-2-chapter-2",
                "part-2-chapter-10",
                "part-2-chapter-999999999999999999999999999999",
                "part-10-chapter-1",
            ]
        );
    }

    #[test]
    fn grouped_ignore_checks_keep_nested_rules_and_same_names_distinct() {
        let dir = tmp();
        let root = dir.path();
        assert!(Command::new("git")
            .arg("init")
            .current_dir(root)
            .output()
            .unwrap()
            .status
            .success());
        std::fs::write(root.join(".gitignore"), "left/*.log\n").unwrap();
        let dirs = [root.join("left"), root.join("right")];
        for dir in &dirs {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("same.log"), "x").unwrap();
        }
        let result = list_dirs(root, &dirs);
        assert!(result[0].as_ref().unwrap()[0].ignored);
        assert!(!result[1].as_ref().unwrap()[0].ignored);
    }

    #[test]
    fn list_dir_marks_ignored_with_git_semantics() {
        let dir = tmp();
        let dir = dir.path();
        let init = Command::new("git").args(["init"]).current_dir(dir).output();
        let Ok(init) = init else { return };
        if !init.status.success() {
            return;
        }
        std::fs::write(
            dir.join(".gitignore"),
            "*.zzlog\n!keep.zzlog\n/zz-dist\nzz-build/\nnested/*.zztmp\n",
        )
        .unwrap();
        std::fs::write(dir.join("a.zzlog"), "x\n").unwrap();
        std::fs::write(dir.join("keep.zzlog"), "x\n").unwrap();
        std::fs::write(dir.join("zz-build"), "x\n").unwrap();
        std::fs::create_dir_all(dir.join("zz-dist")).unwrap();
        std::fs::create_dir_all(dir.join("src").join("zz-dist")).unwrap();
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested").join("x.zztmp"), "x\n").unwrap();
        std::fs::write(dir.join("nested").join("x.txt"), "x\n").unwrap();

        assert!(is_ignored(dir, ".git"));
        assert!(is_ignored(dir, "a.zzlog"));
        assert!(!is_ignored(dir, "keep.zzlog"));
        assert!(is_ignored(dir, "zz-dist"));
        assert!(!is_ignored(&dir.join("src"), "zz-dist"));
        assert!(!is_ignored(dir, "zz-build"));
        assert!(is_ignored(&dir.join("nested"), "x.zztmp"));
        assert!(!is_ignored(&dir.join("nested"), "x.txt"));
    }

    #[test]
    fn list_dir_falls_back_to_name_parser_outside_git() {
        let dir = tmp();
        let dir = dir.path();
        std::fs::write(dir.join(".gitignore"), "secret.txt\n*.log\n").unwrap();
        std::fs::write(dir.join("secret.txt"), "x\n").unwrap();
        std::fs::write(dir.join("a.log"), "x\n").unwrap();
        std::fs::write(dir.join("app.ts"), "x\n").unwrap();
        let mut ignored = ignored_names(&list_dir(dir).unwrap());
        ignored.sort_unstable();
        assert_eq!(ignored, vec!["a.log", "secret.txt"]);
    }

    #[test]
    fn list_dir_reports_missing_folder() {
        let dir = tmp();
        let missing = dir.path().join("gone");
        assert!(list_dir(&missing)
            .unwrap_err()
            .starts_with(&missing.display().to_string()));
    }
}
