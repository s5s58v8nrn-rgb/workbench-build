//! Bounded file reads and atomic editor saves, extracted from Tauri's fs service.
use super::*;
use std::io::{Read, Write};

pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct TextDocument {
    pub text: String,
    pub crlf: bool,
    pub cr: bool,
    pub bom: bool,
    /// Original bytes are retained to detect an external edit before saving.
    pub disk: Vec<u8>,
}
#[derive(Debug)]
pub enum Document {
    Text(TextDocument),
    Docx(super::docx::DocxDocument),
    Image {
        bytes: Vec<u8>,
        format: &'static str,
        width: u32,
        height: u32,
        original_size: usize,
    },
    Video {
        size: u64,
        modified: Option<std::time::SystemTime>,
        /// Remote videos are downloaded within the host preview limit and
        /// kept alive only while the native player needs their local bytes.
        source: Option<std::sync::Arc<TemporaryMedia>>,
    },
    Unsupported(String),
}

#[derive(Debug)]
pub struct TemporaryMedia {
    path: PathBuf,
}
impl TemporaryMedia {
    pub fn path(&self) -> &Path {
        &self.path
    }
}
impl Drop for TemporaryMedia {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Resolve an editor link against its workspace without touching disk.
pub fn resolve_path(path: &Path, cwd: &Path) -> PathBuf {
    if super::remote::is_remote(path) {
        return path.to_path_buf();
    }
    if super::remote::is_remote(cwd) {
        if let Some(remote) = crate::remote::parse_remote_path(&cwd.to_string_lossy()) {
            let path = path.to_string_lossy();
            let host = if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
                path.into_owned()
            } else {
                super::join_path(&remote.host_path, &path)
            };
            return PathBuf::from(crate::remote::remote_path(&remote.environment_id, &host));
        }
    }
    let path = expand_home(path);
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    let mut clean = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            clean.pop();
        } else if component != std::path::Component::CurDir {
            clean.push(component);
        }
    }
    clean
}

pub fn read_document(path: &Path) -> Result<Document, String> {
    if super::remote::is_remote(path) {
        let bytes = read_remote_bytes(path)?;
        if is_video_path(path) {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Modified {
                mtime_ms: Option<u64>,
            }
            let stats: Vec<Modified> =
                super::remote::command("stat_files", serde_json::json!({"paths":[path]}))?;
            let modified = stats
                .first()
                .and_then(|info| info.mtime_ms)
                .and_then(|millis| {
                    UNIX_EPOCH.checked_add(std::time::Duration::from_millis(millis))
                });
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("video");
            let temporary = std::env::temp_dir().join(format!(
                "monocode-video-{}-{stamp}.{extension}",
                std::process::id()
            ));
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&temporary)
                .map_err(|error| error.to_string())?;
            let source = std::sync::Arc::new(TemporaryMedia { path: temporary });
            file.write_all(&bytes).map_err(|error| error.to_string())?;
            return Ok(Document::Video {
                size: bytes.len() as u64,
                modified,
                source: Some(source),
            });
        }
        return document_from_bytes(path, bytes, 1024 * 1024);
    }
    let path = expand_home(path);
    let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("Not a regular file".into());
    }
    if is_video_path(&path) {
        return Ok(Document::Video {
            size: meta.len(),
            modified: meta.modified().ok(),
            source: None,
        });
    }
    if meta.len() > MAX_PREVIEW_BYTES {
        return Ok(Document::Unsupported(
            "File is too large to preview (maximum 32 MB).".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PREVIEW_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_PREVIEW_BYTES {
        return Ok(Document::Unsupported(
            "File is too large to preview (maximum 32 MB).".into(),
        ));
    }
    document_from_bytes(&path, bytes, MAX_TEXT_BYTES)
}

/// A changed inode/mtime is only a hint. Skip ZIP inflation and layout work
/// entirely for our own writes and cloud re-deliveries of the same package.
pub fn read_docx_revision(
    path: &Path,
    known: Option<&[u8]>,
) -> Result<Option<super::docx::DocxDocument>, String> {
    let bytes = if super::remote::is_remote(path) {
        read_remote_bytes(path)?
    } else {
        let file = std::fs::File::open(expand_home(path)).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() > MAX_PREVIEW_BYTES {
            return Err("Not a regular DOCX file within the preview limit".into());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_PREVIEW_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        bytes
    };
    if known == Some(bytes.as_slice()) {
        return Ok(None);
    }
    super::docx::parse_docx(bytes).map(Some)
}

fn read_remote_bytes(path: &Path) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let encoded: String =
        super::remote::command("read_binary_file", serde_json::json!({"path":path}))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| format!("Invalid remote file content: {error}"))?;
    if bytes.len() > 10 * 1024 * 1024 {
        return Err("File is too large to preview (maximum 10 MB).".into());
    }
    Ok(bytes)
}

fn document_from_bytes(
    path: &Path,
    bytes: Vec<u8>,
    max_text_bytes: usize,
) -> Result<Document, String> {
    if super::docx::is_docx_path(path) {
        return match super::docx::parse_docx(bytes) {
            Ok(doc) => Ok(Document::Docx(doc)),
            Err(reason) => Ok(Document::Unsupported(reason)),
        };
    }
    let format = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("webp")
    } else if bytes.starts_with(b"\x00\x00\x01\x00") {
        Some("ico")
    } else if bytes.get(4..8) == Some(b"ftyp")
        && matches!(bytes.get(8..12), Some(b"avif" | b"avis"))
    {
        Some("avif")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else {
        None
    };
    if let Some(format) = format {
        let (width, height) = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()
            .and_then(|r| r.into_dimensions().ok())
            .unwrap_or((0, 0));
        if (width == 0 || height == 0) && format != "avif" {
            return Ok(Document::Unsupported("Not a readable image.".into()));
        }
        return Ok(Document::Image {
            original_size: bytes.len(),
            bytes,
            format,
            width,
            height,
        });
    }
    if path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "ico"
            )
        })
    {
        return Ok(Document::Unsupported("Not a readable image.".into()));
    }
    if bytes.len() > max_text_bytes {
        return Ok(Document::Unsupported(format!(
            "File is too large to edit (maximum {} MB).",
            max_text_bytes / 1024 / 1024
        )));
    }
    if bytes.contains(&0) {
        return Ok(Document::Unsupported(
            "Binary files cannot be edited.".into(),
        ));
    }
    let bom = bytes.starts_with(b"\xef\xbb\xbf");
    let Ok(raw) = std::str::from_utf8(if bom { &bytes[3..] } else { &bytes }) else {
        return Ok(Document::Unsupported("This file is not UTF-8 text.".into()));
    };
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    if text.lines().any(|line| line.len() > MAX_LINE_BYTES) {
        return Ok(Document::Unsupported(
            "This file contains lines too long to edit (maximum 16 KB per line).".into(),
        ));
    }
    let crlf = raw.contains("\r\n");
    Ok(Document::Text(TextDocument {
        text,
        crlf,
        cr: !crlf && raw.contains('\r'),
        bom,
        disk: bytes,
    }))
}

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4"
                    | "m4v"
                    | "mov"
                    | "webm"
                    | "ogv"
                    | "avi"
                    | "mkv"
                    | "mpg"
                    | "mpeg"
                    | "3gp"
                    | "3g2"
            )
        })
}

impl TextDocument {
    pub fn encode(&self, text: &str) -> Vec<u8> {
        let mut out = if self.bom {
            vec![0xef, 0xbb, 0xbf]
        } else {
            Vec::new()
        };
        if !self.crlf && !self.cr {
            out.extend_from_slice(text.as_bytes());
            return out;
        }

        // The last successful save replaces disk. Rebuild from it so repeated
        // edits, including inserts above unchanged lines, keep their separators.
        let mut endings = Vec::new();
        let mut bytes = self.disk.iter().copied().peekable();
        while let Some(byte) = bytes.next() {
            match byte {
                b'\r' if bytes.next_if_eq(&b'\n').is_some() => endings.push("\r\n"),
                b'\r' => endings.push("\r"),
                b'\n' => endings.push("\n"),
                _ => {}
            }
        }
        let default = endings
            .first()
            .copied()
            .unwrap_or(if self.crlf { "\r\n" } else { "\r" });
        if endings.iter().all(|&ending| ending == default) {
            out.extend_from_slice(text.replace('\n', default).as_bytes());
            return out;
        }
        let diff = similar::TextDiff::configure()
            .timeout(std::time::Duration::from_millis(100))
            .diff_lines(self.text.as_str(), text);
        let mut lines = text.split_inclusive('\n');
        for op in diff.ops() {
            let old = op.old_range();
            for offset in 0..op.new_range().len() {
                let Some(line) = lines.next() else { break };
                if let Some(body) = line.strip_suffix('\n') {
                    // Pair replacements in order. New lines follow their neighbour.
                    let index = old.start + offset.min(old.len().saturating_sub(1));
                    let ending = endings.get(index).or_else(|| endings.last());
                    out.extend_from_slice(body.as_bytes());
                    out.extend_from_slice(ending.copied().unwrap_or(default).as_bytes());
                } else {
                    out.extend_from_slice(line.as_bytes());
                }
            }
        }
        out
    }
}

/// Preserve permissions and symlinks, and refuse to overwrite a changed file.
pub fn save_document(path: &Path, document: &TextDocument, text: &str) -> Result<Vec<u8>, String> {
    if text.len() > MAX_TEXT_BYTES || text.split('\n').any(|line| line.len() > MAX_LINE_BYTES) {
        return Err("Text exceeds the editor size limit.".into());
    }
    if super::remote::is_remote(path) {
        if read_remote_bytes(path)? != document.disk {
            return Err(CHANGED.into());
        }
        let bytes = document.encode(text);
        let content = std::str::from_utf8(&bytes).map_err(|_| "File is not valid UTF-8.")?;
        super::remote::command::<()>(
            "write_text_file",
            serde_json::json!({"path":path,"content":content}),
        )?;
        return Ok(bytes);
    }
    let destination = std::fs::canonicalize(expand_home(path)).map_err(|e| e.to_string())?;
    if !matches_disk(&destination, &document.disk)? {
        return Err(CHANGED.into());
    }
    let bytes = document.encode(text);
    atomic_save_bytes(&destination, &document.disk, bytes)
}

/// Atomically save surgical `.docx` edits while preserving permissions, symlinks,
/// and all untouched OOXML parts, refusing to overwrite external disk changes.
pub fn save_docx_document(
    path: &Path,
    document: &super::docx::DocxDocument,
    slot_texts: &[String],
) -> Result<super::docx::DocxDocument, String> {
    if super::remote::is_remote(path) {
        return Err("Word documents can only be edited locally.".into());
    }
    let destination = std::fs::canonicalize(expand_home(path)).map_err(|e| {
        // A sync client replacing the file leaves no name for a moment.
        if e.kind() == std::io::ErrorKind::NotFound {
            CHANGED.into()
        } else {
            e.to_string()
        }
    })?;
    if !matches_disk(&destination, &document.disk)? {
        return Err(CHANGED.into());
    }
    // Reopen the new package before it replaces the file, never after.
    let saved = super::docx::parse_docx(document.encode_with_edits(slot_texts)?)?;
    atomic_save_bytes(&destination, &document.disk, saved.disk.clone())?;
    Ok(saved)
}

/// Resolve a conflict without ever writing to the contested path. Validate
/// the complete package before creating an exclusive, private sibling.
pub fn save_docx_draft_copy(
    path: &Path,
    document: &super::docx::DocxDocument,
    texts: &[String],
) -> Result<std::path::PathBuf, String> {
    if super::remote::is_remote(path) {
        return Err("Word documents can only be edited locally.".into());
    }
    let path = expand_home(path);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let copy = path.with_file_name(format!("Monocode-draft-{stamp}.docx"));
    let saved = super::docx::parse_docx(document.encode_with_edits(texts)?)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&copy).map_err(|e| e.to_string())?;
    if let Err(error) = file.write_all(&saved.disk).and_then(|_| file.sync_all()) {
        // Half a copy is no copy, and would look like one.
        if same_file(&file, &copy) {
            let _ = std::fs::remove_file(&copy);
        }
        return Err(error.to_string());
    }
    drop(file);
    // The caller may now discard the live draft. Check the *named* copy,
    // not just the file descriptor, in case a sync client replaced it.
    if !matches_disk(&copy, &saved.disk)? {
        return Err("草稿副本校验失败，原稿已保留。".into());
    }
    Ok(copy)
}

/// Whether `path` still names the open `file`.
#[cfg(unix)]
pub(super) fn same_file(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

#[cfg(not(unix))]
pub(super) fn same_file(_: &std::fs::File, _: &Path) -> bool {
    false
}

/// Exchange both text and Word documents to check the displaced version.
fn atomic_save_bytes(
    destination: &Path,
    expected_disk: &[u8],
    bytes: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let parent = destination.parent().ok_or("File has no parent directory")?;
    let name = destination
        .file_name()
        .ok_or("Invalid file name")?
        .to_string_lossy();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = parent.join(format!(
        ".{name}.monocode-{}-{stamp}.tmp",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|e| e.to_string())?;
    let mut handed_over = false;
    let result = (|| {
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            let original = open_save_file(destination).map_err(|e| e.to_string())?;
            // Preserve Finder tags and ACLs without copying the old file data.
            // SAFETY: the two descriptors remain open for the entire call.
            let result = unsafe {
                libc::fcopyfile(
                    original.as_raw_fd(),
                    file.as_raw_fd(),
                    std::ptr::null_mut(),
                    libc::COPYFILE_XATTR | libc::COPYFILE_ACL,
                )
            };
            if result != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
        let permissions = std::fs::metadata(destination)
            .map_err(|e| e.to_string())?
            .permissions();
        file.set_permissions(permissions)
            .map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        // Check again after writing, so an edit during the save is also caught.
        if !matches_disk(destination, expected_disk)? {
            return Err(CHANGED.into());
        }
        #[cfg(unix)]
        if !same_file(&file, &temporary) {
            return Err(CHANGED.into());
        }
        #[cfg(not(unix))]
        drop(file);
        handed_over = true;
        replace_if_unchanged(&temporary, destination, expected_disk, &bytes)?;
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(bytes)
    })();
    if result.is_err() && !handed_over {
        #[cfg(unix)]
        if !same_file(&file, &temporary) {
            return result;
        }
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

const CHANGED: &str = "The file changed on disk. Reload it before saving your edits.";

/// Put the finished `temporary` (the bytes `ours`) in place of `destination`,
/// which was `expected` a moment ago. A comparison and a rename are two steps,
/// so a program writing between them would lose its version. An exchange keeps
/// whatever was replaced: if that is not `expected`, it gets its name back.
///
/// After the exchange `temporary` can hold another program's only copy. It is
/// removed only while its bytes are known to be ours or already replaced by
/// their own writer, and it never lands on a version that was not looked at.
fn replace_if_unchanged(
    temporary: &Path,
    destination: &Path,
    expected: &[u8],
    ours: &[u8],
) -> Result<(), String> {
    replace_with(&swap_files, temporary, destination, expected, ours)
}

fn replace_with(
    swap: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
    temporary: &Path,
    destination: &Path,
    expected: &[u8],
    ours: &[u8],
) -> Result<(), String> {
    let kept = |reason: String| {
        format!(
            "Another program's version was kept as {}: {reason}",
            temporary.display()
        )
    };
    if let Err(error) = swap(temporary, destination) {
        // A failed macOS exchange must not silently fall back to an
        // overwriting rename. Other platforms have no swap implementation.
        let unchanged = error.kind() != std::io::ErrorKind::NotFound
            && matches_disk(destination, expected).unwrap_or(false);
        let result = if !unchanged {
            Err(CHANGED.into())
        } else if cfg!(target_os = "macos") {
            Err(error.to_string())
        } else {
            std::fs::rename(temporary, destination).map_err(|e| e.to_string())
        };
        if result.is_err() && matches_disk(temporary, ours).unwrap_or(false) {
            let _ = std::fs::remove_file(temporary);
        }
        return result;
    }
    if matches_disk(temporary, expected).unwrap_or(false) {
        let _ = std::fs::remove_file(temporary);
        return Ok(());
    }
    // The displaced entry is controlled by another writer. Never follow a
    // replacement link or read an arbitrarily large file during rollback.
    let between = read_save_version(temporary, MAX_PREVIEW_BYTES)
        .ok()
        .flatten();
    if let Err(error) = swap(temporary, destination) {
        // The name is gone as well. Give it back, unless somebody took it.
        return Err(match rename_if_free(temporary, destination) {
            Ok(()) => CHANGED.into(),
            Err(_) => kept(error.to_string()),
        });
    }
    match matches_disk(temporary, ours) {
        Ok(true) => {
            let _ = std::fs::remove_file(temporary);
        }
        Ok(false) if !temporary.exists() => {}
        Ok(false) => {
            // Someone also wrote over our short-lived version: theirs is the
            // newest and gets the name, in place of the one it came after.
            swap(temporary, destination).map_err(|e| kept(e.to_string()))?;
            let superseded =
                between.is_some_and(|bytes| matches_disk(temporary, &bytes).unwrap_or(false));
            if !superseded {
                return Err(kept("the file changed again".into()));
            }
            let _ = std::fs::remove_file(temporary);
        }
        Err(error) => return Err(kept(error)),
    }
    Err(CHANGED.into())
}

/// `renamex_np`, which can exchange two files or refuse to replace one.
#[cfg(target_os = "macos")]
fn rename_with_flags(from: &Path, to: &Path, flags: libc::c_uint) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are valid NUL-terminated paths that outlive the call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn swap_files(a: &Path, b: &Path) -> std::io::Result<()> {
    rename_with_flags(a, b, libc::RENAME_SWAP)
}

#[cfg(target_os = "macos")]
pub(super) fn rename_if_free(from: &Path, to: &Path) -> std::io::Result<()> {
    rename_with_flags(from, to, libc::RENAME_EXCL)
}

#[cfg(not(target_os = "macos"))]
fn swap_files(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
pub(super) fn rename_if_free(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: the two C strings outlive the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub(super) fn rename_if_free(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let wide = |path: &Path| {
        let mut path: Vec<_> = path.as_os_str().encode_wide().collect();
        if path.contains(&0) {
            return Err(std::io::Error::from(ErrorKind::InvalidInput));
        }
        path.push(0);
        Ok(path)
    };
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: terminated UTF-16. Neither replace nor copy is requested.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) fn rename_if_free(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

// Save destinations have already been canonicalized. A new symlink here
// is an external replacement, even if it points to the exact same bytes.
fn open_save_file(path: &Path) -> std::io::Result<std::fs::File> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(std::io::Error::other(CHANGED));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(CHANGED));
    }
    Ok(file)
}

fn read_save_version(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    let file = match open_save_file(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if size > limit {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    (&file)
        .take(size + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 != size || (cfg!(unix) && !same_file(&file, path)) {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn matches_disk(path: &Path, expected: &[u8]) -> Result<bool, String> {
    Ok(read_save_version(path, expected.len() as u64)?.as_deref() == Some(expected))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_links_resolve_inside_the_host_and_text_keeps_host_limits() {
        let cwd = Path::new("remote://linux/home/code");
        assert_eq!(
            resolve_path(Path::new("../file.rs"), cwd),
            Path::new("remote://linux/home/file.rs")
        );
        assert_eq!(
            resolve_path(Path::new("/etc/file.rs"), cwd),
            Path::new("remote://linux/etc/file.rs")
        );
        assert_eq!(
            resolve_path(Path::new("remote://other/code/file.rs"), cwd),
            Path::new("remote://other/code/file.rs")
        );
        assert!(matches!(
            document_from_bytes(cwd, vec![b'a'; 1024 * 1024 + 1], 1024 * 1024).unwrap(),
            Document::Unsupported(_)
        ));
        let Document::Text(document) = document_from_bytes(
            Path::new("remote://linux/home/code/a.txt"),
            b"\xef\xbb\xbfa\r\n".to_vec(),
            1024 * 1024,
        )
        .unwrap() else {
            panic!("expected text")
        };
        assert_eq!(document.encode("changed\n"), b"\xef\xbb\xbfchanged\r\n");
    }
    #[test]
    fn atomic_saves_preserve_crlf_bom_permissions_and_reject_external_changes() {
        let root = std::env::temp_dir().join(format!("monocode-document-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("source.rs");
        std::fs::write(&path, b"\xef\xbb\xbffn main() {}\r\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let Document::Text(mut doc) = read_document(&path).unwrap() else {
            panic!()
        };
        assert_eq!(doc.text, "fn main() {}\n");
        doc.disk = save_document(&path, &doc, "// 🙂\n").unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "\u{feff}// 🙂\r\n".as_bytes()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        std::fs::write(&path, "external").unwrap();
        assert!(save_document(&path, &doc, "draft")
            .unwrap_err()
            .contains("changed on disk"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn text_exchange_keeps_attributes_and_refuses_an_unsafe_fallback() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("note.txt");
        std::fs::write(&path, "before").unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let attr = c"dev.monocode.test";
        // SAFETY: paths are terminated and the buffer lengths match.
        let set =
            unsafe { libc::setxattr(name.as_ptr(), attr.as_ptr(), b"x".as_ptr().cast(), 1, 0, 0) };
        assert_eq!(set, 0);
        let Document::Text(doc) = read_document(&path).unwrap() else {
            panic!("expected text");
        };
        save_document(&path, &doc, "after").unwrap();
        let mut value = [0u8; 1];
        let got = unsafe {
            libc::getxattr(
                name.as_ptr(),
                attr.as_ptr(),
                value.as_mut_ptr().cast(),
                1,
                0,
                0,
            )
        };
        assert_eq!((got, value), (1, [b'x']));
        let temp = root.path().join("draft");
        std::fs::write(&temp, "next").unwrap();
        let failed = |_: &Path, _: &Path| Err(std::io::ErrorKind::Unsupported.into());
        assert!(replace_with(&failed, &temp, &path, b"after", b"next").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"after");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rollback_preserves_a_replacement_link_and_bounds_external_versions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("note");
        let target = root.path().join("target");
        let temp = root.path().join("draft");
        std::fs::write(&target, b"base").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        std::fs::write(&temp, b"ours").unwrap();
        assert!(replace_if_unchanged(&temp, &path, b"base", b"ours").is_err());
        assert_eq!(std::fs::read_link(&path).unwrap(), target);
        assert_eq!(std::fs::read(&target).unwrap(), b"base");
        assert!(!temp.exists());

        // Normal editing through a pre-existing link still saves its target.
        let Document::Text(doc) = read_document(&path).unwrap() else {
            panic!("expected text");
        };
        save_document(&path, &doc, "edited").unwrap();
        assert_eq!(std::fs::read_link(&path).unwrap(), target);
        assert_eq!(std::fs::read(&target).unwrap(), b"edited");
        std::fs::File::create(&temp)
            .unwrap()
            .set_len(MAX_PREVIEW_BYTES + 1)
            .unwrap();
        assert!(read_save_version(&temp, MAX_PREVIEW_BYTES)
            .unwrap()
            .is_none());
    }

    /// The write arrives after the last comparison, in the gap no comparison
    /// before a rename can close.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_write_between_the_last_check_and_the_replacement_survives() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("合成.docx");
        let temporary = root.path().join("ours.tmp");
        std::fs::write(&path, "external").unwrap();
        std::fs::write(&temporary, "ours").unwrap();
        assert!(replace_if_unchanged(&temporary, &path, b"base", b"ours")
            .unwrap_err()
            .contains("changed on disk"));
        assert_eq!(std::fs::read(&path).unwrap(), b"external");
        assert!(!temporary.exists());
        std::fs::write(&temporary, "ours").unwrap();
        replace_if_unchanged(&temporary, &path, b"external", b"ours").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"ours");
        assert!(!temporary.exists());
    }
    /// Other programs may write at every step of a replacement that is taken
    /// back. No version of theirs may be deleted or replaced unseen.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_replacement_taken_back_never_loses_another_programs_version() {
        use std::cell::Cell;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("合成.docx");
        let temporary = root.path().join("ours.tmp");
        let write = |path: &Path, text: &str| std::fs::write(path, text).unwrap();
        // Runs `interfere` before exchange number `n`, which can also fail.
        let run = |interfere: &dyn Fn(usize) -> std::io::Result<()>| {
            write(&temporary, "ours");
            let count = Cell::new(0);
            let swap = |a: &Path, b: &Path| {
                count.set(count.get() + 1);
                interfere(count.get())?;
                swap_files(a, b)
            };
            replace_with(&swap, &temporary, &path, b"base", b"ours").unwrap_err()
        };
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);

        // Written over ours as well: the newest version has the name.
        write(&path, "first");
        let error = run(&|n| {
            if n == 2 {
                write(&path, "second");
            }
            Ok(())
        });
        assert!(error.contains("changed on disk"));
        assert_eq!(read(&path), "second");
        assert!(!temporary.exists());

        // And written once more: both versions still exist.
        write(&path, "first");
        let error = run(&|n| {
            match n {
                2 => write(&path, "second"),
                3 => write(&path, "third"),
                _ => {}
            }
            Ok(())
        });
        assert!(error.contains("ours.tmp"));
        assert_eq!(
            (read(&path), read(&temporary)),
            ("second".into(), "third".into())
        );

        // The exchange back fails while somebody else has the name.
        write(&path, "first");
        let error = run(&|n| {
            if n == 2 {
                write(&path, "second");
                return Err(missing());
            }
            Ok(())
        });
        assert!(error.contains("ours.tmp"));
        assert_eq!(
            (read(&path), read(&temporary)),
            ("second".into(), "first".into())
        );

        // It fails because the name is free: the version gets it back.
        write(&path, "first");
        let error = run(&|n| {
            if n == 2 {
                std::fs::remove_file(&path).unwrap();
                return Err(missing());
            }
            Ok(())
        });
        assert!(error.contains("changed on disk"));
        assert_eq!(read(&path), "first");
        assert!(!temporary.exists());

        // No exchange on this volume, and a version nobody compared yet.
        write(&path, "first");
        let error = run(&|_| Err(std::io::ErrorKind::Unsupported.into()));
        assert!(error.contains("changed on disk"));
        assert_eq!(read(&path), "first");
        assert!(!temporary.exists());
    }
    #[test]
    fn mixed_endings_survive_edits_insertions_and_a_second_save() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mixed.txt");
        std::fs::write(&path, b"\xef\xbb\xbfa\r\nb\nc\rd").unwrap();
        let Document::Text(mut doc) = read_document(&path).unwrap() else {
            panic!("expected text");
        };
        let edited = "a\nB\nc\nd";
        doc.disk = save_document(&path, &doc, edited).unwrap();
        doc.text = edited.into();
        assert_eq!(doc.disk, b"\xef\xbb\xbfa\r\nB\nc\rd");
        save_document(&path, &doc, "a\nnew\nB\nc\nd").unwrap();
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"\xef\xbb\xbfa\r\nnew\nB\nc\rd"
        );
    }

    #[test]
    fn editor_saves_keep_each_line_ending_convention() {
        let path =
            std::env::temp_dir().join(format!("monocode-line-endings-{}.txt", std::process::id()));
        for eol in ["\n", "\r\n", "\r"] {
            std::fs::write(&path, format!("first{eol}second{eol}")).unwrap();
            let Document::Text(doc) = read_document(&path).unwrap() else {
                panic!("text document")
            };
            assert_eq!(doc.text, "first\nsecond\n");
            save_document(&path, &doc, "🙂\nchanged\n").unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("🙂{eol}changed{eol}")
            );
        }
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn binary_invalid_utf8_and_long_lines_are_explicit() {
        let path =
            std::env::temp_dir().join(format!("monocode-document-types-{}", std::process::id()));
        for bytes in [
            vec![0],
            vec![0xff],
            vec![b'x'; MAX_LINE_BYTES + 1],
            vec![b'x'; MAX_TEXT_BYTES + 1],
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(matches!(
                read_document(&path).unwrap(),
                Document::Unsupported(_)
            ));
        }
        std::fs::write(&path, b"").unwrap();
        assert!(matches!(read_document(&path).unwrap(), Document::Text(_)));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn docx_atomic_save_supports_repeated_edits_and_rejects_external_changes_or_plain_text() {
        let root = std::env::temp_dir().join(format!("monocode-docx-doc-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("sample-document.docx");
        let raw = super::super::docx::tests::synthetic_japanese_sop_docx();
        std::fs::write(&path, &raw).unwrap();

        let Document::Docx(doc) = read_document(&path).unwrap() else {
            panic!("expected Document::Docx");
        };
        let mut texts = doc.original_slot_texts();
        texts[3] = "高橋 蓮".into();
        let doc = save_docx_document(&path, &doc, &texts).unwrap();

        // A second consecutive edit/save succeeds cleanly using refreshed ranges.
        let mut texts2 = doc.original_slot_texts();
        assert_eq!(texts2[3], "高橋 蓮");
        texts2[3] = "高橋 蓮（留学生）".into();
        let doc = save_docx_document(&path, &doc, &texts2).unwrap();

        let Document::Docx(reopened) = read_document(&path).unwrap() else {
            panic!("expected Document::Docx on reopen");
        };
        assert_eq!(reopened.original_slot_texts()[3], "高橋 蓮（留学生）");

        // External disk edit is detected and original external content is protected.
        let mut external_texts = reopened.original_slot_texts();
        external_texts[0] = "外部編集版".into();
        let external_bytes = reopened.encode_with_edits(&external_texts).unwrap();
        std::fs::write(&path, &external_bytes).unwrap();

        let mut stale_texts = doc.original_slot_texts();
        stale_texts[0] = "ローカル未保存版".into();
        assert!(save_docx_document(&path, &doc, &stale_texts)
            .unwrap_err()
            .contains("changed on disk"));
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes);

        // Corrupt plain text with .docx extension is never loaded as Document::Text.
        let bad_docx = root.join("broken.docx");
        std::fs::write(&bad_docx, "plain text pretending to be docx").unwrap();
        assert!(matches!(
            read_document(&bad_docx).unwrap(),
            Document::Unsupported(_)
        ));

        std::fs::remove_dir_all(root).unwrap();
    }
}
