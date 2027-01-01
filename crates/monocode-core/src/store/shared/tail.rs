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
            }),
        ))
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
    /// The remembered tail, if it still ends the stored history and holds every
    /// block these patches can change. It is taken, so a failed save forgets it.
    fn shared_take_tail(
        &self,
        id: i64,
        data_version: i64,
        patches: &[(usize, &[Row])],
    ) -> Option<Tail> {
        let shared = self.shared.as_ref().unwrap();
        let tail = shared.tails.borrow_mut().remove(&id)?;
        let &(start, rows) = patches.first()?;
        if !patches
            .windows(2)
            .all(|pair| pair[0].0.saturating_add(pair[0].1.len()) <= pair[1].0)
        {
            return None;
        }
        // A continued first row belongs to the block before it.
        let first = rows.first()?.first;
        let inside = start > tail.rows || (start == tail.rows && first);
        let known = shared.snapshots.borrow().get(&id).copied();
        if inside && tail.data_version == data_version && known == Some(tail.revision) {
            Some(tail)
        } else {
            None
        }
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
        let Some(mut tail) = self.shared_take_tail(id, data_version, patches) else {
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
        let text = encode(&tail.blocks)?;
        let text = &text[1..];
        let mut digest = tail.digest.clone();
        for block in &tail.blocks {
            HistoryRevision::push(&mut digest, block);
        }
        tail.revision = HistoryRevision::finish(digest, tail.count + tail.blocks.len());
        let columns = &self.shared.as_ref().unwrap().columns;
        let persisted = self.persisted_session_id(id)?;
        let now = crate::time::now_ms().min(i64::MAX as u64) as i64;
        let has_user = tail.user || tail.blocks.iter().any(is_user);
        let has_draft = tail.draft || tail.blocks.iter().any(is_draft);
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
        // Bytes, not characters: the prefix ends on an ASCII "[" or ",".
        let changed = sql(self.conn.execute(
            &format!("UPDATE sessions SET {sql_set} WHERE id=?1 AND octet_length(blocks_json)=?5"),
            rusqlite::params_from_iter(values),
        ))?;
        if changed != 1 {
            return Ok(None);
        }
        tail.stored = tail.bytes + text.len();
        tail.settle(merged.prefix)?;
        Ok(Some(tail))
    }
}
