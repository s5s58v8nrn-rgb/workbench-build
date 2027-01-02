//! Native metadata lives separately from the desktop schema. Updating one key
//! must not clone, serialize and fsync every cached app result under the Store
//! mutex. SQLite commits only the changed key and retains durable receipts.
use super::{parse, sql};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use std::{collections::BTreeMap, path::Path};

type Snapshot = BTreeMap<String, String>;

/// Receipts and cached app results can each be megabytes, and most are never
/// asked for again. Longer values stay on disk until their key is read.
const CACHED_BYTES: usize = 16 * 1024;

pub(super) fn is_cached(value: &str) -> bool {
    value.len() <= CACHED_BYTES
}
/// The values a writer keeps in memory. The length is part of a row's header:
/// skipping a long value does not read it.
pub(super) fn load(conn: &Connection) -> Result<Snapshot, String> {
    let mut query = sql(conn.prepare(
        "SELECT key,value FROM settings WHERE octet_length(value)<=?1 AND key NOT GLOB 'btw:*'",
    ))?;
    let values = sql(query.query_map([CACHED_BYTES as i64], |row| Ok((row.get(0)?, row.get(1)?))))?;
    sql(values.collect())
}
/// Store one value. Saving the one already there writes nothing.
pub(super) fn save(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    sql(conn.execute(
        "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE
         SET value=excluded.value WHERE value IS NOT excluded.value",
        params![key, value],
    ))?;
    Ok(())
}
/// How many values there are, and their length in bytes.
pub(super) fn usage(conn: &Connection) -> Result<(u64, u64), String> {
    sql(conn.query_row(
        "SELECT count(*),coalesce(sum(octet_length(value)),0) FROM settings",
        [],
        |row| {
            let size = |value: i64| value.max(0) as u64;
            Ok((size(row.get(0)?), size(row.get(1)?)))
        },
    ))
}

fn legacy(path: &Path) -> Result<Snapshot, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse(&raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn open(
    database: &Path,
    read_only: bool,
) -> Result<(Snapshot, Option<Connection>), String> {
    if database == Path::new(":memory:") {
        return Ok((BTreeMap::new(), None));
    }
    let name = database.file_name().unwrap_or_default().to_string_lossy();
    let path = database.with_file_name(format!("{name}.gpui.sqlite3"));
    let old_path = database.with_file_name(format!("{name}.gpui.json"));
    if read_only && !path.exists() {
        return Ok((legacy(&old_path)?, None));
    }
    if !read_only {
        // Match the old metadata file's permissions before storing any values.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.to_string()),
        }
    }
    let flags = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let conn = sql(Connection::open_with_flags(&path, flags))?;
    sql(conn.busy_timeout(std::time::Duration::from_secs(5)))?;
    let version: i64 = sql(conn.query_row("PRAGMA user_version", [], |row| row.get(0)))?;
    if version > 1 {
        return Err(format!("Unsupported native settings version: {version}"));
    }
    if read_only && version == 0 {
        // An interrupted initial import has not replaced the legacy snapshot.
        return Ok((legacy(&old_path)?, None));
    }
    if !read_only {
        if version == 0 {
            // Without effect unless the file is still empty.
            sql(conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;"))?;
        }
        sql(conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;"))?;
        if version == 0 {
            // Another native window may have finished the import while this
            // connection waited. Acquire the writer before checking its marker.
            let tx = sql(Transaction::new_unchecked(
                &conn,
                TransactionBehavior::Immediate,
            ))?;
            let version: i64 = sql(tx.query_row("PRAGMA user_version", [], |row| row.get(0)))?;
            if version == 0 {
                let mut values = legacy(&old_path)?;
                sql(tx.execute_batch(
                    "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
                ))?;
                {
                    let mut insert =
                        sql(tx.prepare("INSERT INTO settings(key,value) VALUES(?1,?2)"))?;
                    for (key, value) in &values {
                        sql(insert.execute(params![key, value]))?;
                    }
                }
                // The marker and all imported keys commit together. Keep the old
                // file untouched as a backup, but never re-import stale values.
                sql(tx.execute_batch("PRAGMA user_version=1;"))?;
                sql(tx.commit())?;
                sql(conn.execute_batch(super::tail::STREAM_SCHEMA))?;
                values.retain(|key, value| !key.starts_with("btw:") && is_cached(value));
                return Ok((values, Some(conn)));
            }
        }
        // Extra tables, not a new version: older builds still open this file.
        sql(conn.execute_batch(super::tail::STREAM_SCHEMA))?;
    }
    if read_only {
        // A reader looks up the few keys it needs; see `read`.
        return Ok((BTreeMap::new(), Some(conn)));
    }
    let values = load(&conn)?;
    Ok((values, Some(conn)))
}

/// One current value, read from the sidecar itself.
pub(super) fn read(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    sql(conn
        .query_row("SELECT value FROM settings WHERE key=?1", [key], |row| {
            row.get(0)
        })
        .optional())
}

/// Every key starting with `prefix`, through the key's index. Prefixes end in
/// an ASCII character, so the next one bounds the range.
pub(super) fn read_prefix(
    conn: &Connection,
    prefix: &str,
) -> Result<Vec<(String, String)>, String> {
    let mut end = prefix.to_owned();
    let last = end
        .pop()
        .filter(char::is_ascii)
        .ok_or("Unsupported settings prefix")?;
    end.push((last as u8 + 1) as char);
    let mut query =
        sql(conn.prepare("SELECT key,value FROM settings WHERE key>=?1 AND key<?2 ORDER BY key"))?;
    let rows = sql(query.query_map([prefix, end.as_str()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }))?;
    sql(rows.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn legacy_settings_and_large_receipts_import_once_without_changing_desktop_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        drop(Store::open_monocode(&path).unwrap());
        // Exercise a legacy installation, before the sidecar existed.
        std::fs::remove_file(dir.path().join("monocode.db.gpui.sqlite3")).unwrap();
        let old = dir.path().join("monocode.db.gpui.json");
        let receipt = "large result".repeat(100_000);
        let values = BTreeMap::from([
            ("workspace", "saved tabs"),
            ("mono-app-receipt:1:request", receipt.as_str()),
        ]);
        let original = serde_json::to_vec(&values).unwrap();
        std::fs::write(&old, &original).unwrap();
        let desktop = std::fs::read(&path).unwrap();
        let store = Store::open_monocode(&path).unwrap();
        assert_eq!(
            store.setting("workspace").unwrap().as_deref(),
            Some("saved tabs")
        );
        assert_eq!(
            store.setting("mono-app-receipt:1:request").unwrap(),
            Some(receipt.clone())
        );
        store.save_setting("workspace", "new tabs").unwrap();
        drop(store);
        assert_eq!(std::fs::read(&old).unwrap(), original);
        assert_eq!(std::fs::read(&path).unwrap(), desktop);
        let reopened = Store::open_monocode(&path).unwrap();
        assert_eq!(
            reopened.setting("workspace").unwrap().as_deref(),
            Some("new tabs")
        );
        assert_eq!(
            reopened.setting("mono-app-receipt:1:request").unwrap(),
            Some(receipt)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.path().join("monocode.db.gpui.sqlite3"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn small_updates_do_not_rewrite_large_cached_results_and_unchanged_saves_do_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_monocode(&dir.path().join("monocode.db")).unwrap();
        store
            .save_setting("mono-app-receipt:1:large", &"x".repeat(10_000_000))
            .unwrap();
        let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let wal = dir.path().join("monocode.db.gpui.sqlite3-wal");
        for i in 0..10 {
            store.save_setting("workspace", &i.to_string()).unwrap();
        }
        let bytes = std::fs::metadata(&wal).unwrap().len();
        assert!(bytes < 100_000, "ten tiny updates wrote {bytes} bytes");
        let changes = conn.total_changes();
        store.save_setting("workspace", "9").unwrap();
        assert_eq!(conn.total_changes(), changes);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), bytes);
    }

    #[test]
    fn long_values_stay_on_disk_until_they_are_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let mut store = Store::open_monocode(&path).unwrap();
        let receipt = "回执".repeat(1_000_000);
        for i in 0..4 {
            let key = format!("mono-app-receipt:1:{i}");
            store.save_setting(&key, &receipt).unwrap();
        }
        store.save_setting("workspace", "tabs").unwrap();
        // As a crash leaves it: a value that grew, and one that shrank.
        store.save_setting("grows", "small").unwrap();
        store.save_setting("grows", &receipt).unwrap();
        store.save_setting("shrinks", &receipt).unwrap();
        store.save_setting("shrinks", "small").unwrap();
        let held = |store: &Store| -> Vec<String> {
            let extras = store.shared.as_ref().unwrap().extras.borrow();
            extras.keys().cloned().collect()
        };
        let check = |store: &Store| {
            assert_eq!(held(store), ["shrinks", "workspace"]);
            for key in ["mono-app-receipt:1:3", "grows"] {
                assert!(
                    store.setting(key).unwrap() == Some(receipt.clone()),
                    "{key}"
                );
            }
            assert_eq!(store.setting("shrinks").unwrap().unwrap(), "small");
            assert_eq!(store.setting("missing").unwrap(), None);
            // Reading one does not start to keep it.
            assert_eq!(held(store), ["shrinks", "workspace"]);
        };
        check(&store);
        store.recover_after_poison().unwrap();
        check(&store);
        drop(store);
        let store = Store::open_monocode(&path).unwrap();
        check(&store);
        let (keys, bytes) = store.settings_usage().unwrap();
        assert_eq!(keys, 7);
        assert!(bytes > 5 * receipt.len() as u64);
        // Saving the same long value again is still no write.
        let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
        let changes = conn.total_changes();
        store.save_setting("grows", &receipt).unwrap();
        assert_eq!(conn.total_changes(), changes);
    }

    #[test]
    fn failed_save_preserves_the_committed_cache_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_monocode(&dir.path().join("monocode.db")).unwrap();
        store.save_setting("workspace", "old").unwrap();
        let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
        conn.execute_batch("PRAGMA query_only=ON").unwrap();
        assert!(store.save_setting("workspace", "new").is_err());
        assert_eq!(store.setting("workspace").unwrap().as_deref(), Some("old"));
        conn.execute_batch("PRAGMA query_only=OFF").unwrap();
        store.save_setting("workspace", "new").unwrap();
        assert_eq!(store.setting("workspace").unwrap().as_deref(), Some("new"));
    }

    #[test]
    fn read_only_legacy_access_does_not_create_or_import_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let old = dir.path().join("monocode.db.gpui.json");
        std::fs::write(&old, r#"{"workspace":"saved"}"#).unwrap();
        let (values, conn) = open(&path, true).unwrap();
        assert_eq!(values["workspace"], "saved");
        assert!(conn.is_none());
        assert!(!dir.path().join("monocode.db.gpui.sqlite3").exists());
        assert_eq!(
            std::fs::read_to_string(&old).unwrap(),
            r#"{"workspace":"saved"}"#
        );
    }

    #[test]
    fn read_only_reopen_sees_current_settings_and_refuses_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let store = Store::open_monocode(&path).unwrap();
        store.save_setting("workspace", "current").unwrap();
        let reader = Store::read_monocode(&path).unwrap();
        assert_eq!(
            reader.setting("workspace").unwrap().as_deref(),
            Some("current")
        );
        assert!(reader.save_setting("workspace", "wrong").is_err());
    }

    #[test]
    fn failed_import_is_retryable_without_losing_legacy_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let old = dir.path().join("monocode.db.gpui.json");
        std::fs::write(&old, "invalid JSON").unwrap();
        assert!(open(&path, false).is_err());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "invalid JSON");
        std::fs::write(&old, r#"{"workspace":"recovered"}"#).unwrap();
        assert_eq!(open(&path, false).unwrap().0["workspace"], "recovered");
    }
}
