//! The working-tree and commit reads behind the unified review, and partial
//! staging. Ported from fs.rs `git_file_diff_for`, `git_commit_files_for`,
//! `git_commit_file_diff_for` and `git_stage_contents_for`.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, Read},
    path::{Path, PathBuf},
};

/// fs.rs `MAX_TEXT_FILE_BYTES`: larger sides show as too large to diff.
pub const MAX_TEXT_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    pub relative: String,
    pub status: String,
    pub original: String,
    pub current: String,
    pub binary: bool,
    pub too_large: bool,
}

/// Changed files and counts, without the branch and upstream reads.
pub fn diff_files(cwd: &Path) -> Result<DiffIndex, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command("git_diff_files", json!({"cwd":cwd}));
    }
    StatusReader::default().local(&expand_home(cwd), false)
}

/// Revalidate the review's file list without computing every file's line
/// counts or querying remotes. Loaded diffs supply their own exact counts.
pub fn review_index(cwd: &Path, previous: Option<&DiffIndex>) -> Result<DiffIndex, String> {
    if remote_workspace::is_remote(cwd) {
        return diff_files(cwd);
    }
    let root = expand_home(cwd);
    let status = git_checked_output(
        &root,
        &[
            "--literal-pathspecs",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--",
            ".",
        ],
    )
    .map_err(|_| "Could not read Git status".to_string())?;
    let status = String::from_utf8(status).map_err(|_| "Invalid UTF-8 in Git status")?;
    let prefix = show_prefix(&root)?;
    let previous: HashMap<_, _> = previous
        .into_iter()
        .flat_map(|i| &i.files)
        .map(|f| (f.relative.as_str(), f))
        .collect();
    let mut files = Vec::new();
    for record in status.split('\0').filter(|r| !r.is_empty()) {
        let bytes = record.as_bytes();
        if bytes.len() < 4 {
            continue;
        }
        let Some(relative) = record[3..].strip_prefix(&prefix) else {
            continue;
        };
        let untracked = &bytes[..2] == b"??";
        let (x, y) = (bytes[0], bytes[1]);
        let old = previous.get(relative);
        files.push(ChangedFile {
            path: path_to_js(&root.join(relative)),
            relative: relative.to_string(),
            status: if untracked {
                "untracked"
            } else if x == b'D' || y == b'D' {
                "deleted"
            } else if x == b'A' {
                "added"
            } else {
                "modified"
            }
            .into(),
            additions: old.map_or(0, |f| f.additions),
            deletions: old.map_or(0, |f| f.deletions),
            staged: !untracked && x != b' ',
            unstaged: untracked || y != b' ',
        });
    }
    files.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(DiffIndex {
        head: git_stdout(&root, &["rev-parse", "HEAD"]),
        files,
        ..Default::default()
    })
}

/// The inputs to one diff, without reading its contents. Index object IDs
/// invalidate only the affected paths; disk metadata also catches edits that
/// leave Git's status and line counts unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiffVersion {
    index: String,
    head: Option<String>,
    disk: Option<DiskVersion>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiskVersion {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

pub fn file_diff_versions(
    cwd: &Path,
    snapshot: &DiffIndex,
) -> Result<HashMap<String, FileDiffVersion>, String> {
    if remote_workspace::is_remote(cwd) {
        // The host exposes no index object IDs. Fingerprint the bounded diff
        // contents so equal line counts cannot hide an external host edit.
        use sha2::{Digest, Sha256};
        let mut versions = HashMap::new();
        for file in &snapshot.files {
            for staged in [true, false] {
                if if staged { !file.staged } else { !file.unstaged } {
                    continue;
                }
                let diff = file_diff(cwd, &file.relative, staged)?;
                let bytes = serde_json::to_vec(&diff).map_err(|error| error.to_string())?;
                versions.insert(
                    format!(
                        "{}:{}",
                        if staged { "staged" } else { "unstaged" },
                        file.relative
                    ),
                    FileDiffVersion {
                        index: format!("{:x}", Sha256::digest(bytes)),
                        head: snapshot.head.clone(),
                        disk: None,
                    },
                );
            }
        }
        return Ok(versions);
    }
    let root = expand_home(cwd);
    let listing = git_run(&root, &["ls-files", "--stage", "-z", "--", "."])
        .ok_or_else(|| "Could not read Git index versions".to_string())?;
    let mut index: HashMap<&str, String> = HashMap::new();
    for record in listing.split('\0') {
        if let Some((version, path)) = record.split_once('\t') {
            let entry = index.entry(path).or_default();
            entry.push_str(version);
            entry.push('\n');
        }
    }
    let mut versions = HashMap::new();
    for file in &snapshot.files {
        let indexed = index
            .get(file.relative.as_str())
            .cloned()
            .unwrap_or_default();
        if file.staged {
            versions.insert(
                format!("staged:{}", file.relative),
                FileDiffVersion {
                    index: indexed.clone(),
                    head: snapshot.head.clone(),
                    disk: None,
                },
            );
        }
        if file.unstaged {
            let disk = match std::fs::metadata(root.join(&file.relative)) {
                Ok(meta) => Some(DiskVersion {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    created: meta.created().ok(),
                    #[cfg(unix)]
                    identity: {
                        use std::os::unix::fs::MetadataExt;
                        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
                    },
                }),
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => return Err(error.to_string()),
            };
            versions.insert(
                format!("unstaged:{}", file.relative),
                FileDiffVersion {
                    index: indexed,
                    head: None,
                    disk,
                },
            );
        }
    }
    Ok(versions)
}

/// The index state a displayed diff was built from. Staging one hunk rewrites
/// the whole entry, so it may only happen while that state still holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageBase(Option<IndexEntry>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexEntry {
    mode: String,
    oid: String,
}

const INDEX_CHANGED: &str =
    "The staged version of this file changed since this diff was loaded. Nothing was staged.";
const INDEX_BUSY: &str = "Another Git process is using this repository. Try again.";

/// One file's index or HEAD side against its other side. `staged` compares
/// HEAD with the index; otherwise the index with the working tree.
pub fn file_diff(cwd: &Path, relative: &str, staged: bool) -> Result<FileDiff, String> {
    file_diff_with_base(cwd, relative, staged).map(|(diff, _)| diff)
}

/// `file_diff`, plus the base [`stage_contents`] needs to stage one hunk.
/// There is none when the shown text cannot be written back byte for byte.
pub fn file_diff_with_base(
    cwd: &Path,
    relative: &str,
    staged: bool,
) -> Result<(FileDiff, Option<StageBase>), String> {
    if remote_workspace::is_remote(cwd) {
        let diff: FileDiff = remote_workspace::command(
            "git_file_diff",
            json!({"cwd":cwd,"relative":relative,"staged":staged}),
        )?;
        // The host returns decoded text (even an empty string on blob
        // errors), no OID/mode and no compare-and-set. Whole-file only.
        return Ok((diff, None));
    }
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    if !git_is_work_tree(&root) {
        return Err("Not a git repository".into());
    }
    let indexed = index_entry(&root, &relative)?;
    let original = if staged && head_exists(&root)? {
        tree_side(&root, "HEAD", &relative, false)?
    } else {
        Side::Absent
    };
    working_diff(&root, relative, staged, indexed, original, |entry| {
        entry.side(&root)
    })
}

fn working_diff(
    root: &Path,
    relative: String,
    staged: bool,
    indexed: Indexed,
    original: Side,
    side: impl FnOnce(&Indexed) -> Result<Side, String>,
) -> Result<(FileDiff, Option<StageBase>), String> {
    let abs = root.join(&relative);
    let (original, current, base) = if staged {
        (original, side(&indexed)?, None)
    } else {
        let (current, regular) = disk_side(&abs)?;
        let original = match (&current, &indexed) {
            // Nothing will be shown, so the index side need not be read.
            (Side::TooLarge, Indexed::Entry(_)) => Side::TooLarge,
            _ => side(&indexed)?,
        };
        let base = match &indexed {
            _ if !regular || !original.is_text() || !current.is_text() => None,
            Indexed::Conflict => None,
            Indexed::Absent => Some(StageBase(None)),
            Indexed::Entry(entry) => entry
                .mode
                .starts_with("100")
                .then(|| StageBase(Some(entry.clone()))),
        };
        (original, current, base)
    };
    let in_index = !matches!(indexed, Indexed::Absent);
    let status = match (original.exists(), current.exists()) {
        (false, true) if staged => "added",
        (false, true) if !in_index => "untracked",
        (true, false) => "deleted",
        _ => "modified",
    };
    Ok((
        text_diff(path_to_js(&abs), relative, status, original, current),
        base,
    ))
}

/// The files a commit changed, against its first parent (or nothing).
pub fn commit_files(cwd: &Path, sha: &str) -> Result<Vec<ChangedFile>, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command("git_commit_files", json!({"cwd":cwd,"sha":sha}));
    }
    let root = expand_home(cwd);
    if !git_is_work_tree(&root) {
        return Err("Not a git repository".into());
    }
    let sha = peel_commit(&root, sha)?;
    let mut files: HashMap<String, FileAcc> = HashMap::new();
    let mut statuses: HashMap<String, &'static str> = HashMap::new();
    let tree = |kind: &str| {
        git_run(
            &root,
            &[
                "diff-tree",
                "-z",
                "--no-commit-id",
                "-r",
                "--root",
                "--no-renames",
                kind,
                &sha,
            ],
        )
    };
    if let Some(text) = tree("--numstat") {
        add_numstat_map(&text, &mut files);
    }
    if let Some(names) = tree("--name-status") {
        add_name_status(&names, &mut statuses);
    }
    let mut out = Vec::with_capacity(files.len().max(statuses.len()));
    let mut seen = HashSet::new();
    let file = |relative: String, status: &str, additions, deletions| ChangedFile {
        path: path_to_js(&root.join(&relative)),
        relative,
        status: status.to_string(),
        additions,
        deletions,
        staged: false,
        unstaged: false,
    };
    for (relative, acc) in files {
        seen.insert(relative.clone());
        let status = statuses.get(&relative).copied().unwrap_or("modified");
        out.push(file(relative, status, acc.additions, acc.deletions));
    }
    for (relative, status) in statuses {
        if !seen.contains(&relative) {
            out.push(file(relative, status, 0, 0));
        }
    }
    out.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(out)
}

type ReviewResult = Result<(FileDiff, Option<StageBase>), String>;

/// A small ordered group. Fall back to the single-file reader for unusual
/// path encodings, remote projects or a failed listing, preserving errors.
pub fn review_batch(
    cwd: &Path,
    commit: Option<&str>,
    requests: &[(String, bool)],
) -> Vec<ReviewResult> {
    if requests.is_empty() {
        return Vec::new();
    }
    if !remote_workspace::is_remote(cwd) {
        if let Ok(results) = local_batch(&expand_home(cwd), commit, requests) {
            return results;
        }
    }
    requests
        .iter()
        .map(|(path, staged)| match commit {
            Some(sha) => commit_file_diff(cwd, sha, path).map(|diff| (diff, None)),
            None => file_diff_with_base(cwd, path, *staged),
        })
        .collect()
}

fn local_batch(
    root: &Path,
    commit: Option<&str>,
    requests: &[(String, bool)],
) -> Result<Vec<ReviewResult>, String> {
    let paths: Vec<_> = requests
        .iter()
        .map(|(p, _)| resolve_repo_path(root, p))
        .collect::<Result<_, _>>()?;
    let listing = |args: Vec<&str>| -> Result<HashMap<String, IndexEntry>, String> {
        let mut full: Vec<&str> = args.iter().copied().collect();
        full.extend(paths.iter().map(String::as_str));
        let bytes = git_checked_output(root, &full)?;
        let mut entries = HashMap::new();
        for row in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let (info, path) = std::str::from_utf8(row)
                .map_err(|e| e.to_string())?
                .split_once('\t')
                .ok_or("Invalid object listing")?;
            if !paths.iter().any(|p| p == path) {
                return Err("Ambiguous path".into());
            }
            let parts: Vec<_> = info.split_whitespace().collect();
            let (mode, oid) = match parts.as_slice() {
                [mode, oid, "0"] | [mode, "blob", oid] => (*mode, *oid),
                _ => return Err("Unsupported index entry".into()),
            };
            entries.insert(
                path.to_owned(),
                IndexEntry {
                    mode: mode.into(),
                    oid: oid.into(),
                },
            );
        }
        Ok(entries)
    };
    let tree = |sha: &str| {
        listing(vec![
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            sha,
            "--",
        ])
    };
    let (before, after) = if let Some(sha) = commit {
        let sha = peel_commit(root, sha)?;
        let parent = git_stdout(root, &["rev-parse", "--verify", &format!("{sha}^")]);
        (
            parent.as_deref().map(tree).transpose()?.unwrap_or_default(),
            tree(&sha)?,
        )
    } else {
        let before = if requests.iter().any(|r| r.1) {
            // Only an unborn branch needs a separate HEAD probe.
            match listing(vec!["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--"]) {
                Ok(files) => files,
                Err(_) if !head_exists(root)? => HashMap::new(),
                Err(error) => return Err(error),
            }
        } else {
            HashMap::new()
        };
        (
            before,
            listing(vec![
                "--literal-pathspecs",
                "ls-files",
                "--stage",
                "-z",
                "--",
            ])?,
        )
    };
    let ids: HashSet<_> = before
        .values()
        .chain(after.values())
        .map(|entry| entry.oid.as_str())
        .collect();
    let blobs = batch_blobs(ids, || batch_command(root))?;
    let side = |entry: Option<&IndexEntry>| match entry {
        None => Ok(Side::Absent),
        Some(entry) => blobs
            .get(&entry.oid)
            .map(|bytes| bytes.clone().map_or(Side::TooLarge, Side::Bytes))
            .ok_or_else(|| "Missing Git blob".to_string()),
    };
    Ok(paths
        .into_iter()
        .zip(requests)
        .map(|(path, (_, staged))| {
            let original = side(before.get(&path))?;
            let entry = after.get(&path);
            let current = side(entry)?;
            if commit.is_some() {
                Ok((commit_diff(root, path, original, current), None))
            } else {
                working_diff(
                    root,
                    path,
                    *staged,
                    entry
                        .cloned()
                        .map(Indexed::Entry)
                        .unwrap_or(Indexed::Absent),
                    original,
                    |_| Ok(current),
                )
            }
        })
        .collect())
}

/// The closure selects the working repository or a private checkpoint store.
/// A missing map entry is a read error. None denotes an oversized blob.
pub(crate) fn batch_blobs(
    ids: HashSet<&str>,
    command: impl Fn() -> Command,
) -> Result<HashMap<String, Option<Vec<u8>>>, String> {
    let mut blobs = HashMap::new();
    if !ids.is_empty() {
        let checked = cat_batch(&mut command(), "--batch-check", ids.iter().copied())?;
        let mut small = Vec::new();
        let mut total = 0;
        for line in std::str::from_utf8(&checked)
            .map_err(|e| e.to_string())?
            .lines()
        {
            let mut fields = line.split_whitespace();
            let oid = fields.next().ok_or("Missing object")?;
            if fields.next() != Some("blob") {
                return Err("Not a blob".into());
            }
            let size = fields
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or("Invalid blob size")?;
            if size > MAX_TEXT_FILE_BYTES {
                blobs.insert(oid.to_owned(), None);
            } else {
                total += size;
                if total > MAX_TEXT_FILE_BYTES {
                    return Err("Large group".into());
                }
                small.push(oid);
            }
        }
        if !small.is_empty() {
            let output = cat_batch(&mut command(), "--batch", small.iter().copied())?;
            let mut stream = output.as_slice();
            for oid in small {
                let mut header = String::new();
                stream.read_line(&mut header).map_err(|e| e.to_string())?;
                let mut parts = header.split_whitespace();
                if parts.next() != Some(oid) || parts.next() != Some("blob") {
                    return Err("Unexpected blob".into());
                }
                let len = parts
                    .next()
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|n| *n <= MAX_TEXT_FILE_BYTES as usize && *n < stream.len())
                    .ok_or("Short blob")?;
                blobs.insert(oid.to_owned(), Some(stream[..len].to_vec()));
                stream = &stream[len + 1..];
            }
        }
    }
    Ok(blobs)
}

fn batch_command(root: &Path) -> Command {
    let mut cmd = git_cmd_for_args(&["cat-file"]);
    cmd.arg("-C").arg(root);
    cmd
}

fn cat_batch<'a>(
    command: &mut Command,
    mode: &str,
    ids: impl Iterator<Item = &'a str>,
) -> Result<Vec<u8>, String> {
    let input = ids.map(|oid| format!("{oid}\n")).collect::<String>();
    let output =
        crate::process::git_output(command.args(["cat-file", mode]), Some(input.as_bytes()))?;
    if !output.status.success() {
        return Err(failure_text(&output, "Git batch failed"));
    }
    Ok(output.stdout)
}

/// One file in a commit against its first parent.
pub fn commit_file_diff(cwd: &Path, sha: &str, relative: &str) -> Result<FileDiff, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            "git_commit_file_diff",
            json!({"cwd":cwd,"sha":sha,"relative":relative}),
        );
    }
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    if !git_is_work_tree(&root) {
        return Err("Not a git repository".into());
    }
    let sha = peel_commit(&root, sha)?;
    let parent = git_stdout(&root, &["rev-parse", "--verify", &format!("{sha}^")]);
    let original = match parent {
        Some(parent) => tree_side(&root, &parent, &relative, true)?,
        None => Side::Absent,
    };
    let current = tree_side(&root, &sha, &relative, true)?;
    Ok(commit_diff(&root, relative, original, current))
}

fn commit_diff(root: &Path, relative: String, original: Side, current: Side) -> FileDiff {
    let status = if original.is_empty() && !current.is_empty() {
        "added"
    } else if !original.is_empty() && current.is_empty() {
        "deleted"
    } else {
        "modified"
    };
    text_diff(
        path_to_js(&root.join(&relative)),
        relative,
        status,
        original,
        current,
    )
}

/// Writes `contents` as the file's index entry, keeping its mode: stages a
/// single hunk without touching the working tree. Refuses when the index no
/// longer holds the version the hunk was computed from.
pub fn stage_contents(
    cwd: &Path,
    relative: &str,
    base: &StageBase,
    contents: &[u8],
) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return Err("Remote hunk staging requires an atomic index check".into());
    }
    let expected = &base.0;
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    if contents.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err("File too large".into());
    }
    let hash = hash_object(&root, &relative, contents)?;
    let mode = match expected {
        Some(entry) => entry.mode.clone(),
        None => new_file_mode(&root.join(&relative)),
    };
    // `--cacheinfo` takes a path from the repository's top, not from here.
    let prefix = show_prefix(&root)?;
    let transaction = IndexTransaction::begin(&root)?;
    let unchanged = match (index_entry(&root, &relative)?, expected) {
        (Indexed::Absent, None) => true,
        (Indexed::Entry(now), Some(expected)) => now == *expected,
        _ => false,
    };
    if !unchanged {
        return Err(INDEX_CHANGED.into());
    }
    transaction.set(&root, &mode, &hash, &format!("{prefix}{relative}"))
}

/// Git's own index protocol: whoever creates `index.lock` may replace the
/// index. Holding it makes "compare, then update" one step for every other
/// Git process, which a plain `update-index` after a check would not be.
struct IndexTransaction {
    index: PathBuf,
    lock: PathBuf,
    draft: PathBuf,
}
impl IndexTransaction {
    fn begin(root: &Path) -> Result<Self, String> {
        let output = git_checked_output(root, &["rev-parse", "--git-path", "index"])?;
        let path = String::from_utf8(output).map_err(|_| "Invalid Git index path")?;
        let index = root.join(path.trim_end_matches(['\r', '\n']));
        // Git locks the file a symlinked index points to.
        let index = std::fs::canonicalize(&index).unwrap_or(index);
        let beside = |suffix: &str| {
            let mut name = index.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        let lock = beside(".lock");
        let draft = beside(&format!(".monocode-{}", uuid::Uuid::new_v4()));
        std::fs::File::create_new(&lock).map_err(|error| {
            if error.kind() == ErrorKind::AlreadyExists {
                INDEX_BUSY.to_string()
            } else {
                error.to_string()
            }
        })?;
        // From here on dropping the transaction releases the lock.
        let transaction = Self { index, lock, draft };
        match std::fs::copy(&transaction.index, &transaction.draft) {
            Ok(_) => {}
            // A new repository has no index until something is staged.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        Ok(transaction)
    }

    fn set(self, root: &Path, mode: &str, hash: &str, path: &str) -> Result<(), String> {
        let output = crate::process::git_write_output(
            git_cmd()
                .arg("--no-pager")
                .arg("-C")
                .arg(root)
                .args(["update-index", "--add", "--cacheinfo", mode, hash, path])
                .env("GIT_INDEX_FILE", &self.draft),
            None,
        )
        .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(failure_text(&output, "git update-index failed"));
        }
        std::fs::rename(&self.draft, &self.index).map_err(|e| e.to_string())
    }
}
impl Drop for IndexTransaction {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.draft);
        let _ = std::fs::remove_file(&self.lock);
    }
}

fn failure_text(output: &std::process::Output, fallback: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let message = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|m| !m.is_empty())
        .unwrap_or(fallback)
        .to_string();
    message
}

fn new_file_mode(path: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o100 != 0) {
            return "100755".into();
        }
    }
    let _ = path;
    "100644".into()
}

/// One side of a diff. A failed read is an error, never an absent side: that
/// would show an unreadable file as deleted.
#[derive(Clone)]
enum Side {
    Absent,
    Bytes(Vec<u8>),
    TooLarge,
}
impl Side {
    fn exists(&self) -> bool {
        !matches!(self, Self::Absent)
    }
    fn is_empty(&self) -> bool {
        match self {
            Self::Absent => true,
            Self::Bytes(bytes) => bytes.is_empty(),
            Self::TooLarge => false,
        }
    }
    /// Whether decoding for display keeps every byte.
    fn is_text(&self) -> bool {
        match self {
            Self::Absent => true,
            Self::Bytes(bytes) => !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok(),
            Self::TooLarge => false,
        }
    }
    fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Absent | Self::TooLarge => Vec::new(),
        }
    }
}

fn text_diff(
    path: String,
    relative: String,
    status: &str,
    original: Side,
    current: Side,
) -> FileDiff {
    let too_large = matches!(original, Side::TooLarge) || matches!(current, Side::TooLarge);
    let (original, current) = (original.into_bytes(), current.into_bytes());
    let binary = original.contains(&0) || current.contains(&0);
    let (original, current) = if binary || too_large {
        (String::new(), String::new())
    } else {
        (
            String::from_utf8_lossy(&original).into_owned(),
            String::from_utf8_lossy(&current).into_owned(),
        )
    };
    FileDiff {
        path,
        relative,
        status: status.into(),
        original,
        current,
        binary,
        too_large,
    }
}

/// The working-tree side, and whether it is a regular file. Sizes are checked
/// before reading, and the read itself is bounded in case the file grows.
fn disk_side(path: &Path) -> Result<(Side, bool), String> {
    let failed = |error: std::io::Error| format!("{}: {error}", path.display());
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok((Side::Absent, true));
        }
        Err(error) => return Err(failed(error)),
    };
    if meta.file_type().is_symlink() {
        // Git records where a link points, not what is there.
        let target = std::fs::read_link(path).map_err(failed)?;
        let bytes = target.to_string_lossy().into_owned().into_bytes();
        return Ok((Side::Bytes(bytes), false));
    }
    if !meta.is_file() {
        return Ok((Side::Absent, false));
    }
    if meta.len() > MAX_TEXT_FILE_BYTES {
        return Ok((Side::TooLarge, true));
    }
    let file = std::fs::File::open(path).map_err(failed)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_TEXT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    Ok((
        if bytes.len() as u64 > MAX_TEXT_FILE_BYTES {
            Side::TooLarge
        } else {
            Side::Bytes(bytes)
        },
        true,
    ))
}

enum Indexed {
    Absent,
    Entry(IndexEntry),
    /// Unmerged: there is no single staged version.
    Conflict,
}
impl Indexed {
    fn side(&self, root: &Path) -> Result<Side, String> {
        match self {
            Self::Entry(entry) => object_side(root, &entry.mode, &entry.oid),
            Self::Absent | Self::Conflict => Ok(Side::Absent),
        }
    }
}

fn index_entry(root: &Path, relative: &str) -> Result<Indexed, String> {
    let listing = git_checked_output(
        root,
        &[
            "--literal-pathspecs",
            "ls-files",
            "--stage",
            "-z",
            "--",
            relative,
        ],
    )?;
    let mut found = Indexed::Absent;
    for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let record = String::from_utf8_lossy(record);
        let (meta, path) = record
            .split_once('\t')
            .ok_or("Could not read the Git index")?;
        // A path that is a folder in the index lists that folder's files.
        // Names are not compared: Git may print another Unicode form.
        if depth(path) != depth(relative) {
            continue;
        }
        let mut fields = meta.split(' ');
        let (Some(mode), Some(oid), Some(stage)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err("Could not read the Git index".into());
        };
        if stage != "0" {
            return Ok(Indexed::Conflict);
        }
        found = Indexed::Entry(IndexEntry {
            mode: mode.into(),
            oid: oid.into(),
        });
    }
    Ok(found)
}

fn depth(path: &str) -> usize {
    Path::new(path)
        .components()
        .filter(|part| matches!(part, std::path::Component::Normal(_)))
        .count()
}

/// Whether HEAD names a commit; a repository without commits has none.
fn head_exists(root: &Path) -> Result<bool, String> {
    let output = crate::process::git_output(
        git_cmd()
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"]),
        None,
    )
    .map_err(|e| e.to_string())?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failure_text(&output, "Could not read HEAD")),
    }
}

fn show_prefix(root: &Path) -> Result<String, String> {
    let output = git_checked_output(root, &["rev-parse", "--show-prefix"])?;
    Ok(String::from_utf8(output)
        .map_err(|_| "Invalid Git prefix")?
        .trim_end_matches(['\r', '\n'])
        .to_string())
}

/// A file in a commit. `full_tree` resolves `relative` from the repository's
/// top rather than from `root`.
fn tree_side(root: &Path, tree: &str, relative: &str, full_tree: bool) -> Result<Side, String> {
    let mut args = vec!["--literal-pathspecs", "ls-tree", "-z"];
    if full_tree {
        args.push("--full-tree");
    }
    args.extend([tree, "--", relative]);
    let listing = git_checked_output(root, &args)?;
    let listing = String::from_utf8_lossy(&listing);
    let Some((meta, _)) = listing.split_once('\t') else {
        return Ok(Side::Absent);
    };
    let mut fields = meta.split_whitespace();
    let (Some(mode), Some(_), Some(oid)) = (fields.next(), fields.next(), fields.next()) else {
        return Err("Could not read the Git tree".into());
    };
    object_side(root, mode, oid)
}

/// Read a blob, learning its size from the batch header before taking any of
/// its contents.
fn object_side(root: &Path, mode: &str, oid: &str) -> Result<Side, String> {
    // Submodules and folders have no text of their own.
    if !(mode.starts_with("100") || mode.starts_with("120")) {
        return Ok(Side::Absent);
    }
    // Do not even ask Git to inflate a large blob. Keep the batch bound
    // below as well, in case a replacement ref changes between commands.
    let size = git_checked_output(root, &["cat-file", "-s", oid])?;
    let size = String::from_utf8_lossy(&size)
        .trim()
        .parse::<u64>()
        .map_err(|_| "Invalid Git object size")?;
    if size > MAX_TEXT_FILE_BYTES {
        return Ok(Side::TooLarge);
    }
    let output = cat_batch(&mut batch_command(root), "--batch", std::iter::once(oid))?;
    let unreadable = || format!("Could not read Git object {oid}");
    let mut stdout = output.as_slice();
    let mut header = String::new();
    stdout
        .by_ref()
        .take(256)
        .read_line(&mut header)
        .map_err(|e| e.to_string())?;
    // `<oid> blob <size>`, or `<oid> missing`.
    let mut fields = header.split_whitespace();
    let size = match (fields.next(), fields.next(), fields.next()) {
        (Some(_), Some("blob"), Some(size)) => size.parse::<u64>().map_err(|_| unreadable())?,
        _ => return Err(unreadable()),
    };
    if size > MAX_TEXT_FILE_BYTES {
        return Ok(Side::TooLarge);
    }
    let mut bytes = vec![0; size as usize];
    stdout.read_exact(&mut bytes).map_err(|_| unreadable())?;
    Ok(Side::Bytes(bytes))
}

fn peel_commit(root: &Path, spec: &str) -> Result<String, String> {
    let spec = spec.trim();
    if spec.len() < 4 || spec.len() > 40 || !spec.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid commit".into());
    }
    git_stdout(
        root,
        &["rev-parse", "--verify", &format!("{spec}^{{commit}}")],
    )
    .ok_or_else(|| "Unknown commit".into())
}
fn hash_object(root: &Path, relative: &str, contents: &[u8]) -> Result<String, String> {
    let mut command = git_cmd();
    command
        .arg("--no-pager")
        .arg("-C")
        .arg(root)
        .args(["hash-object", "-w", "--path", relative, "--stdin"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    let output = crate::process::git_write_output(&mut command, Some(contents))?;
    if !output.status.success() {
        return Err(failure_text(&output, "git hash-object failed"));
    }
    let hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if hash.len() != 40 && hash.len() != 64 {
        return Err("git hash-object returned an invalid hash".into());
    }
    Ok(hash)
}
