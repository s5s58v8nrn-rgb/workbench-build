//! Files the app writes on a conversation's behalf, such as pasted images, live
//! beside the database in `<database>.threads/<session>/` so deleting the conversation removes them.
//! Files the user attached from elsewhere on disk are only referenced, never
//! copied here, and never deleted.
//!
//! Older builds used a shared `threads/` directory. It is deliberately left
//! intact, even on deletion: another database or backup may reference its files.
//! Legacy files require manual cleanup after all references are no longer needed.
use super::{ReadPool, Store};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

const ATTACHMENTS: &str = "attachments";
/// Copies of files attached to queued messages, by session handle; see
/// `follow_up::State::retain_attachments`. Databases in one folder share it.
const MESSAGE_FILES: &str = "composer-messages";
/// How often to look again at files that something still refers to.
const RECHECK_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const REMOTE_PREFIX: &str = "remote:";
/// Encoded names start with this so they never collide with a plain id.
const ENCODED_PREFIX: &str = "x-";

/// Folder name for a persisted session id. Plain ids are used verbatim; ids
/// with path-unsafe characters, such as remote ids, are hex-encoded.
fn folder_name(id: &str) -> String {
    let plain = !id.is_empty()
        && !id.starts_with('.')
        && !id.starts_with(ENCODED_PREFIX)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if plain {
        id.to_owned()
    } else {
        let hex: String = id.bytes().map(|b| format!("{b:02x}")).collect();
        format!("{ENCODED_PREFIX}{hex}")
    }
}

fn session_id(folder: &str) -> Option<String> {
    let Some(hex) = folder.strip_prefix(ENCODED_PREFIX) else {
        return Some(folder.to_owned());
    };
    if hex.len() % 2 != 0 {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

impl Store {
    fn threads_root(&self) -> Option<PathBuf> {
        // The old shared `threads` directory has no database ownership; leave it intact.
        self.data_dir()?;
        let path = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let mut root = path.into_os_string();
        root.push(".threads");
        Some(root.into())
    }
    /// The conversation's own folder, or `None` for in-memory stores.
    pub fn thread_dir(&self, id: i64) -> Result<Option<PathBuf>, String> {
        let Some(root) = self.threads_root() else {
            return Ok(None);
        };
        Ok(Some(
            root.join(folder_name(&self.persisted_session_id(id)?)),
        ))
    }
    /// Where pasted images and other app-made attachments for `id` are written.
    pub fn thread_attachments_dir(&self, id: i64) -> Result<Option<PathBuf>, String> {
        Ok(self.thread_dir(id)?.map(|dir| dir.join(ATTACHMENTS)))
    }
    /// Moves files from `staging` into the conversation's attachment folder and
    /// returns the updated paths. Only app-created files contained in `staging`
    /// are moved; other paths are returned unchanged.
    pub fn adopt_attachments(
        &self,
        id: i64,
        staging: &Path,
        paths: Vec<PathBuf>,
        staged: &[PathBuf],
    ) -> Result<Vec<PathBuf>, String> {
        let Some(dir) = self.thread_attachments_dir(id)? else {
            return Ok(paths);
        };
        let staging = staging.canonicalize().ok();
        let mut created = false;
        paths
            .into_iter()
            .map(|path| {
                let contained = staging.as_ref().is_some_and(|root| {
                    path.canonicalize()
                        .is_ok_and(|resolved| resolved.starts_with(root))
                });
                let (true, Some(name)) = (staged.contains(&path) && contained, path.file_name())
                else {
                    return Ok(path);
                };
                if !created {
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    created = true;
                }
                let target = dir.join(name);
                if std::fs::rename(&path, &target).is_err() {
                    // Staging may be on another volume.
                    std::fs::copy(&path, &target).map_err(|e| e.to_string())?;
                    let _ = std::fs::remove_file(&path);
                }
                Ok(target)
            })
            .collect()
    }
    pub(super) fn message_files_dir(&self, id: i64) -> Option<PathBuf> {
        Some(self.data_dir()?.join(MESSAGE_FILES).join(id.to_string()))
    }
    /// Finish deleting conversations: remove what an interrupted deletion left
    /// in the sidecar, and the copies of files attached to their queued
    /// messages. Copies that anything saved still refers to are kept. Returns
    /// how many folders were removed.
    pub fn sweep_deleted_sessions(&self) -> Result<usize, String> {
        if self.shared.is_none() || self.shared_writable().is_err() {
            return Ok(0);
        }
        let pending = self.shared_pending_cleanup(i64::MAX)?;
        let (Some(pool), Some(data)) = (self.read_pool(), self.data_dir()) else {
            return Ok(0);
        };
        let removed = remove_message_files(&pool, data, &pending)?;
        for id in pending {
            if let Some(dir) = self.message_files_dir(id) {
                self.shared_clean_up(id, dir.symlink_metadata().is_err())?;
            }
        }
        Ok(removed)
    }
    /// The same without keeping the store: looking for references reads all of
    /// the database. An entry whose files are gone is dropped by the next one.
    fn sweep_deleted_sessions_later(&self) -> Result<(), String> {
        let before = crate::time::now_ms().saturating_sub(RECHECK_MS);
        let mut pending = self.shared_pending_cleanup(before.min(i64::MAX as u64) as i64)?;
        pending.retain(|&id| {
            let left = self
                .message_files_dir(id)
                .is_some_and(|dir| dir.symlink_metadata().is_ok());
            if !left {
                let _ = self.shared_clean_up(id, true);
            }
            left
        });
        if pending.is_empty() {
            return Ok(());
        }
        let (Some(pool), Some(data)) = (self.read_pool(), self.data_dir().map(Path::to_owned))
        else {
            return Ok(());
        };
        std::thread::spawn(move || {
            if let Err(error) = remove_message_files(&pool, &data, &pending) {
                eprintln!("Cannot clean up deleted conversations' attachments: {error}");
            }
        });
        Ok(())
    }
    /// Sessions whose copied files any saved text mentions, in either database.
    fn mentioned_message_files(&self) -> Result<HashSet<i64>, String> {
        let mut found = HashSet::new();
        let sidecar = self.shared.as_ref().and(self.native_db());
        for conn in [Some(&self.conn), sidecar].into_iter().flatten() {
            let mut query = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type='table'
                     AND name NOT GLOB 'sqlite_*' AND sql NOT LIKE 'CREATE VIRTUAL%'",
                )
                .map_err(|e| e.to_string())?;
            let tables = query
                .query_map([], |row| row.get::<_, String>(0))
                .and_then(|names| names.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(|e| e.to_string())?;
            for table in tables {
                // Any column may hold one: messages, queues, notes, settings.
                let name = table.replace('"', "\"\"");
                let mut query = conn
                    .prepare(&format!("SELECT * FROM \"{name}\""))
                    .map_err(|e| e.to_string())?;
                let columns = query.column_count();
                let mut rows = query.query([]).map_err(|e| e.to_string())?;
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    for column in 0..columns {
                        let value = row.get_ref(column).map_err(|e| e.to_string())?;
                        if let rusqlite::types::ValueRef::Text(text) = value {
                            mentions(&String::from_utf8_lossy(text), &mut found);
                        }
                    }
                }
            }
        }
        Ok(found)
    }
    /// Removes folders whose conversation no longer exists, for example after a
    /// crash between deleting the conversation and its folder, or a deletion by
    /// another app sharing this database. Returns how many were removed.
    pub fn sweep_thread_dirs(&self) -> Result<usize, String> {
        if self.shared.is_some() && self.shared_writable().is_err() {
            return Ok(0);
        }
        if self.shared.is_some() {
            self.sweep_deleted_sessions_later()?;
        }
        let Some(root) = self.threads_root() else {
            return Ok(0);
        };
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.to_string()),
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Some(id) = entry.file_name().to_str().and_then(session_id) else {
                continue;
            };
            // Remote sessions are not listed locally; leave them alone.
            if id.starts_with(REMOTE_PREFIX) || self.session_row_exists(&id)? {
                continue;
            }
            if std::fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
    fn session_row_exists(&self, id: &str) -> Result<bool, String> {
        let (query, key): (&str, &dyn rusqlite::ToSql) = if self.shared.is_some() {
            ("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)", &id)
        } else {
            match id.parse::<i64>() {
                Ok(_) => (
                    "SELECT EXISTS(SELECT 1 FROM native_sessions WHERE id=?1)",
                    &id,
                ),
                // Not a native id; keep the folder rather than guess.
                Err(_) => return Ok(true),
            }
        };
        self.conn
            .query_row(query, [key], |row| row.get(0))
            .map_err(|e| e.to_string())
    }
}

pub(super) fn remove_dir(dir: Option<PathBuf>) {
    if let Some(dir) = dir {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // The startup sweep retries anything left behind.
            Err(e) => eprintln!("Could not remove {}: {e}", dir.display()),
        }
    }
}

/// Session handles in every `composer-messages/<session>` path in `text`.
fn mentions(text: &str, found: &mut HashSet<i64>) {
    for (at, name) in text.match_indices(MESSAGE_FILES) {
        let mut rest = &text[at + name.len()..];
        while let Some(next) = ["/", "\\", "%2F", "%2f", "%5C", "%5c"]
            .iter()
            .find_map(|separator| rest.strip_prefix(separator))
        {
            rest = next;
        }
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if let Ok(id) = rest[..end].parse() {
            found.insert(id);
        }
    }
}

/// Removes these deleted sessions' copies, unless something refers to them.
/// Only folders that the app itself named and filled are ever touched.
fn remove_message_files(pool: &ReadPool, data: &Path, sessions: &[i64]) -> Result<usize, String> {
    let root = data.join(MESSAGE_FILES);
    let real = |path: &Path| path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
    if !real(&root) {
        return Ok(0);
    }
    let folders: Vec<_> = sessions
        .iter()
        .map(|id| (*id, root.join(id.to_string())))
        .filter(|(_, folder)| real(folder))
        .collect();
    if folders.is_empty() || has_other_database(data, &pool.path)? {
        return Ok(0);
    }
    let mentioned = pool.read(|store| store.mentioned_message_files())?;
    let mut removed = 0;
    for (id, folder) in folders {
        if !mentioned.contains(&id) {
            std::fs::remove_dir_all(&folder).map_err(|e| e.to_string())?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// A copy of the database beside it can still contain the conversation.
fn has_other_database(data: &Path, own: &Path) -> Result<bool, String> {
    for entry in std::fs::read_dir(data).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|kind| kind == "db") && path.file_name() != own.file_name()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_round_trip_and_stay_inside_the_root() {
        for id in [
            "42",
            "abc-DEF_9",
            "remote:env:7",
            "../etc",
            ".hidden",
            "x-41",
            "a/b",
            "",
        ] {
            let name = folder_name(id);
            assert!(!name.contains('/') && !name.contains('\\') && !name.starts_with('.'));
            assert_eq!(session_id(&name).as_deref(), Some(id), "{id}");
        }
        assert_eq!(folder_name("42"), "42");
    }

    #[test]
    fn deleting_a_session_removes_its_folder_and_sweep_clears_orphans() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::open_monocode(&temp.path().join("sessions.db")).unwrap();
        let kept = store.create("claude", "/tmp").unwrap().id;
        let deleted = store.create("claude", "/tmp").unwrap().id;
        let kept_dir = store.thread_attachments_dir(kept).unwrap().unwrap();
        let deleted_dir = store.thread_dir(deleted).unwrap().unwrap();
        std::fs::create_dir_all(&kept_dir).unwrap();
        std::fs::create_dir_all(deleted_dir.join(ATTACHMENTS)).unwrap();
        std::fs::write(deleted_dir.join(ATTACHMENTS).join("pasted.png"), b"png").unwrap();

        store.delete(deleted).unwrap();
        assert!(!deleted_dir.exists());
        assert!(kept_dir.exists());

        let root = store.threads_root().unwrap();
        let orphan = root.join(folder_name("gone"));
        let remote = root.join(folder_name("remote:env:1"));
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::create_dir_all(&remote).unwrap();
        assert_eq!(store.sweep_thread_dirs().unwrap(), 1);
        assert!(!orphan.exists());
        assert!(remote.exists());
        assert!(kept_dir.exists());
    }

    #[test]
    fn adopting_moves_only_staged_files() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open_monocode(&temp.path().join("data/sessions.db")).unwrap();
        let id = store.create("claude", "/tmp").unwrap().id;
        let staging = temp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let staged = staging.join("pasted-1.png");
        let user = staging.join("photo.png");
        std::fs::write(&staged, b"a").unwrap();
        std::fs::write(&user, b"b").unwrap();

        let paths = store
            .adopt_attachments(
                id,
                &staging,
                vec![staged.clone(), user.clone()],
                std::slice::from_ref(&staged),
            )
            .unwrap();
        let dir = store.thread_attachments_dir(id).unwrap().unwrap();
        assert_eq!(paths, vec![dir.join("pasted-1.png"), user.clone()]);
        assert!(!staged.exists());
        assert!(paths[0].exists() && user.exists());
    }
    #[test]
    fn sweep_preserves_other_database_files() {
        let temp = tempfile::tempdir().unwrap();
        let live = Store::open_monocode(&temp.path().join("live.db")).unwrap();
        let backup = Store::open_monocode(&temp.path().join("backup.db")).unwrap();
        let id = live.create("claude", "/tmp").unwrap().id;
        let image = live
            .thread_attachments_dir(id)
            .unwrap()
            .unwrap()
            .join("image.png");
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        std::fs::write(&image, b"image").unwrap();
        let legacy = temp.path().join("threads/legacy/attachments/image.png");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, b"legacy").unwrap();
        backup.sweep_thread_dirs().unwrap();
        assert!(legacy.exists(), "backup sweep deleted a legacy image");
        assert!(
            image.exists(),
            "backup sweep deleted the live database image"
        );
    }

    #[test]
    fn deleting_conversation_preserves_legacy_files_shared_with_backup() {
        let temp = tempfile::tempdir().unwrap();
        let live = Store::open_monocode(&temp.path().join("live.db")).unwrap();
        let id = live.create("claude", "/tmp").unwrap().id;
        let persisted = live.persisted_session_id(id).unwrap();
        drop(live);
        std::fs::copy(temp.path().join("live.db"), temp.path().join("backup.db")).unwrap();
        let mut live = Store::open_monocode(&temp.path().join("live.db")).unwrap();
        let backup = Store::open_monocode(&temp.path().join("backup.db")).unwrap();
        assert!(backup.session_row_exists(&persisted).unwrap());
        let id = live.resolve_session_id(&persisted).unwrap();
        let image = temp
            .path()
            .join("threads")
            .join(folder_name(&persisted))
            .join("attachments/image.png");
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        std::fs::write(&image, b"legacy").unwrap();

        live.delete(id).unwrap();
        live.sweep_thread_dirs().unwrap();
        backup.sweep_thread_dirs().unwrap();
        assert_eq!(std::fs::read(image).unwrap(), b"legacy");
    }

    #[test]
    fn adopting_parent_escape_preserves_original() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::open_monocode(&temp.path().join("sessions.db")).unwrap();
        let id = store.create("claude", "/tmp").unwrap().id;
        let staging = temp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let original = temp.path().join("image.png");
        std::fs::write(&original, b"image").unwrap();
        let path = staging.join("..").join("image.png");
        store
            .adopt_attachments(id, &staging, vec![path.clone()], &[path])
            .unwrap();
        store.delete(id).unwrap();
        assert!(original.exists(), "parent escape moved the original");
    }

    #[cfg(unix)]
    #[test]
    fn adopting_symlink_escape_preserves_original() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::open_monocode(&temp.path().join("sessions.db")).unwrap();
        let id = store.create("claude", "/tmp").unwrap().id;
        let staging = temp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let original = temp.path().join("image.png");
        std::fs::write(&original, b"image").unwrap();
        std::os::unix::fs::symlink(temp.path(), staging.join("link")).unwrap();
        let path = staging.join("link/image.png");
        store
            .adopt_attachments(id, &staging, vec![path.clone()], &[path])
            .unwrap();
        store.delete(id).unwrap();
        assert!(original.exists(), "symlink escape moved the original");
    }

    fn queue_with_attachment(store: &Store, id: i64, file: &Path) -> PathBuf {
        let mut state = crate::follow_up::State {
            revision: 1,
            messages: vec![crate::follow_up::Message {
                id: "queued".into(),
                text: "Look".into(),
                attachments: vec![file.to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };
        state.retain_attachments(id, store.data_dir()).unwrap();
        store.save_follow_ups(id, &state).unwrap();
        state.messages[0].attachments[0].clone()
    }

    #[test]
    fn deleting_a_session_removes_copies_of_its_queued_files_but_no_original() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("photo.png");
        std::fs::write(&original, b"photo").unwrap();
        let data = temp.path().join("data");
        let mut store = Store::open_monocode(&data.join("sessions.db")).unwrap();
        let [gone, reused, kept] = [(); 3].map(|()| store.create("claude", "/tmp").unwrap().id);
        let copies = [gone, reused, kept].map(|id| queue_with_attachment(&store, id, &original));
        // The user moved a queued file into another conversation.
        store
            .save_setting(
                &format!("btw:{kept}"),
                &serde_json::json!({ "file": copies[1] }).to_string(),
            )
            .unwrap();
        store.delete(gone).unwrap();
        store.delete(reused).unwrap();

        // Another database here could still show the deleted conversation.
        let backup = data.join("backup.db");
        std::fs::write(&backup, b"").unwrap();
        assert_eq!(store.sweep_deleted_sessions().unwrap(), 0);
        assert!(copies.iter().all(|copy| copy.exists()));
        std::fs::remove_file(&backup).unwrap();

        // The entries outlive a restart.
        drop(store);
        let mut store = Store::open_monocode(&data.join("sessions.db")).unwrap();
        assert_eq!(store.sweep_deleted_sessions().unwrap(), 1);
        assert!(!store.message_files_dir(gone).unwrap().exists());
        assert!(copies[1].exists() && copies[2].exists());
        store.save_setting(&format!("btw:{kept}"), "{}").unwrap();
        assert_eq!(store.sweep_deleted_sessions().unwrap(), 1);
        assert!(!copies[1].exists() && copies[2].exists());
        assert!(store.shared_pending_cleanup(i64::MAX).unwrap().is_empty());
        assert_eq!(std::fs::read(&original).unwrap(), b"photo");
        // Nothing is queued for a conversation without copies.
        let plain = store.create("claude", "/tmp").unwrap().id;
        store.delete(plain).unwrap();
        assert!(store.shared_pending_cleanup(i64::MAX).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn sweeping_deleted_sessions_never_follows_a_link() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("mine.txt"), b"mine").unwrap();
        let data = temp.path().join("data");
        let mut store = Store::open_monocode(&data.join("sessions.db")).unwrap();
        let id = store.create("claude", "/tmp").unwrap().id;
        let folder = store.message_files_dir(id).unwrap();
        std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &folder).unwrap();
        store.delete(id).unwrap();
        assert_eq!(store.sweep_deleted_sessions().unwrap(), 0);
        assert!(outside.join("mine.txt").exists());
    }

    #[test]
    fn mentions_read_paths_of_every_platform() {
        let mut found = HashSet::new();
        mentions(
            r#"{"path":"/Data/composer-messages/12/ab/0/a.png","win":"C:\\d\\composer-messages\\34\\x"}
               file:///composer-messages%2F56%2Fa composer-messages/ composer-messages/x"#,
            &mut found,
        );
        assert_eq!(found, HashSet::from([12, 34, 56]));
    }
}
