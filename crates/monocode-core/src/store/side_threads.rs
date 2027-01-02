//! Read-only adaptation of original Block.btwThreads. Opening the side surface
//! never rewrites source blocks, provider bindings, or the desktop schema.
use super::{shared, Store};
use crate::{
    provider::Kind,
    transcript::{Row, Transcript},
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub struct DesktopSideThread {
    pub id: String,
    pub source_turn: usize,
    pub snapshot: String,
    pub provider: String,
    pub model: Option<String>,
    pub model_settings: HashMap<String, String>,
    pub cwd: String,
    pub status: String,
    pub error: Option<String>,
    pub rows: Vec<Row>,
    /// Preserve original message IDs, timestamps, rich blocks, providerThreadId
    /// and unknown metadata without using that provider ID to resume a session.
    pub original: Value,
}

fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n").trim().into()
}
fn clipped(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.into();
    }
    let mut text: String = text.chars().take(limit.saturating_sub(1)).collect();
    text.truncate(text.trim_end().len());
    if limit > 0 {
        text.push('…');
    }
    text
}
fn block_text(block: &Value) -> String {
    let role = block["role"].as_str().unwrap_or("");
    let body = normalized(block["text"].as_str().unwrap_or(""));
    let mut lines = Vec::new();
    if role == "tool" {
        let tool = &block["tool"];
        let preview = &tool["preview"];
        for (label, text) in [
            ("Tool", tool["title"].as_str().unwrap_or(&body)),
            ("Kind", tool["kind"].as_str().unwrap_or("")),
            ("Status", tool["status"].as_str().unwrap_or("")),
            ("Detail", tool["detail"].as_str().unwrap_or("")),
            (
                "File",
                preview["path"]
                    .as_str()
                    .or(preview["fileName"].as_str())
                    .unwrap_or(""),
            ),
            ("Query", preview["query"].as_str().unwrap_or("")),
            ("Output", preview["output"].as_str().unwrap_or("")),
        ] {
            let text = normalized(text);
            if !text.is_empty() {
                lines.push(format!("{label}: {text}"));
            }
        }
        for (field, label) in [
            ("startLine", "Start line"),
            ("additions", "Additions"),
            ("deletions", "Deletions"),
        ] {
            if let Some(number) = preview[field].as_i64() {
                lines.push(format!("{label}: {number}"));
            }
        }
        if let Some(entries) = preview["lines"].as_array() {
            let details = entries
                .iter()
                .map(|line| {
                    format!(
                        "{}{}: {}",
                        line["number"]
                            .as_u64()
                            .map_or(String::new(), |number| format!("{number}: ")),
                        line["kind"].as_str().unwrap_or(""),
                        line["text"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !details.is_empty() {
                lines.push(format!("Lines:\n{details}"));
            }
        }
    } else if role == "image" {
        let caption = [
            block["image"]["name"].as_str().unwrap_or(""),
            block["image"]["alt"].as_str().unwrap_or(""),
        ]
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" — ");
        lines.push(format!(
            "Image: {}",
            if caption.is_empty() { &body } else { &caption }
        ));
    } else {
        let label = match role {
            "user" => "User",
            "assistant" => "Assistant",
            "tasks" => "Tasks",
            _ => "Plan",
        };
        lines.push(format!("{label}: {body}"));
    }
    for attachment in block["attachments"].as_array().into_iter().flatten() {
        let name = attachment["name"].as_str().unwrap_or("").trim();
        let mime = attachment["mimeType"].as_str().unwrap_or("").trim();
        if !name.is_empty() || !mime.is_empty() {
            lines.push(format!(
                "Attachment: {}{}",
                if name.is_empty() {
                    "unnamed file"
                } else {
                    name
                },
                if mime.is_empty() {
                    String::new()
                } else {
                    format!(" ({mime})")
                }
            ));
        }
    }
    lines.join("\n")
}
fn snapshot(history: &std::collections::VecDeque<String>) -> Option<String> {
    let mut parts = Vec::new();
    let mut remaining = 64_000usize;
    for bounded in history.iter().rev() {
        let text = clipped(&bounded, remaining);
        if text.is_empty() {
            break;
        }
        remaining = remaining.saturating_sub(text.chars().count() + 2);
        let truncated = text.chars().count() < bounded.chars().count();
        parts.push(text);
        if remaining == 0 || truncated {
            break;
        }
    }
    parts.reverse();
    let text = parts.join("\n\n");
    (!text.is_empty()).then_some(text)
}
fn provider(blocks: &[Value], owner: usize, thread: &Value, fallback: &str) -> Option<String> {
    let kind = thread["harness"]
        .as_str()
        .or(blocks[owner]["turnModel"]["harness"].as_str())
        .or_else(|| {
            blocks[..owner]
                .iter()
                .rev()
                .find_map(|block| block["handoff"]["to"].as_str())
        })
        .or_else(|| {
            blocks[..owner]
                .iter()
                .rev()
                .find_map(|block| block["turnModel"]["harness"].as_str())
        })
        .or_else(|| {
            blocks[owner + 1..]
                .iter()
                .find_map(|block| block["handoff"]["from"].as_str())
        })
        .unwrap_or(fallback);
    let kind = Kind::parse(kind)?;
    (!matches!(kind, Kind::Fx | Kind::Hermes | Kind::Antigravity)).then(|| kind.id().into())
}
impl Store {
    pub fn desktop_side_threads(&self, id: i64) -> Result<Vec<DesktopSideThread>, String> {
        if self.shared.is_none() {
            return Ok(Vec::new());
        }
        // Preserve only the fields needed for provider inference and source
        // boundaries. Snapshot text rolls off once outside the desktop cap.
        let mut blocks = Vec::new();
        let mut offsets = Vec::new();
        let mut row = 0;
        let mut history = std::collections::VecDeque::new();
        let mut chars = 0;
        let mut requested = HashSet::new();
        let mut snapshots = HashMap::new();
        self.shared_visit_blocks(id, |mut block| {
            offsets.push(row);
            row += shared::blocks::project(std::slice::from_ref(&block))?.len();
            if block["internal"] != true && block["orchestration"] != true
                && !block["orchestration"].is_object()
                && matches!(block["role"].as_str(), Some("user" | "assistant" | "tool" | "tasks" | "plan" | "image"))
            {
                let part = clipped(&block_text(&block), 8_000);
                chars += part.chars().count() + 2;
                history.push_back(part);
                while let Some(first) = history.front() {
                    let size = first.chars().count() + 2;
                    if chars - size < 64_000 { break; }
                    chars -= size;
                    history.pop_front();
                }
            }
            for thread in block["btwThreads"].as_array().into_iter().flatten() {
                if let Some(end) = thread["sourceEndBlockId"].as_str() {
                    requested.insert(end.to_owned());
                }
            }
            if let Some(id) = block["id"].as_str() {
                if requested.remove(id) {
                    if let Some(text) = snapshot(&history) {
                        snapshots.insert(blocks.len(), text);
                    }
                }
            }
            if let Some(fields) = block.as_object_mut() {
                fields.retain(|key, _| matches!(key.as_str(),
                    "id" | "role" | "internal" | "draft" | "turnModel" | "handoff" | "btwThreads"));
            }
            blocks.push(block);
            Ok(true)
        })?;
        let session = self
            .sessions()?
            .into_iter()
            .find(|session| session.id == id)
            .ok_or("Session not found")?;
        let mut imported = Vec::new();
        let mut seen = HashSet::new();

        for (owner, block) in blocks.iter().enumerate() {
            for thread in block["btwThreads"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|_| block["role"] == "user" && block["internal"] != true)
            {
                let Some(thread_id) = thread["id"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let Some(end_id) = thread["sourceEndBlockId"].as_str() else {
                    continue;
                };
                let Some(end) = blocks
                    .iter()
                    .position(|block| block["id"].as_str() == Some(end_id))
                else {
                    continue;
                };
                // A future turn cannot be substituted for the saved source bound.
                if end < owner
                    || blocks[owner + 1..=end].iter().any(|block| {
                        block["role"] == "user"
                            && block["draft"] != true
                            && block["internal"] != true
                    })
                {
                    continue;
                }
                let Some(snapshot) = snapshots.get(&end).cloned() else {
                    continue;
                };
                let Some(provider) = provider(&blocks, owner, thread, &session.provider) else {
                    continue;
                };
                if !seen.insert(thread_id.to_owned()) {
                    continue;
                }
                let mut rows = Vec::new();
                for message in thread["messages"].as_array().into_iter().flatten() {
                    let Some(role) = message["role"]
                        .as_str()
                        .filter(|role| matches!(*role, "user" | "assistant"))
                    else {
                        continue;
                    };
                    if role == "assistant" {
                        if let Some(activity) = message["blocks"]
                            .as_array()
                            .filter(|blocks| !blocks.is_empty())
                        {
                            rows.extend(shared::blocks::project(activity)?);
                            continue;
                        }
                    }
                    let mut text = Transcript::default();
                    text.begin(role);
                    text.append(message["text"].as_str().unwrap_or(""));
                    text.rows[0].sent_at = message["createdAt"].as_u64();
                    rows.extend(text.rows);
                }
                imported.push(DesktopSideThread {
                    id: thread_id.into(),
                    source_turn: offsets[owner],
                    snapshot,
                    provider: provider.clone(),
                    model: thread["model"]
                        .as_str()
                        .and_then(|model| super::native_model(model, &provider)),
                    model_settings: thread["modelSettings"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter_map(|(key, value)| {
                            value.as_str().map(|value| (key.clone(), value.into()))
                        })
                        .collect(),
                    cwd: session.cwd.clone(),
                    status: thread["status"].as_str().unwrap_or("ready").into(),
                    error: thread["error"].as_str().map(str::to_owned),
                    rows,
                    original: thread.clone(),
                });
            }

        }
        imported.sort_by_key(|thread| thread.original["createdAt"].as_u64().unwrap_or(0));
        Ok(imported)
    }
}

/// The head and all rows always come from one SQLite snapshot.
#[derive(Debug)]
pub struct SideThreadSet {
    pub revision: u64,
    pub threads: Vec<(String, String)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Head {
    revision: u64,
    order: Vec<String>,
}

#[derive(serde::Deserialize)]
struct Legacy {
    revision: u64,
    threads: Vec<Value>,
}

fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

fn validate(ids: &[String]) -> Result<(), String> {
    let mut seen = HashSet::new();
    if ids.iter().any(|id| id.is_empty() || !seen.insert(id)) {
        return Err("Invalid or duplicate side thread id".into());
    }
    Ok(())
}

fn legacy_set(json: &str) -> Result<SideThreadSet, String> {
    let saved: Legacy = decode(json)?;
    let mut order = Vec::new();
    let mut threads = Vec::new();
    for row in saved.threads {
        let id = row["id"].as_str().ok_or("Side thread missing id")?;
        order.push(id.to_owned());
        threads.push((id.to_owned(), row.to_string()));
    }
    validate(&order)?;
    Ok(SideThreadSet {
        revision: saved.revision,
        threads,
    })
}

struct SideRows<'a> {
    db: &'a rusqlite::Connection,
    table: &'static str,
    key: String,
}
impl SideRows<'_> {
    fn get(&self, key: &str, prefix: bool) -> Result<Option<String>, String> {
        use rusqlite::OptionalExtension;
        let column = if prefix {
            "substr(value,1,64)"
        } else {
            "value"
        };
        let sql = format!("SELECT {column} FROM {} WHERE key=?1", self.table);
        self.db
            .query_row(&sql, [key], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())
    }

    fn put(&self, key: &str, value: &str) -> Result<(), String> {
        let sql = format!(
            "INSERT INTO {}(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE
             SET value=excluded.value WHERE value IS NOT excluded.value",
            self.table
        );
        self.db
            .execute(&sql, [key, value])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    // Older versions may have saved since our last export. Only read the
    // revision prefix on the hot path, not a second copy of every thread.
    fn legacy_revision(&self) -> Result<Option<u64>, String> {
        let Some(start) = self.get(&self.key, true)? else {
            return Ok(None);
        };
        if let Some(number) = start
            .strip_prefix(r#"{"revision":"#)
            .and_then(|rest| rest.split_once(','))
            .and_then(|(n, _)| n.parse().ok())
        {
            return Ok(Some(number));
        }
        let raw = self
            .get(&self.key, false)?
            .ok_or("Missing legacy side threads")?;
        Ok(Some(decode::<Legacy>(&raw)?.revision))
    }

    fn head(&self) -> Result<Option<Head>, String> {
        let Some(raw) = self.get(&format!("{}:head", self.key), false)? else {
            return Ok(None);
        };
        let head: Head = decode(&raw)?;
        validate(&head.order)?;
        Ok(Some(head))
    }

    fn load(&self) -> Result<Option<SideThreadSet>, String> {
        let head = self.head()?;
        let old = self.legacy_revision()?;
        if let Some(head) = head.filter(|h| old.is_none_or(|v| h.revision >= v)) {
            let mut threads = Vec::with_capacity(head.order.len());
            for id in head.order {
                let json = self
                    .get(&format!("{}:t:{id}", self.key), false)?
                    .ok_or("Missing side thread")?;
                check_row(&id, &json)?;
                threads.push((id, json));
            }
            return Ok(Some(SideThreadSet {
                revision: head.revision,
                threads,
            }));
        }
        self.get(&self.key, false)?
            .as_deref()
            .map(legacy_set)
            .transpose()
    }
}

fn check_row(id: &str, raw: &str) -> Result<(), String> {
    #[derive(serde::Deserialize)]
    struct Identity {
        id: String,
    }
    if decode::<Identity>(raw)?.id != id {
        return Err("Mismatched side thread id".into());
    }
    Ok(())
}

impl Store {
    fn side_rows<T>(
        &self,
        session: i64,
        write: bool,
        work: impl FnOnce(&SideRows<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        use rusqlite::{Transaction, TransactionBehavior};
        let shared = self.shared.is_some();
        if shared && write {
            self.shared_writable()?;
        }
        let conn = self.native_db().ok_or("Side thread storage unavailable")?;
        let mode = if write {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let tx = Transaction::new_unchecked(conn, mode).map_err(|e| e.to_string())?;
        let value = work(&SideRows {
            db: &tx,
            table: if shared {
                "settings"
            } else {
                "native_settings"
            },
            key: format!("btw:{session}"),
        })?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(value)
    }

    pub fn side_threads(&self, session: i64) -> Result<Option<SideThreadSet>, String> {
        if self.native_db().is_none() {
            return self
                .setting(&format!("btw:{session}"))?
                .as_deref()
                .map(legacy_set)
                .transpose();
        }
        self.side_rows(session, false, |rows| rows.load())
    }

    pub fn save_side_threads(
        &mut self,
        session: i64,
        base: u64,
        revision: u64,
        order: &[String],
        changed: &[(String, String)],
    ) -> Result<(), String> {
        validate(order)?;
        let wanted: HashSet<_> = order.iter().collect();
        let mut updates = HashSet::new();
        for (id, json) in changed {
            if !wanted.contains(id) || !updates.insert(id) {
                return Err("Unexpected side thread update".into());
            }
            check_row(id, json)?;
        }
        // A transient desktop database has no sidecar connection. Its
        // in-memory map can atomically replace one complete envelope.
        if self.native_db().is_none() {
            let current = self.side_threads(session)?;
            if current.as_ref().map_or(0, |s| s.revision) != base || revision <= base {
                return Err("Side conversation revision conflict".into());
            }
            if current.is_none() && self.session(session)?.is_none() {
                return Err("Side conversation parent no longer exists".into());
            }
            let mut available: HashMap<String, String> =
                current.into_iter().flat_map(|s| s.threads).collect();
            available.extend(changed.iter().cloned());
            let mut threads = Vec::new();
            for id in order {
                threads.push(available.remove(id).ok_or("Missing side thread")?);
            }
            return self.save_setting(
                &format!("btw:{session}"),
                &format!(
                    r#"{{"revision":{revision},"threads":[{}]}}"#,
                    threads.join(",")
                ),
            );
        }
        self.side_rows(session, true, |rows| {
            let old = rows.legacy_revision()?;
            let previous = rows.head()?;
            let head = previous.as_ref().map(|h| h.revision);
            if head.max(old).unwrap_or(0) != base || revision <= base {
                return Err(
                    "Side conversations changed in another window. Reopen before saving.".into(),
                );
            }
            if head.is_none() && old.is_none() && self.session(session)?.is_none() {
                return Err("Side conversation parent no longer exists".into());
            }
            let migrating = head.is_none() || old > head;
            let prefix = format!("{}:t:", rows.key);
            for id in order {
                if !updates.contains(id)
                    && (migrating
                        || !previous.as_ref().is_some_and(|h| h.order.contains(id))
                        || rows.get(&format!("{prefix}{id}"), true)?.is_none())
                {
                    return Err("Missing side thread in save".into());
                }
            }
            for (id, json) in changed {
                rows.put(&format!("{prefix}{id}"), json)?;
            }
            if let Some(prior) = previous {
                let sql = format!("DELETE FROM {} WHERE key=?1", rows.table);
                for id in prior.order {
                    if !wanted.contains(&id) {
                        rows.db
                            .execute(&sql, [format!("{prefix}{id}")])
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
            rows.put(
                &format!("{}:head", rows.key),
                &shared::encode(&Head {
                    revision,
                    order: order.to_vec(),
                })?,
            )
        })
    }

    /// Remote sessions live in a settings entry, not in either sessions
    /// table. Commit their removal and the local side thread cleanup together.
    pub(super) fn remove_remote_threads(
        &self,
        key: &str,
        value: &str,
        removed: &[i64],
    ) -> Result<(), String> {
        if removed.is_empty() {
            return self.save_setting(key, value);
        }
        if self.native_db().is_none() {
            self.save_setting(key, value)?;
            for id in removed {
                self.evict_setting(&format!("btw:{id}"));
            }
            return Ok(());
        }
        self.side_rows(removed[0], true, |rows| {
            let sql = format!(
                "DELETE FROM {} WHERE key=?1 OR (key>=?2 AND key<?3)",
                rows.table
            );
            for id in removed {
                rows.db
                    .execute(
                        &sql,
                        [
                            format!("btw:{id}"),
                            format!("btw:{id}:"),
                            format!("btw:{id};"),
                        ],
                    )
                    .map_err(|e| e.to_string())?;
            }
            rows.put(key, value)
        })?;
        self.evict_setting(key);
        Ok(())
    }

    pub fn export_side_threads(&mut self, session: i64) -> Result<(), String> {
        if self.native_db().is_none() {
            return Ok(());
        }
        self.side_rows(session, true, |rows| {
            let Some(head) = rows.head()? else {
                return Ok(());
            };
            if rows
                .legacy_revision()?
                .is_some_and(|old| old >= head.revision)
            {
                return Ok(());
            }
            let saved = rows.load()?.ok_or("Missing side conversations")?;
            let mut json = format!(r#"{{"revision":{},"threads":["#, saved.revision);
            for (i, (_, row)) in saved.threads.iter().enumerate() {
                if i != 0 {
                    json.push(',');
                }
                json.push_str(row);
            }
            json.push_str("]}");
            rows.put(&rows.key, &json)
        })
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    fn row(id: &str, revision: u64) -> (String, String) {
        (
            id.to_owned(),
            serde_json::json!({"id":id,"revision":revision,"draft":"retained"}).to_string(),
        )
    }

    #[test]
    fn legacy_round_trip_conflict_and_deletion_in_both_stores() {
        for shared in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("monocode.db");
            let open = || {
                if shared {
                    Store::open_monocode(&path)
                } else {
                    Store::open(&path)
                }
            };
            let mut db = open().unwrap();
            let id = db.create("codex", "/project").unwrap().id;
            let key = format!("btw:{id}");
            let old = r#"{"revision":7,"threads":[{"id":"a"}]}"#;
            db.save_setting(&key, old).unwrap();
            let mut other = open().unwrap();
            assert_eq!(other.side_threads(id).unwrap().unwrap().revision, 7);
            let order = ["a".to_string(), "b".to_string()];
            db.save_side_threads(id, 7, 8, &order, &[row("a", 1), row("b", 0)])
                .unwrap();
            assert_eq!(db.setting(&key).unwrap().as_deref(), Some(old));
            assert!(other.save_side_threads(id, 7, 9, &[], &[]).is_err());
            db.save_side_threads(id, 8, 9, &order, &[row("a", 2)])
                .unwrap();
            let fresh = other.side_threads(id).unwrap().unwrap();
            assert_eq!(fresh.threads, vec![row("a", 2), row("b", 0)]);
            db.export_side_threads(id).unwrap();
            let raw = other.setting(&key).unwrap().unwrap();
            assert!(raw.starts_with(r#"{"revision":9,"threads":["#));
            assert_eq!(legacy_set(&raw).unwrap().threads, fresh.threads);
            other
                .save_setting(
                    &key,
                    r#"{"revision":11,"threads":[{"id":"b","draft":"old app"}]}"#,
                )
                .unwrap();
            let newer = db.side_threads(id).unwrap().unwrap();
            assert_eq!(newer.revision, 11);
            assert!(newer.threads[0].1.contains("old app"));
            db.export_side_threads(id).unwrap();
            assert_eq!(db.side_threads(id).unwrap().unwrap().revision, 11);
            db.save_side_threads(id, 11, 12, &order[1..], &newer.threads)
                .unwrap();
            assert!(db.setting(&format!("{key}:t:a")).unwrap().is_none());
            let neighbor = format!("{key}0:t:b");
            db.save_setting(&neighbor, "neighbor").unwrap();
            db.delete(id).unwrap();
            for suffix in ["", ":head", ":t:a", ":t:b"] {
                assert!(db.setting(&format!("{key}{suffix}")).unwrap().is_none());
            }
            assert_eq!(db.setting(&neighbor).unwrap().as_deref(), Some("neighbor"));
            assert!(db
                .save_side_threads(id, 0, 1, &order, &[row("a", 0), row("b", 0)])
                .is_err());
        }
    }

    #[test]
    fn failed_head_update_rolls_back_rows_and_broken_sets_cannot_overwrite_export() {
        let mut db = Store::open(std::path::Path::new(":memory:")).unwrap();
        let id = db.create("codex", "/project").unwrap().id;
        let order = ["a".into(), "b".into()];
        db.save_side_threads(id, 0, 1, &order, &[row("a", 0), row("b", 0)])
            .unwrap();
        db.export_side_threads(id).unwrap();
        let key = format!("btw:{id}");
        let snapshot = db.setting(&key).unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_head BEFORE UPDATE ON native_settings
            WHEN NEW.key LIKE 'btw:%:head' BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        assert!(db
            .save_side_threads(id, 1, 2, &order[..1], &[row("a", 1)])
            .is_err());
        let saved = db.side_threads(id).unwrap().unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.threads, vec![row("a", 0), row("b", 0)]);
        db.conn.execute_batch("DROP TRIGGER fail_head").unwrap();
        db.save_side_threads(id, 1, 2, &order, &[row("a", 1)])
            .unwrap();
        db.conn
            .execute(
                "DELETE FROM native_settings WHERE key=?1",
                [format!("{key}:t:b")],
            )
            .unwrap();
        assert!(db.side_threads(id).is_err());
        assert!(db.export_side_threads(id).is_err());
        assert_eq!(db.setting(&key).unwrap(), snapshot);
    }
}
