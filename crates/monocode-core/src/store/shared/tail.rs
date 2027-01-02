//! Streaming writes touch only the end of a conversation stored as one JSON
//! blob. After a full, validated save this store remembers where the stored
//! text's last blocks begin; the next save splices a new end onto it instead of
//! decoding, projecting, hashing and encoding the whole history again.
//!
//! The memory is used only while nothing else can have changed the history: it
//! is dropped by every other write of this store, and it is ignored once
//! another connection has committed (`PRAGMA data_version`), when the view's
//! revision differs, or when the stored length is not the one last written.
//! Then the save takes the full path with its usual revision check.
//!
//! While a turn streams, even a spliced save makes SQLite rewrite the whole
//! record. Routine saves therefore put the changed blocks in a journal in the
//! native sidecar, which the desktop schema never sees, and the next save of
//! the history itself folds them in. Readers of this app overlay the journal:
//!
//! * `base_hash` is the revision of the stored history it continues. On any
//!   other history it is not applied.
//! * `tip_hash` is the revision with the journal applied.
//! * `folded_hash` is the revision a save was about to commit with the journal
//!   included. After a crash before the journal's removal, it is recognised as
//!   already part of the history.
//!
//! Each journal row is one complete block by position, so applying it never
//! depends on how rows were merged. Older versions ignore these tables.
use super::*;

/// Unchanged blocks kept before the first written one. Parallel tools finish
/// out of order, so a save often starts a few blocks before the previous one.
const KEEP: usize = 16;
/// Settled blocks leave the tail in batches, not on every save.
const SETTLE_AT: usize = 64;
/// A longer tail would hold a second copy of a large history in memory.
const MAX_BYTES: usize = 4 * 1024 * 1024;
/// Conversations streaming at once whose tails are remembered.
const MAX_SESSIONS: usize = 8;
/// A longer journal is folded into the history, so that routine saves keep
/// comparing only a bounded number of blocks.
const JOURNAL_BLOCKS: usize = 256;

pub(super) const STREAM_SCHEMA: &str = "
  CREATE TABLE IF NOT EXISTS session_stream_heads(session_id INTEGER PRIMARY KEY,
    base_hash TEXT NOT NULL, tip_hash TEXT NOT NULL, folded_hash TEXT,
    context_json TEXT, updated_at INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS session_stream_journal(session_id INTEGER NOT NULL,
    seq INTEGER NOT NULL, patch_json TEXT NOT NULL, PRIMARY KEY(session_id,seq));
  CREATE TABLE IF NOT EXISTS session_stream_conflicts(session_id INTEGER NOT NULL,
    saved_at INTEGER NOT NULL, seq INTEGER NOT NULL, patch_json TEXT NOT NULL,
    PRIMARY KEY(session_id,saved_at,seq));
  CREATE TABLE IF NOT EXISTS session_follow_up(session_id INTEGER PRIMARY KEY,
    revision INTEGER NOT NULL, state_json TEXT NOT NULL, queue_json TEXT NOT NULL,
    shared_json TEXT NOT NULL, draft_behind INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS session_cleanup(session_id INTEGER PRIMARY KEY,
    original_id TEXT NOT NULL, checked_at INTEGER NOT NULL DEFAULT 0);";

/// Histories from this size on are copied out of SQLite piece by piece.
const LONG_HISTORY: usize = 1024 * 1024;
const PIECE: usize = 64 * 1024;

/// The text of a long stored history. None leaves it to an ordinary query,
/// which also reports whatever went wrong here.
///
/// A query hands over the whole column in one allocation of SQLite's own. The
/// system allocator keeps such blocks in the footprint after they are freed,
/// more of them the more connections read at once. Here only the copy is large,
/// and it comes from the app's allocator, which gives it back.
pub(super) fn long_history(conn: &Connection, original: &str) -> Option<String> {
    use rusqlite::ffi;
    struct Blob(*mut ffi::sqlite3_blob);
    impl Drop for Blob {
        fn drop(&mut self) {
            // SAFETY: closed once, before its connection; null is allowed.
            unsafe { ffi::sqlite3_blob_close(self.0) };
        }
    }
    // The row must not change between finding it and opening its text.
    let _snapshot = if conn.is_autocommit() {
        Some(Transaction::new_unchecked(conn, TransactionBehavior::Deferred).ok()?)
    } else {
        None
    };
    let row: i64 = conn
        .query_row(
            "SELECT rowid FROM sessions WHERE id=?1 AND typeof(blocks_json)='text'
             AND octet_length(blocks_json)>=?2
             AND (SELECT encoding FROM pragma_encoding)='UTF-8'",
            params![original, LONG_HISTORY as i64],
            |row| row.get(0),
        )
        .optional()
        .ok()??;
    let mut blob = Blob(std::ptr::null_mut());
    // SAFETY: `conn` is open and outlives the handle; the names are C strings,
    // and SQLite sets the handle to null if it cannot open it.
    let opened = unsafe {
        ffi::sqlite3_blob_open(
            conn.handle(),
            c"main".as_ptr(),
            c"sessions".as_ptr(),
            c"blocks_json".as_ptr(),
            row,
            0,
            &mut blob.0,
        )
    };
    if opened != ffi::SQLITE_OK {
        return None;
    }
    // SAFETY: the handle was opened above.
    let bytes = usize::try_from(unsafe { ffi::sqlite3_blob_bytes(blob.0) }).ok()?;
    let mut text = vec![0_u8; bytes];
    for (at, piece) in text.chunks_mut(PIECE).enumerate() {
        let from = i32::try_from(at * PIECE).ok()?;
        // SAFETY: SQLite writes exactly the piece's length, which is in bounds.
        let read = unsafe {
            ffi::sqlite3_blob_read(blob.0, piece.as_mut_ptr().cast(), piece.len() as i32, from)
        };
        if read != ffi::SQLITE_OK {
            return None;
        }
    }
    String::from_utf8(text).ok()
}

/// One session's journal, without its blocks.
pub(super) struct Head {
    base: String,
    tip: String,
    folded: Option<String>,
    context: Option<Usage>,
    updated_at: u64,
}

/// A journal read in one statement, so its head always matches its blocks.
struct Pending {
    head: Head,
    /// Blocks by position, in order. None if any of them is unreadable.
    blocks: Option<Vec<(usize, Value)>>,
}

impl Pending {
    // Validate the base before emitting anything. Both passes read the same
    // text, so a concurrent fold cannot move the boundary between them.
    fn visit(
        self,
        raw: &str,
        mut visit: impl FnMut(Value) -> Result<bool, String>,
    ) -> Result<Option<String>, String> {
        let mut digest = HistoryRevision::start();
        let mut len = 0;
        visit_history(raw, |block| {
            HistoryRevision::push(&mut digest, &block);
            len += 1;
            Ok(true)
        })?;
        let stored = HistoryRevision::finish(digest, len).hex();
        if stored != self.head.base {
            visit_history(raw, visit)?;
            return Ok(
                (self.head.folded.as_deref() == Some(stored.as_str())).then_some(self.head.tip)
            );
        }
        let patches = self.blocks.ok_or("Unreadable stream journal")?;
        for (seq, _) in &patches {
            if *seq > len {
                return Err("Missing stream journal block".into());
            }
            len = len.max(seq + 1);
        }
        let mut patches = patches.into_iter().peekable();
        let mut at = 0;
        let mut more = true;
        visit_history(raw, |mut block| {
            if patches.peek().is_some_and(|(seq, _)| *seq == at) {
                block = patches.next().unwrap().1;
            }
            at += 1;
            more = visit(block)?;
            Ok(more)
        })?;
        for (_, block) in patches {
            if !more {
                break;
            }
            more = visit(block)?;
        }
        Ok(Some(self.head.tip))
    }

    /// Continue `blocks`, if the journal belongs to them. True when they now
    /// include everything journaled, also if a completed save already had.
    fn apply(self, blocks: &mut Vec<Value>) -> bool {
        let stored = HistoryRevision::of(blocks).hex();
        if stored != self.head.base {
            return self.head.folded.as_deref() == Some(stored.as_str());
        }
        let Some(patches) = self.blocks else {
            return false;
        };
        let mut len = blocks.len();
        for (at, _) in &patches {
            if *at > len {
                return false;
            }
            len = len.max(at + 1);
        }
        for (at, block) in patches {
            if at < blocks.len() {
                blocks[at] = block;
            } else {
                blocks.push(block);
            }
        }
        true
    }
}

/// What a journaled tail last saved of one block.
struct Mark {
    revision: HistoryRevision,
    bytes: usize,
}

/// Blocks that SQL reads straight from the stored history while the turn still
/// runs (see `mono_work`) are saved there, not in the journal.
fn read_from_history(block: &Value) -> bool {
    if block["role"] == "visual"
        || block["artifactCards"].is_array()
        || block["monoSpawnedSessions"].is_array()
    {
        return true;
    }
    let tool = &block["tool"];
    block["role"] == "tool"
        && matches!(tool["status"].as_str(), Some("completed" | "success"))
        && [&tool["preview"]["title"], &tool["title"], &block["text"]]
            .into_iter()
            .filter_map(Value::as_str)
            .any(|text| {
                let text = text.to_ascii_lowercase();
                text.contains("monocode") && text.contains("sessions.")
            })
}

pub(super) struct Tail {
    data_version: i64,
    pub(super) revision: HistoryRevision,
    /// What precedes `blocks` in the stored text: its bytes, blocks, display
    /// rows, revision state, and whether it has user messages and drafts.
    bytes: usize,
    count: usize,
    rows: usize,
    digest: Sha256,
    user: bool,
    draft: bool,
    /// Bytes of the whole stored text.
    stored: usize,
    /// The last blocks. Never empty, so an attachment list finds its prompt.
    blocks: Vec<Value>,
    /// Monotonic access tick for LRU eviction across streaming sessions.
    last_used: u64,
    /// One mark per block once a journal continues the stored text. `bytes`
    /// and `stored` keep describing the text without the journal.
    journal: Option<Vec<Mark>>,
}

fn is_user(block: &Value) -> bool {
    block["role"] == "user"
}
fn is_draft(block: &Value) -> bool {
    is_user(block) && block["draft"] == true
}

impl Tail {
    /// `blocks` were just stored as `stored` bytes of compact JSON. The first
    /// `prefix` of them were not written and display as `prefix_rows` rows.
    pub(super) fn new(
        data_version: i64,
        mut blocks: Vec<Value>,
        prefix: usize,
        prefix_rows: usize,
        stored: usize,
    ) -> Result<(HistoryRevision, Option<Self>), String> {
        if blocks.is_empty() {
            return Ok((HistoryRevision::of(&blocks), None));
        }
        let mut from = prefix
            .saturating_sub(KEEP)
            .min(blocks.len().saturating_sub(1));
        // "[a,b,c]" keeps "[a," before a tail stored as "b,c]".
        let mut tail = encode(&blocks[from..])?.len() - 1;
        if tail > MAX_BYTES || tail >= stored {
            let fallback = blocks.len().saturating_sub(KEEP);
            if fallback > from {
                let candidate = encode(&blocks[fallback..])?.len() - 1;
                if candidate <= MAX_BYTES && candidate < stored {
                    from = fallback;
                    tail = candidate;
                }
            }
        }
        let mut digest = HistoryRevision::start();
        for block in &blocks[..from] {
            HistoryRevision::push(&mut digest, block);
        }
        let mut all = digest.clone();
        for block in &blocks[from..] {
            HistoryRevision::push(&mut all, block);
        }
        let revision = HistoryRevision::finish(all, blocks.len());
        if tail > MAX_BYTES || tail >= stored {
            return Ok((revision, None));
        }
        let rows = if from <= prefix {
            let kept = blocks::project(&blocks[from..prefix])?.len();
            prefix_rows.saturating_sub(kept)
        } else {
            prefix_rows + blocks::project(&blocks[prefix..from])?.len()
        };
        let last = blocks.split_off(from);
        Ok((
            revision,
            Some(Self {
                data_version,
                revision,
                bytes: stored - tail,
                count: from,
                rows,
                digest,
                user: blocks.iter().any(is_user),
                draft: blocks.iter().any(is_draft),
                stored,
                blocks: last,
                last_used: 0,
                journal: None,
            }),
        ))
    }
    /// Recompute the revision of the whole history after changing `blocks`.
    fn revise(&mut self) {
        let mut digest = self.digest.clone();
        for block in &self.blocks {
            HistoryRevision::push(&mut digest, block);
        }
        self.revision = HistoryRevision::finish(digest, self.count + self.blocks.len());
    }
    /// A journal this long is folded before it grows any further.
    fn full(&self) -> bool {
        self.journal.as_ref().is_some_and(|marks| {
            marks.len() > JOURNAL_BLOCKS
                || marks.iter().map(|mark| mark.bytes).sum::<usize>() > MAX_BYTES
        })
    }
    /// Move settled blocks out of the tail, leaving `KEEP` before `written`.
    fn settle(&mut self, written: usize) -> Result<(), String> {
        if self.blocks.len() <= SETTLE_AT && self.stored.saturating_sub(self.bytes) <= MAX_BYTES {
            return Ok(());
        }
        let settled = written.min(self.blocks.len() - 1).saturating_sub(KEEP);
        for block in self.blocks.drain(..settled) {
            HistoryRevision::push(&mut self.digest, &block);
            // The block and the comma after it.
            self.bytes += encode(&block)?.len() + 1;
            self.rows += blocks::project(std::slice::from_ref(&block))?.len();
            self.count += 1;
            self.user |= is_user(&block);
            self.draft |= is_draft(&block);
        }
        Ok(())
    }
}

impl Store {
    /// Changes only when another connection commits to this database.
    pub(super) fn shared_data_version(&self) -> Result<i64, String> {
        sql(self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0)))
    }
    pub(super) fn shared_forget_tail(&self, id: i64) {
        self.shared.as_ref().unwrap().tails.borrow_mut().remove(&id);
    }
    pub(super) fn shared_keep_tail(&self, id: i64, mut tail: Tail) {
        let shared = self.shared.as_ref().unwrap();
        let mut tails = shared.tails.borrow_mut();
        if tail.stored.saturating_sub(tail.bytes) > MAX_BYTES {
            tails.remove(&id);
            return;
        }
        let tick = shared.tail_clock.get().wrapping_add(1);
        shared.tail_clock.set(tick);
        tail.last_used = tick;
        while tails.len() >= MAX_SESSIONS && !tails.contains_key(&id) {
            let Some(evict) = tails
                .iter()
                .min_by_key(|(&session_id, entry)| (entry.last_used, session_id))
                .map(|(&session_id, _)| session_id)
            else {
                break;
            };
            tails.remove(&evict);
        }
        tails.insert(id, tail);
    }
    /// Whether the remembered tail still ends the history and holds every block
    /// these patches can change. `head` is the session's journal on disk.
    fn shared_tail_fits(
        &self,
        id: i64,
        data_version: i64,
        patches: &[(usize, &[Row])],
        head: Option<&Head>,
    ) -> bool {
        let shared = self.shared.as_ref().unwrap();
        let tails = shared.tails.borrow();
        let Some(tail) = tails.get(&id) else {
            return false;
        };
        if let Some(&(start, rows)) = patches.first() {
            // A continued first row belongs to the block before it.
            let Some(first) = rows.first().map(|row| row.first) else {
                return false;
            };
            if start < tail.rows || (start == tail.rows && !first) {
                return false;
            }
        }
        // Another window's journal leaves the desktop database unchanged.
        let journal = match (&tail.journal, head) {
            (None, None) => true,
            (Some(_), Some(head)) => head.tip == tail.revision.hex(),
            _ => false,
        };
        let known = shared.snapshots.borrow().get(&id).copied();
        journal
            && patches
                .windows(2)
                .all(|pair| pair[0].0.saturating_add(pair[0].1.len()) <= pair[1].0)
            && tail.data_version == data_version
            && known == Some(tail.revision)
    }
    /// The remembered tail, if it fits. It is taken, so a failed save forgets it.
    fn shared_take_tail(
        &self,
        id: i64,
        data_version: i64,
        patches: &[(usize, &[Row])],
        head: Option<&Head>,
    ) -> Option<Tail> {
        let fits = self.shared_tail_fits(id, data_version, patches, head);
        let shared = self.shared.as_ref().unwrap();
        let tail = shared.tails.borrow_mut().remove(&id)?;
        fits.then_some(tail)
    }
    /// Save row patches (and optional context usage) through the remembered
    /// tail, inside the caller's immediate transaction. `None` wrote nothing:
    /// the caller must save in full. The caller publishes the returned tail
    /// once its transaction commits.
    pub(super) fn shared_write_tail(
        &self,
        id: i64,
        data_version: i64,
        patches: &[(usize, &[Row])],
        context: Option<&Usage>,
    ) -> Result<Option<Tail>, String> {
        let head = self.shared_stream_head(id)?;
        let Some(mut tail) = self.shared_take_tail(id, data_version, patches, head.as_ref()) else {
            return Ok(None);
        };
        let shifted: Vec<(usize, &[Row])> = patches
            .iter()
            .map(|&(start, rows)| (start - tail.rows, rows))
            .collect();
        // The full path reports the same refusal against the whole history.
        let Ok(merged) = blocks::merge_patches(std::mem::take(&mut tail.blocks), &shifted) else {
            return Ok(None);
        };
        tail.blocks = merged.blocks;
        if !self.shared_splice_tail(id, &mut tail, head.as_ref(), context)? {
            return Ok(None);
        }
        tail.settle(merged.prefix)?;
        Ok(Some(tail))
    }
    /// Store the tail's blocks behind the unchanged beginning of the history,
    /// inside the caller's immediate transaction. False wrote nothing.
    fn shared_splice_tail(
        &self,
        id: i64,
        tail: &mut Tail,
        head: Option<&Head>,
        context: Option<&Usage>,
    ) -> Result<bool, String> {
        let text = encode(&tail.blocks)?;
        let text = &text[1..];
        tail.revise();
        self.shared_touch_history(id);
        if let Some(head) = head {
            self.shared_stream_fold(id, head, &tail.revision)?;
        }
        let context = context
            .copied()
            .or_else(|| head.and_then(|head| head.context));
        let columns = &self.shared.as_ref().unwrap().columns;
        let persisted = self.persisted_session_id(id)?;
        let now = crate::time::now_ms().min(i64::MAX as u64) as i64;
        let has_user = tail.user || tail.blocks.iter().any(is_user);
        let has_draft = tail.draft || tail.blocks.iter().any(is_draft);
        let queue = self.shared_queue_behind(id)?;
        use rusqlite::types::{ToSqlOutput, ValueRef};
        let mut sql_set = String::from(
            "blocks_json=CAST(substr(CAST(blocks_json AS BLOB),1,?2) AS TEXT)||?3,updated_at=?4",
        );
        let mut values: Vec<ToSqlOutput<'_>> = vec![
            ToSqlOutput::Borrowed(ValueRef::Text(persisted.as_bytes())),
            ToSqlOutput::from(tail.bytes as i64),
            ToSqlOutput::Borrowed(ValueRef::Text(text.as_bytes())),
            ToSqlOutput::from(now),
            ToSqlOutput::from(tail.stored as i64),
        ];
        for (column, value) in [
            ("has_user_message", ToSqlOutput::from(i64::from(has_user))),
            ("is_draft", ToSqlOutput::from(i64::from(has_draft))),
        ] {
            if columns.contains(column) {
                let idx = values.len() + 1;
                sql_set.push_str(&format!(",{column}=?{idx}"));
                values.push(value);
            }
        }
        if let Some(usage) = context {
            let number = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
            for (column, value) in [
                ("context_used", ToSqlOutput::from(number(usage.used))),
                (
                    "context_window",
                    match usage.window {
                        Some(window) => ToSqlOutput::from(number(window)),
                        None => ToSqlOutput::Borrowed(ValueRef::Null),
                    },
                ),
            ] {
                if columns.contains(column) {
                    let idx = values.len() + 1;
                    sql_set.push_str(&format!(",{column}=?{idx}"));
                    values.push(value);
                }
            }
        }
        if let Some(queue) = &queue {
            for (column, text) in [
                ("queued_messages_json", queue.text.as_str()),
                ("queue_status", queue.status()),
            ] {
                if columns.contains(column) {
                    let idx = values.len() + 1;
                    sql_set.push_str(&format!(",{column}=?{idx}"));
                    values.push(ToSqlOutput::Borrowed(ValueRef::Text(text.as_bytes())));
                }
            }
        }
        // Bytes, not characters: the prefix ends on an ASCII "[" or ",".
        let changed = sql(self.conn.execute(
            &format!("UPDATE sessions SET {sql_set} WHERE id=?1 AND octet_length(blocks_json)=?5"),
            rusqlite::params_from_iter(values),
        ))?;
        if changed != 1 {
            return Ok(false);
        }
        tail.stored = tail.bytes + text.len();
        tail.journal = None;
        Ok(true)
    }

    /// The sidecar, once it has journal tables. An older version's has none.
    fn shared_stream_db(&self) -> Result<Option<&Connection>, String> {
        self.shared_side_table("session_stream_heads")
    }
    /// The sidecar, if it has this table.
    pub(super) fn shared_side_table(&self, table: &str) -> Result<Option<&Connection>, String> {
        let Some(conn) = self.shared.as_ref().unwrap().extras_db.as_ref() else {
            return Ok(None);
        };
        Ok(has_table(conn, table)?.then_some(conn))
    }
    pub(super) fn shared_stream_head(&self, id: i64) -> Result<Option<Head>, String> {
        let Some(conn) = self.shared_stream_db()? else {
            return Ok(None);
        };
        sql(conn
            .query_row(
                "SELECT base_hash,tip_hash,folded_hash,context_json,updated_at
                 FROM session_stream_heads WHERE session_id=?1",
                [id],
                head_from_row,
            )
            .optional())
    }
    fn shared_stream_pending(&self, id: i64) -> Result<Option<Pending>, String> {
        let Some(conn) = self.shared_stream_db()? else {
            return Ok(None);
        };
        let mut query = sql(conn.prepare(
            "SELECT h.base_hash,h.tip_hash,h.folded_hash,h.context_json,h.updated_at,
             j.seq,j.patch_json FROM session_stream_heads h
             LEFT JOIN session_stream_journal j ON j.session_id=h.session_id
             WHERE h.session_id=?1 ORDER BY j.seq",
        ))?;
        let mut records = sql(query.query([id]))?;
        let mut pending: Option<Pending> = None;
        while let Some(record) = sql(records.next())? {
            if pending.is_none() {
                pending = Some(Pending {
                    head: sql(head_from_row(record))?,
                    blocks: Some(Vec::new()),
                });
            }
            let Some(seq) = sql(record.get::<_, Option<i64>>(5))? else {
                continue;
            };
            let Some(pending) = pending.as_mut() else {
                continue;
            };
            match (usize::try_from(seq), parse_column::<Value>(record, 6)) {
                (Ok(seq), Ok(block)) => {
                    if let Some(blocks) = pending.blocks.as_mut() {
                        blocks.push((seq, block));
                    }
                }
                _ => pending.blocks = None,
            }
        }
        Ok(pending)
    }
    /// A history stored as one blob, continued by its journal.
    pub(super) fn shared_blob_blocks(&self, id: i64, original: &str) -> Result<Vec<Value>, String> {
        // Read the journal first. If a save folds it in meanwhile, the history
        // below has its blocks and no longer matches its base; in the other
        // order both reads could miss them.
        let pending = self.shared_stream_pending(id)?;
        let mut blocks: Vec<Value> = match long_history(&self.conn, original) {
            Some(raw) => parse(&raw)?,
            None => sql(self.conn.query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [original],
                |r| Ok(parse_column(r, 0)),
            ))??,
        };
        let included = pending.and_then(|pending| {
            let tip = pending.head.tip.clone();
            pending.apply(&mut blocks).then_some(tip)
        });
        let mut streams = self.shared.as_ref().unwrap().streams.borrow_mut();
        match included {
            Some(tip) => streams.insert(id, tip),
            None => streams.remove(&id),
        };
        Ok(blocks)
    }
    pub(in crate::store) fn stream_tip(&self, id: i64) -> Result<Option<String>, String> {
        Ok(self.shared_stream_head(id)?.map(|h| h.tip))
    }

    /// Decode directly from the stored text, overlaying only the bounded tail.
    pub(super) fn shared_visit_blob(
        &self,
        id: i64,
        original: &str,
        wanted: impl FnOnce(&str) -> bool,
        visit: impl FnMut(Value) -> Result<bool, String>,
    ) -> Result<(), String> {
        let pending = self.shared_stream_pending(id)?;
        let decode = |raw: &str| {
            if let Some(pending) = pending {
                pending.visit(raw, visit)
            } else if wanted(raw) {
                visit_history(raw, visit).map(|_| None)
            } else {
                Ok(None)
            }
        };
        let tip = match long_history(&self.conn, original) {
            Some(raw) => decode(&raw)?,
            None => sql(self.conn.query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [original],
                |row| Ok(decode(row.get_ref(0)?.as_str()?)),
            ))??,
        };
        let mut streams = self.shared.as_ref().unwrap().streams.borrow_mut();
        match tip {
            Some(tip) => streams.insert(id, tip),
            None => streams.remove(&id),
        };
        Ok(())
    }
    /// Save streamed rows and usage without rewriting the history. False saved
    /// nothing: the caller must save to the history itself, which also happens
    /// before a turn's first journaled save and whenever anything looks changed.
    pub(in crate::store) fn shared_stream_append(
        &self,
        id: i64,
        patches: &[(usize, &[Row])],
        context: Option<&Usage>,
    ) -> Result<bool, String> {
        let Some(conn) = self.shared_stream_db()? else {
            return Ok(false);
        };
        // Nothing is written here. Holding the lock keeps another window from
        // saving the history between these checks and the journal's commit.
        let _lock = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let data_version = self.shared_data_version()?;
        let head = self.shared_stream_head(id)?;
        if !self.shared_tail_fits(id, data_version, patches, head.as_ref()) {
            return Ok(false);
        }
        let shared = self.shared.as_ref().unwrap();
        // Leave a full journal's tail in place: it makes folding cheap.
        if shared.tails.borrow().get(&id).is_some_and(Tail::full) {
            return Ok(false);
        }
        let Some(mut tail) = shared.tails.borrow_mut().remove(&id) else {
            return Ok(false);
        };
        let previous = tail.revision;
        let mut marks = match tail.journal.take() {
            Some(marks) => marks,
            None => tail
                .blocks
                .iter()
                .map(|block| {
                    Ok(Mark {
                        revision: HistoryRevision::of(std::slice::from_ref(block)),
                        bytes: encode(block)?.len(),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?,
        };
        let mut changed = Vec::new();
        if !patches.is_empty() {
            let shifted: Vec<(usize, &[Row])> = patches
                .iter()
                .map(|&(start, rows)| (start - tail.rows, rows))
                .collect();
            let Ok(merged) = blocks::merge_patches(std::mem::take(&mut tail.blocks), &shifted)
            else {
                return Ok(false);
            };
            tail.blocks = merged.blocks;
            // A leading attachment list changes the prompt before the prefix.
            for (ix, block) in tail
                .blocks
                .iter()
                .enumerate()
                .skip(merged.prefix.saturating_sub(1))
            {
                let revision = HistoryRevision::of(std::slice::from_ref(block));
                if marks.get(ix).is_some_and(|mark| mark.revision == revision) {
                    continue;
                }
                if read_from_history(block) {
                    return Ok(false);
                }
                let text = encode(block)?;
                let mark = Mark {
                    revision,
                    bytes: text.len(),
                };
                if ix < marks.len() {
                    marks[ix] = mark;
                } else {
                    marks.push(mark);
                }
                changed.push(((tail.count + ix) as i64, text));
            }
            tail.revise();
        }
        tail.journal = Some(marks);
        if !changed.is_empty() || context.is_some() {
            let saved = write_journal(
                conn,
                id,
                head.is_some(),
                (&previous, &tail.revision),
                &changed,
                context,
            );
            // The history can still be saved without the sidecar.
            if saved.is_err() {
                return Ok(false);
            }
        } else if head.is_none() {
            tail.journal = None;
        }
        if tail.journal.is_some() {
            shared.streams.borrow_mut().insert(id, tail.revision.hex());
        }
        shared.snapshots.borrow_mut().insert(id, tail.revision);
        self.shared_keep_tail(id, tail);
        Ok(true)
    }
    /// The caller is about to commit a history that replaces the journaled one.
    /// A journal this store never read into that history is kept aside.
    fn shared_stream_fold(
        &self,
        id: i64,
        head: &Head,
        next: &HistoryRevision,
    ) -> Result<(), String> {
        let Some(conn) = self.shared_stream_db()? else {
            return Ok(());
        };
        let tx = sql(Transaction::new_unchecked(
            conn,
            TransactionBehavior::Immediate,
        ))?;
        if !self.shared_stream_included(id, head) {
            sql(tx.execute(
                "INSERT OR IGNORE INTO session_stream_conflicts(session_id,saved_at,seq,patch_json)
                 SELECT session_id,?2,seq,patch_json FROM session_stream_journal WHERE session_id=?1",
                params![id, now()],
            ))?;
        }
        sql(tx.execute(
            "UPDATE session_stream_heads SET folded_hash=?2 WHERE session_id=?1 AND tip_hash=?3",
            params![id, next.hex(), head.tip],
        ))?;
        sql(tx.commit())
    }
    /// Whether this store's last read or save of the history had the journal.
    fn shared_stream_included(&self, id: i64, head: &Head) -> bool {
        let streams = self.shared.as_ref().unwrap().streams.borrow();
        streams.get(&id) == Some(&head.tip)
    }
    /// Before a whole history is stored: mark its journal as part of it, and
    /// carry over the usage and time that only the journal has.
    pub(super) fn shared_stream_replace(
        &self,
        id: i64,
        next: impl FnOnce() -> HistoryRevision,
        fields: &mut Vec<(&str, Value)>,
    ) -> Result<(), String> {
        let Some(head) = self.shared_stream_head(id)? else {
            return Ok(());
        };
        if self.shared_stream_included(id, &head) {
            if let Some(usage) = head.context {
                if !fields.iter().any(|(name, _)| *name == "context_used") {
                    fields.push(("context_used", json!(usage.used)));
                    fields.push(("context_window", json!(usage.window)));
                }
            }
            if !fields.iter().any(|(name, _)| *name == "updated_at") {
                fields.push(("updated_at", json!(head.updated_at)));
            }
        }
        self.shared_stream_fold(id, &head, &next())
    }
    pub(in crate::store) fn shared_history_token(&self, id: i64) -> Option<HistoryToken> {
        let snapshots = self.shared.as_ref().unwrap().snapshots.borrow();
        snapshots.get(&id).copied().map(HistoryToken)
    }
    pub(in crate::store) fn shared_adopt_history(&self, id: i64, token: HistoryToken) {
        let shared = self.shared.as_ref().unwrap();
        shared.snapshots.borrow_mut().insert(id, token.0);
    }
    /// Publish a committed history and drop the journal folded into it.
    pub(super) fn shared_history_saved(&self, id: i64, revision: HistoryRevision) {
        self.shared
            .as_ref()
            .unwrap()
            .snapshots
            .borrow_mut()
            .insert(id, revision);
        self.shared_stream_clear(id, &revision);
        // A save brings the desktop's queue along.
        self.shared_queue_agreed(id);
    }
    /// Removal may fail: the mark already tells readers to ignore the journal.
    fn shared_stream_clear(&self, id: i64, revision: &HistoryRevision) {
        let revision = revision.hex();
        if !matches!(self.shared_stream_head(id), Ok(Some(head)) if head.folded.as_deref() == Some(revision.as_str()))
        {
            return;
        }
        let Ok(Some(conn)) = self.shared_stream_db() else {
            return;
        };
        let clear = || -> rusqlite::Result<()> {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let folded = tx.execute(
                "DELETE FROM session_stream_heads WHERE session_id=?1 AND folded_hash=?2",
                params![id, revision],
            )?;
            if folded > 0 {
                tx.execute(
                    "DELETE FROM session_stream_journal WHERE session_id=?1",
                    [id],
                )?;
            }
            tx.commit()
        };
        if clear().is_ok() {
            self.shared
                .as_ref()
                .unwrap()
                .streams
                .borrow_mut()
                .remove(&id);
        }
    }
    /// Fold a session's journal into the history, where the desktop app and
    /// older versions read it. False if there is none that continues it.
    pub(in crate::store) fn shared_stream_settle(&self, id: i64) -> Result<bool, String> {
        self.shared_writable()?;
        if self.shared_stream_head(id)?.is_none() {
            return Ok(false);
        }
        let tx = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let data_version = self.shared_data_version()?;
        let Some(head) = self.shared_stream_head(id)? else {
            return Ok(false);
        };
        if let Some(mut tail) = self.shared_take_tail(id, data_version, &[], Some(&head)) {
            if self.shared_splice_tail(id, &mut tail, Some(&head), None)? {
                sql(tx.commit())?;
                self.shared_stream_clear(id, &tail.revision);
                self.shared_queue_agreed(id);
                self.shared_keep_tail(id, tail);
                return Ok(true);
            }
        }
        let original = self.persisted_session_id(id)?;
        let blocks = self.shared_blob_blocks(id, &original)?;
        if !self.shared_stream_included(id, &head) {
            return Ok(false);
        }
        self.shared_store_blocks(id, &blocks)?;
        sql(tx.commit())?;
        // The content is the same, so a view's revision guard stays as it is.
        self.shared_stream_clear(id, &HistoryRevision::of(&blocks));
        Ok(true)
    }
    /// Usage that only the journal has, unless the history was saved since.
    pub(super) fn shared_stream_context(
        &self,
        id: i64,
        saved_at: u64,
    ) -> Result<Option<Usage>, String> {
        Ok(self
            .shared_stream_head(id)?
            .filter(|head| head.updated_at >= saved_at)
            .and_then(|head| head.context))
    }
    /// An explicitly saved reading replaces the journaled one.
    pub(super) fn shared_stream_forget_context(&self, id: i64) -> Result<(), String> {
        if let Some(conn) = self.shared_stream_db()? {
            sql(conn.execute(
                "UPDATE session_stream_heads SET context_json=NULL
                 WHERE session_id=?1 AND context_json IS NOT NULL",
                [id],
            ))?;
        }
        Ok(())
    }
    /// When a journaled session last saved a message, in Unix ms.
    pub(super) fn shared_stream_time(&self, id: i64) -> Result<Option<u64>, String> {
        Ok(self.shared_stream_head(id)?.map(|head| head.updated_at))
    }
    /// Remember, before a conversation is deleted, what else has to go.
    /// Whatever a crash or an error leaves behind is removed later.
    pub(super) fn shared_queue_cleanup(&self, id: i64, original: &str) -> Result<(), String> {
        if let Some(conn) = self.shared_side_table("session_cleanup")? {
            sql(conn.execute(
                "INSERT INTO session_cleanup(session_id,original_id) VALUES(?1,?2)
                 ON CONFLICT(session_id) DO UPDATE SET checked_at=0",
                params![id, original],
            ))?;
        }
        Ok(())
    }
    /// Remove a deleted conversation's journal, queue, side questions and
    /// receipts. `done` if nothing else of it is left.
    pub(in crate::store) fn shared_clean_up(&self, id: i64, done: bool) -> Result<(), String> {
        let shared = self.shared.as_ref().unwrap();
        shared.streams.borrow_mut().remove(&id);
        let ranges = crate::store::session_settings(id);
        if let Some(conn) = self.shared_side_table("session_cleanup")? {
            let tx = sql(Transaction::new_unchecked(
                conn,
                TransactionBehavior::Immediate,
            ))?;
            for table in [
                "session_stream_heads",
                "session_stream_journal",
                "session_stream_conflicts",
                "session_follow_up",
            ] {
                sql(tx.execute(&format!("DELETE FROM {table} WHERE session_id=?1"), [id]))?;
            }
            for (from, before) in &ranges {
                sql(tx.execute(
                    "DELETE FROM settings WHERE key>=?1 AND key<?2",
                    [from, before],
                ))?;
            }
            if done {
                sql(tx.execute("DELETE FROM session_cleanup WHERE session_id=?1", [id]))?;
            }
            sql(tx.commit())?;
        }
        shared.extras.borrow_mut().retain(|key, _| {
            !ranges
                .iter()
                .any(|(from, before)| key >= from && key < before)
        });
        Ok(())
    }
    /// Deleted conversations with something left to remove, as handles. Those
    /// checked after `before` are left alone until later.
    pub(in crate::store) fn shared_pending_cleanup(&self, before: i64) -> Result<Vec<i64>, String> {
        self.shared_writable()?;
        let Some(conn) = self.shared_side_table("session_cleanup")? else {
            return Ok(Vec::new());
        };
        let queued: Vec<(i64, String)> = {
            let mut query = sql(conn.prepare(
                "SELECT session_id,original_id FROM session_cleanup WHERE checked_at<=?1",
            ))?;
            let rows = sql(query.query_map([before], |row| Ok((row.get(0)?, row.get(1)?))))?;
            sql(rows.collect())?
        };
        let mut pending = Vec::new();
        for (id, original) in queued {
            let exists: bool = sql(self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [&original],
                |row| row.get(0),
            ))?;
            if exists {
                // Its deletion never completed.
                sql(conn.execute("DELETE FROM session_cleanup WHERE session_id=?1", [id]))?;
                continue;
            }
            self.shared_clean_up(id, false)?;
            sql(conn.execute(
                "UPDATE session_cleanup SET checked_at=?2 WHERE session_id=?1",
                params![id, now()],
            ))?;
            pending.push(id);
        }
        Ok(pending)
    }
    /// When each journaled session last saved a message, in Unix ms.
    pub(super) fn shared_stream_times(&self) -> Result<HashMap<i64, u64>, String> {
        let Some(conn) = self.shared_stream_db()? else {
            return Ok(HashMap::new());
        };
        let mut query =
            sql(conn.prepare("SELECT session_id,updated_at FROM session_stream_heads"))?;
        let times = sql(query.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
        }))?;
        sql(times.collect())
    }
    /// Whether any journaled block contains one of `needles`.
    pub(in crate::store) fn shared_stream_mentions(
        &self,
        id: i64,
        needles: &[&str],
    ) -> Result<bool, String> {
        let Some(conn) = self.shared_stream_db()? else {
            return Ok(false);
        };
        for needle in needles {
            if sql(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_stream_journal
                 WHERE session_id=?1 AND instr(patch_json,?2)>0)",
                params![id, needle],
                |row| row.get::<_, bool>(0),
            ))? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Store {
    pub(super) fn shared_touch_history(&self, id: i64) {
        let mut epochs = self.shared.as_ref().unwrap().epochs.borrow_mut();
        *epochs.entry(id).or_default() += 1;
    }
    pub(super) fn shared_history_epoch(&self, id: i64) -> u64 {
        let epochs = self.shared.as_ref().unwrap().epochs.borrow();
        epochs.get(&id).copied().unwrap_or_default()
    }
    /// A view was loaded. Another reader of the same store (a phone, a
    /// heartbeat) must not move the revision that a running turn continues.
    pub(super) fn shared_observe(&self, id: i64, revision: HistoryRevision) {
        let shared = self.shared.as_ref().unwrap();
        let mut snapshots = shared.snapshots.borrow_mut();
        if !shared.pins.borrow().contains_key(&id) || !snapshots.contains_key(&id) {
            snapshots.insert(id, revision);
        }
    }
    pub(in crate::store) fn shared_pin_history(&self, id: i64, pin: bool) {
        let mut pins = self.shared.as_ref().unwrap().pins.borrow_mut();
        let held = pins.get(&id).copied().unwrap_or_default();
        let count = if pin {
            held + 1
        } else {
            held.saturating_sub(1)
        };
        if count == 0 {
            pins.remove(&id);
        } else {
            pins.insert(id, count);
        }
    }
    /// Whether a save of these rows can skip decoding the history.
    pub(in crate::store) fn shared_tail_serves(
        &self,
        id: i64,
        patches: &[(usize, &[Row])],
    ) -> Result<bool, String> {
        let head = self.shared_stream_head(id)?;
        Ok(self.shared_tail_fits(id, self.shared_data_version()?, patches, head.as_ref()))
    }
    /// None for an indexed history, whose save compares stored sequences.
    pub(in crate::store) fn shared_history_ticket(
        &self,
        id: i64,
    ) -> Result<Option<HistoryTicket>, String> {
        let original = self.persisted_session_id(id)?;
        if self.shared_window(id, &original)?.is_some() {
            return Ok(None);
        }
        let expected = self.shared_history_token(id).map(|token| token.0);
        Ok(Some(HistoryTicket {
            id,
            expected,
            data_version: self.shared_data_version()?,
            epoch: self.shared_history_epoch(id),
            journal: self.shared_stream_head(id)?.map(|head| head.tip),
        }))
    }
    /// Everything a full save has to compute, on any connection.
    pub(in crate::store) fn shared_prepare_history(
        &self,
        ticket: &HistoryTicket,
        patches: &[(usize, &[Row])],
        message_id: Option<&str>,
    ) -> Result<PreparedHistory, String> {
        let id = ticket.id;
        let original = self.persisted_session_id(id)?;
        let current = self.shared_blob_blocks(id, &original)?;
        if ticket.expected.is_some_and(|old| !old.matches(&current)) {
            return Err("This conversation changed in another window. Reopen it before saving; its data was preserved.".into());
        }
        let included = self
            .shared
            .as_ref()
            .unwrap()
            .streams
            .borrow()
            .get(&id)
            .cloned();
        let blocks::Merged {
            blocks: mut next,
            prefix,
            prefix_rows,
        } = blocks::merge_patches(current, patches)?;
        if let Some(message) = message_id {
            accept_message(&mut next, message);
        }
        let encoded = encode(&next)?;
        let user = next.iter().any(is_user);
        let draft = next.iter().any(is_draft);
        let (revision, tail) = if settled(patches, message_id) {
            Tail::new(
                ticket.data_version,
                next,
                prefix,
                prefix_rows,
                encoded.len(),
            )?
        } else {
            (HistoryRevision::of(&next), None)
        };
        Ok(PreparedHistory {
            ticket: ticket.clone(),
            included,
            message: message_id.map(str::to_owned),
            written: patches.iter().any(|(_, rows)| !rows.is_empty()),
            encoded,
            user,
            draft,
            revision,
            tail,
        })
    }
    /// Store a prepared history if nothing changed since its ticket, under a
    /// write lock that only lasts for the update. False wrote nothing.
    pub(in crate::store) fn shared_commit_history(
        &self,
        prepared: PreparedHistory,
        context: Option<&Usage>,
    ) -> Result<bool, String> {
        self.shared_writable()?;
        let id = prepared.ticket.id;
        let tx = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let journal = self.shared_stream_head(id)?.map(|head| head.tip);
        if self.shared_data_version()? != prepared.ticket.data_version
            || self.shared_history_epoch(id) != prepared.ticket.epoch
            || journal != prepared.ticket.journal
        {
            return Ok(false);
        }
        let shared = self.shared.as_ref().unwrap();
        match prepared.included {
            Some(tip) => shared.streams.borrow_mut().insert(id, tip),
            None => shared.streams.borrow_mut().remove(&id),
        };
        let (mut fields, queue) =
            self.shared_save_fields(id, prepared.message.as_deref(), prepared.written, context)?;
        self.shared_stream_replace(id, || prepared.revision, &mut fields)?;
        fields.push(("blocks_json", Value::String(prepared.encoded)));
        fields.push(("has_user_message", json!(prepared.user)));
        fields.push(("is_draft", json!(prepared.draft)));
        self.shared_patch(id, &fields)?;
        sql(tx.commit())?;
        if let Some((old, queue)) = queue {
            self.shared_queue_accepted(id, &old, queue);
        }
        self.shared_history_saved(id, prepared.revision);
        if let Some(tail) = prepared.tail {
            self.shared_keep_tail(id, tail);
        }
        Ok(true)
    }
    /// Add receipts to prompts that the remembered tail still holds. False
    /// wrote nothing: an earlier turn needs the whole history.
    pub(super) fn shared_save_tail_turns(
        &self,
        id: i64,
        turns: &HashMap<usize, crate::agent::TurnInfo>,
    ) -> Result<bool, String> {
        let tx = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let data_version = self.shared_data_version()?;
        let head = self.shared_stream_head(id)?;
        if !self.shared_tail_fits(id, data_version, &[], head.as_ref()) {
            return Ok(false);
        }
        let shared = self.shared.as_ref().unwrap();
        // A turn's key follows its prompt's last row.
        if shared
            .tails
            .borrow()
            .get(&id)
            .is_none_or(|tail| turns.keys().any(|&turn| turn <= tail.rows))
        {
            return Ok(false);
        }
        let (provider, model) = self.shared_provider_model(id)?;
        let Some(mut tail) = shared.tails.borrow_mut().remove(&id) else {
            return Ok(false);
        };
        let offset = tail.rows;
        if apply_turns(&mut tail.blocks, offset, turns, &provider, &model)? {
            if !self.shared_splice_tail(id, &mut tail, head.as_ref(), None)? {
                return Ok(false);
            }
            sql(tx.commit())?;
            self.shared_history_saved(id, tail.revision);
        }
        self.shared_keep_tail(id, tail);
        Ok(true)
    }
}

/// The state of a conversation that a save was prepared from. It names the
/// revision that the saving view itself had, whatever is loaded meanwhile.
#[derive(Clone)]
pub struct HistoryTicket {
    id: i64,
    expected: Option<HistoryRevision>,
    data_version: i64,
    epoch: u64,
    journal: Option<String>,
}

/// A complete save that only needs to be stored.
pub struct PreparedHistory {
    ticket: HistoryTicket,
    /// The journal (by tip) that the history below includes.
    included: Option<String>,
    message: Option<String>,
    written: bool,
    encoded: String,
    user: bool,
    draft: bool,
    revision: HistoryRevision,
    tail: Option<Tail>,
}

/// Record a delivered message on its prompt; a draft of it is gone.
pub(super) fn accept_message(blocks: &mut Vec<Value>, message: &str) {
    if let Some(prompt) = blocks
        .iter_mut()
        .rev()
        .find(|b| b["role"] == "user" && b["draft"] != true)
    {
        prompt["appRequestId"] = json!(message);
    }
    blocks.retain(|b| !(b["draft"] == true && b["id"].as_str() == Some(message)));
}

/// An accepted message can also change or remove earlier blocks, and a leading
/// attachment list adds a row to the last block before the first patch.
pub(super) fn settled(patches: &[(usize, &[Row])], message_id: Option<&str>) -> bool {
    message_id.is_none()
        && patches.iter().all(|(_, rows)| {
            rows.first()
                .is_some_and(|row| row.role != crate::transcript::attachments::ROLE)
        })
}

fn now() -> i64 {
    crate::time::now_ms().min(i64::MAX as u64) as i64
}

fn head_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Head> {
    Ok(Head {
        base: row.get(0)?,
        tip: row.get(1)?,
        folded: row.get(2)?,
        context: row
            .get::<_, Option<String>>(3)?
            .and_then(|raw| parse(&raw).ok()),
        updated_at: row.get::<_, i64>(4)?.max(0) as u64,
    })
}

/// Commit changed blocks together with the revisions they lead `from` and `to`.
fn write_journal(
    conn: &Connection,
    id: i64,
    started: bool,
    (from, to): (&HistoryRevision, &HistoryRevision),
    changed: &[(i64, String)],
    context: Option<&Usage>,
) -> Result<(), String> {
    let context = context.map(encode).transpose()?;
    let tx = sql(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    ))?;
    if started {
        let moved = sql(tx.execute(
            "UPDATE session_stream_heads SET tip_hash=?2,folded_hash=NULL,
             context_json=coalesce(?3,context_json),updated_at=?4
             WHERE session_id=?1 AND tip_hash=?5",
            params![id, to.hex(), context, now(), from.hex()],
        ))?;
        if moved != 1 {
            return Err("The stream journal changed in another window".into());
        }
    } else {
        sql(tx.execute(
            "DELETE FROM session_stream_journal WHERE session_id=?1",
            [id],
        ))?;
        sql(tx.execute(
            "INSERT INTO session_stream_heads(session_id,base_hash,tip_hash,context_json,updated_at)
             VALUES(?1,?2,?3,?4,?5)",
            params![id, from.hex(), to.hex(), context, now()],
        ))?;
    }
    {
        let mut save = sql(tx.prepare(
            "INSERT INTO session_stream_journal(session_id,seq,patch_json) VALUES(?1,?2,?3)
             ON CONFLICT(session_id,seq) DO UPDATE SET patch_json=excluded.patch_json",
        ))?;
        for (seq, block) in changed {
            sql(save.execute(params![id, seq, block]))?;
        }
    }
    sql(tx.commit())
}
