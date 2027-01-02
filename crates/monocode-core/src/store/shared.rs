//! A view adapter over the desktop schema: no imported sessions, replacement IDs,
//! persistent native_* tables, or history conversion on open.
mod accounts;
pub(super) mod blocks;
mod edit;
mod settings;
mod tail;
#[cfg(test)]
mod tests;
mod window;
pub use tail::{HistoryTicket, PreparedHistory};
pub use window::{HistoryPage, PAGE_TURNS};

use super::{Reminder, Session, Store};
use crate::{
    agent::Settings,
    context::Usage,
    transcript::{Row, Transcript},
};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

pub(super) struct Shared {
    columns: HashSet<String>,
    ids: RefCell<HashMap<i64, String>>,
    extras: RefCell<BTreeMap<String, String>>,
    extras_db: Option<Connection>,
    snapshots: RefCell<HashMap<i64, HistoryRevision>>,
    /// The first block sequence of each indexed Mono's row numbering.
    windows: window::Windows,
    /// The message queue each view was loaded or saved with.
    queues: RefCell<HashMap<i64, String>>,
    /// The revision of the queue and draft that each view was loaded or saved
    /// with, and the last one that this store itself saved.
    follow_ups: RefCell<HashMap<i64, SeenFollowUps>>,
    /// See `shared_checked_draft`.
    drafts: RefCell<HashMap<i64, CheckedDraft>>,
    /// Where recently streamed histories end; see `tail`.
    tails: RefCell<HashMap<i64, tail::Tail>>,
    tail_clock: Cell<u64>,
    /// The stream journals (by tip) that the last read or save of each
    /// history included; see `tail`.
    streams: RefCell<HashMap<i64, String>>,
    /// Counts this store's own history writes, which `data_version` ignores.
    epochs: RefCell<HashMap<i64, u64>>,
    /// Conversations with a turn in progress; see `Store::pin_history`.
    pins: RefCell<HashMap<i64, usize>>,
    account_source: RefCell<Option<crate::accounts::Book>>,
    preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    read_only: bool,
}

impl Shared {
    pub(super) fn recover_after_poison(&self) -> Result<(), String> {
        let mut tails = self
            .tails
            .try_borrow_mut()
            .map_err(|_| "Shared store tail cache is still borrowed".to_string())?;
        let mut streams = self
            .streams
            .try_borrow_mut()
            .map_err(|_| "Shared store stream cache is still borrowed".to_string())?;
        let _snapshots = self
            .snapshots
            .try_borrow_mut()
            .map_err(|_| "Shared store snapshot cache is still borrowed".to_string())?;
        let _queues = self
            .queues
            .try_borrow_mut()
            .map_err(|_| "Shared store queue cache is still borrowed".to_string())?;
        let mut account_source = self
            .account_source
            .try_borrow_mut()
            .map_err(|_| "Shared store account cache is still borrowed".to_string())?;
        let mut extras = self
            .extras
            .try_borrow_mut()
            .map_err(|_| "Shared store settings cache is still borrowed".to_string())?;
        let _ids = self
            .ids
            .try_borrow_mut()
            .map_err(|_| "Shared store session ID map is still borrowed".to_string())?;
        if let Some(conn) = &self.extras_db {
            super::recover_connection(conn, "SELECT EXISTS(SELECT 1 FROM settings)")?;
        }
        if let Some(conn) = self.extras_db.as_ref().filter(|_| !self.read_only) {
            *extras = settings::load(conn)?;
        }
        // Discard splice offsets but keep revision and queue guards. A pending
        // write must still reject changes committed by another window.
        tails.clear();
        streams.clear();
        *account_source = None;
        Ok(())
    }
}

/// See `ReadPool`.
pub(super) struct ReaderContext {
    preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    windows: window::Windows,
}

/// The saved state of a conversation that a view was loaded from. Saving that
/// view is refused once another window has changed the conversation since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryToken(HistoryRevision);

/// A revision guard, rather than another owned copy of every rich source block.
/// Keep this small guard even when a view releases its history: pending writes
/// must still refuse a source edit made by another window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HistoryRevision([u8; 32]);
impl HistoryRevision {
    fn of(blocks: &[Value]) -> Self {
        let mut hash = Self::start();
        for block in blocks {
            Self::push(&mut hash, block);
        }
        Self::finish(hash, blocks.len())
    }
    fn start() -> Sha256 {
        Sha256::new()
    }
    /// The count comes last, so a history can grow from a saved hash state.
    fn finish(mut hash: Sha256, len: usize) -> Self {
        hash.update((len as u64).to_le_bytes());
        Self(hash.finalize().into())
    }
    fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
    fn push(hash: &mut Sha256, block: &Value) {
        fn size(hash: &mut Sha256, len: usize) {
            hash.update((len as u64).to_le_bytes());
        }
        fn value(hash: &mut Sha256, item: &Value) {
            match item {
                Value::Null => hash.update([0]),
                Value::Bool(boolean) => hash.update([1, u8::from(*boolean)]),
                Value::Number(number) => {
                    hash.update([2]);
                    // serde_json treats floating negative zero as equal to
                    // positive zero, while retaining its distinction from an integer.
                    let number = if number.is_f64() && number.as_f64() == Some(0.0) {
                        "0.0".into()
                    } else {
                        number.to_string()
                    };
                    size(hash, number.len());
                    hash.update(number.as_bytes());
                }
                Value::String(text) => {
                    hash.update([3]);
                    size(hash, text.len());
                    hash.update(text.as_bytes());
                }
                Value::Array(values) => {
                    hash.update([4]);
                    size(hash, values.len());
                    for item in values {
                        value(hash, item);
                    }
                }
                Value::Object(fields) => {
                    hash.update([5]);
                    size(hash, fields.len());
                    // Be canonical even if another crate enables preserve_order.
                    let mut fields: Vec<_> = fields.iter().collect();
                    fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
                    for (key, item) in fields {
                        size(hash, key.len());
                        hash.update(key.as_bytes());
                        value(hash, item);
                    }
                }
            }
        }
        value(hash, block);
    }
    fn matches(&self, blocks: &[Value]) -> bool {
        *self == Self::of(blocks)
    }
}

fn sql<T>(result: rusqlite::Result<T>) -> Result<T, String> {
    result.map_err(|e| e.to_string())
}
// Parse directly from SQLite's current row; never retain that borrow across
// a step. In a blob-backed session this avoids copying the entire JSON string.
fn parse_column<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> Result<T, String> {
    let raw = sql(row.get_ref(index))?
        .as_str()
        .map_err(|e| e.to_string())?;
    parse(raw)
}
fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, String> {
    serde_json::from_str(raw).map_err(|e| e.to_string())
}
/// Decode a stored history one block at a time, releasing each before the next,
/// so that a long one never exists as a whole JSON tree. A false return stops
/// there. Blocks are visited before the text after them is validated: discard
/// what they produced if this fails.
fn visit_history(
    raw: &str,
    visit: impl FnMut(Value) -> Result<bool, String>,
) -> Result<(), String> {
    struct Blocks<'s, F> {
        visit: F,
        stopped: &'s mut Option<Result<(), String>>,
    }
    impl<'de, F: FnMut(Value) -> Result<bool, String>> serde::de::Visitor<'de> for Blocks<'_, F> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of conversation blocks")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
            while let Some(block) = seq.next_element::<Value>()? {
                *self.stopped = match (self.visit)(block) {
                    Ok(true) => continue,
                    Ok(false) => Some(Ok(())),
                    Err(error) => Some(Err(error)),
                };
                return Err(serde::de::Error::custom("stopped"));
            }
            Ok(())
        }
    }
    let mut stopped = None;
    let mut source = serde_json::Deserializer::from_str(raw);
    let read = serde::Deserializer::deserialize_seq(
        &mut source,
        Blocks {
            visit,
            stopped: &mut stopped,
        },
    );
    if let Some(stopped) = stopped {
        return stopped;
    }
    read.and_then(|()| source.end()).map_err(|e| e.to_string())
}
/// Words a stored history must contain, whatever its blocks project to, before
/// a search can match it. Decoding every history to find that out is what made
/// each keystroke read the whole database as JSON.
///
/// A search also sees derived text: a tool's caption, its arguments written
/// out again. Those rearrange stored words, so only whole words are required,
/// and none that a caption may add or that JSON may spell differently.
///
/// Only the start of the longest words is looked for, so that the look costs a
/// small multiple of the text's length, whatever the text repeats.
struct Required(Vec<String>);
impl Required {
    const WORDS: usize = 8;
    const WORD_BYTES: usize = 32;
    /// Letters compared in one text before it is decoded after all.
    const BUDGET: usize = 1 << 26;
    /// How far to read before looking whether the search was cancelled.
    const STRIDE: usize = 64 * 1024;
    /// Every English word a caption can add, from `tool::presentation`,
    /// `tool::tasks` and `blocks::tool`.
    const CAPTIONS: &'static str = "tasks task agent subagent complete of tool grep bash \
        read write edit find list search run files path query startline command \
        compacting compacted context compaction failed cancelled transferring transferred \
        transfer from the previous model planning planned checking checked drawing drew a chart \
        remembering remembered that memory starting started session messaging messaged sessions \
        updating updated writing wrote document reading documents note notes habits running ran \
        habit instructions models preparing prepared card organizing organized project using used \
        app earlier output omitted custom type text null true false";
    fn by(query: &str) -> Self {
        let query = query.to_lowercase();
        let mut words: Vec<&str> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| {
                // Letter case outside ASCII depends on context; numbers may
                // be written out in another form.
                let plain = word.chars().all(|c| {
                    c.is_ascii() || (c.to_lowercase().eq([c]) && c.to_uppercase().eq([c]))
                });
                let number = word.bytes().all(|b| b.is_ascii_digit() || b == b'e');
                plain && !number && !Self::CAPTIONS.contains(word)
            })
            .collect();
        words.sort_by_key(|word| std::cmp::Reverse(word.len()));
        words.dedup();
        words.truncate(Self::WORDS);
        let start = |word: &str| {
            let mut end = word.len().min(Self::WORD_BYTES);
            while !word.is_char_boundary(end) {
                end -= 1;
            }
            word[..end].to_owned()
        };
        Self(words.into_iter().map(start).collect())
    }
    /// False only if no message in this JSON text can match. A text that would
    /// take too long to tell may match, and so may any once the search is
    /// cancelled: whoever decodes it notices that at the first message.
    fn met_by(&self, raw: &str, cancel: &std::sync::atomic::AtomicBool) -> bool {
        let mut left = Self::BUDGET;
        self.0.iter().all(|word| {
            Self::mentions(raw.as_bytes(), word.as_bytes(), &mut left, cancel).unwrap_or(true)
                || Self::hides(raw, word)
        })
    }
    /// None if it gave up, after `left` comparisons or when cancelled.
    fn mentions(
        raw: &[u8],
        word: &[u8],
        left: &mut usize,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<bool> {
        let Some((&first, rest)) = word.split_first() else {
            return Some(true);
        };
        let upper = first.to_ascii_uppercase();
        for (stride, bytes) in raw.chunks(Self::STRIDE).enumerate() {
            if *left == 0 || cancel.load(std::sync::atomic::Ordering::Acquire) {
                return None;
            }
            let from = stride * Self::STRIDE;
            let found = bytes.iter().enumerate().any(|(at, &byte)| {
                (byte == first || byte == upper)
                    && Self::continues(&raw[from + at + 1..], rest, left)
            });
            if found {
                return Some(true);
            }
        }
        Some(false)
    }
    /// Shell captions drop quotes and escapes: `a"b"` is shown as `ab`.
    fn continues(mut raw: &[u8], word: &[u8], left: &mut usize) -> bool {
        for &want in word {
            loop {
                let Some((&byte, rest)) = raw.split_first() else {
                    return false;
                };
                *left = left.saturating_sub(1);
                if byte.to_ascii_lowercase() == want {
                    raw = rest;
                    break;
                }
                match byte {
                    b'"' | b'\'' => raw = rest,
                    b'\\' => {
                        let run = raw.iter().take_while(|byte| **byte == b'\\').count();
                        raw = &raw[run..];
                        *left = left.saturating_sub(run);
                        // An escaped line end, which joins two lines.
                        if run > 1 && raw.first() == Some(&b'n') {
                            raw = &raw[1..];
                        }
                    }
                    _ => return false,
                }
            }
        }
        true
    }
    /// Whether letters are written in a way `mentions` does not read.
    fn hides(raw: &str, word: &str) -> bool {
        let ascii = word.is_ascii();
        if ascii
            && ((word.contains('k') && raw.contains('\u{212a}'))
                || (word.contains('i') && raw.contains('\u{130}')))
        {
            return true;
        }
        raw.match_indices("\\u").any(|(at, _)| {
            let Some(code) = raw
                .get(at + 2..at + 6)
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            else {
                return false;
            };
            match char::from_u32(code) {
                Some(c) if ascii => c.is_ascii_alphanumeric() || matches!(code, 0x130 | 0x212a),
                Some(c) => c.is_alphanumeric(),
                None => !ascii,
            }
        })
    }
}
/// Desktop app CLI requests name children `app-<caller>-<request>`.
/// Both parts can contain hyphens, so the longest existing caller wins.
fn started_caller<'a>(id: &'a str, ids: &HashSet<String>) -> Option<&'a str> {
    let rest = id.strip_prefix("app-")?;
    rest.match_indices('-')
        .rev()
        .map(|(index, _)| &rest[..index])
        .find(|candidate| ids.contains(*candidate))
}
pub(super) fn encode<T: serde::Serialize + ?Sized>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}
pub(crate) fn handle(id: &str) -> i64 {
    let bytes = Sha256::digest(id.as_bytes());
    (i64::from_le_bytes(bytes[..8].try_into().unwrap()) & ((1_i64 << 53) - 1)).max(1)
}
pub(super) fn has_table(conn: &Connection, table: &str) -> Result<bool, String> {
    sql(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |r| r.get(0),
    ))
}
/// Nothing happens in a database that was created without incremental
/// vacuuming: only a full rewrite could change that, and it can take minutes.
fn free_pages(conn: &Connection, pages: u32) -> Result<u32, String> {
    let pragma = |name: &str| -> Result<u32, String> {
        sql(conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0)))
    };
    const INCREMENTAL: u32 = 2;
    if pages == 0 || pragma("auto_vacuum")? != INCREMENTAL {
        return Ok(0);
    }
    let before = pragma("freelist_count")?;
    if before == 0 {
        return Ok(0);
    }
    {
        // Every step frees one page.
        let mut query = sql(conn.prepare(&format!("PRAGMA incremental_vacuum({pages})")))?;
        let mut steps = sql(query.query([]))?;
        while sql(steps.next())?.is_some() {}
    }
    Ok(before.saturating_sub(pragma("freelist_count")?))
}
/// Clock slack between a prompt's send time and its run's start.
const START_SLACK_MS: u64 = 1_000;
/// A prompt's run start. No run starts before its prompt was sent: an earlier
/// start was copied from another turn and marks a steer, not a new turn.
fn turn_start(block: &Value) -> Option<u64> {
    block["startedAt"].as_u64().filter(|at| {
        block["sentAt"]
            .as_u64()
            .is_none_or(|sent| at.saturating_add(START_SLACK_MS) >= sent)
    })
}
/// Turn keys are row offsets, including invisible document/card metadata rows.
/// Never substitute the session's current model for missing historical provenance.
#[derive(Default)]
struct Turns {
    turns: HashMap<usize, crate::agent::TurnInfo>,
    offset: usize,
    root_turn: Option<usize>,
}
impl Turns {
    /// Blocks come in order, from the first one whose rows are numbered.
    fn push(&mut self, block: &Value) -> Result<(), String> {
        let rows = blocks::project(std::slice::from_ref(block))?;
        if let Some(prompt) = rows.iter().rposition(Row::is_prompt) {
            let model = &block["turnModel"];
            let duration = block["durationMs"].as_u64();
            let started_at = turn_start(block);
            let turn = self.offset + prompt + 1;
            if started_at.is_some() {
                self.root_turn = Some(turn);
            }
            let joined_turn =
                (block["role"] == "user" && block["sentAt"].is_number() && started_at.is_none())
                    .then_some(self.root_turn)
                    .flatten();
            let metrics = block
                .get("turnMetrics")
                .filter(|value| value.is_object())
                .and_then(|value| serde_json::from_value(value.clone()).ok());
            if model.is_object()
                || duration.is_some()
                || started_at.is_some()
                || metrics.is_some()
                || block["providerTurnId"].is_string()
                || joined_turn.is_some()
            {
                self.turns.insert(
                    turn,
                    crate::agent::TurnInfo {
                        joined_turn,
                        provider_turn_id: block["providerTurnId"].as_str().map(str::to_owned),
                        provider: model["harness"].as_str().unwrap_or("").into(),
                        model: model["name"].as_str().unwrap_or("").into(),
                        model_id: model["id"].as_str().map(str::to_owned),
                        duration_ms: duration.unwrap_or(0),
                        duration_known: duration.is_some(),
                        started_at,
                        completed_at: started_at
                            .and_then(|at| at.checked_add(duration.unwrap_or(0))),
                        metrics,
                        stopped: block["nativeStopped"] == true,
                    },
                );
            }
        }
        self.offset += rows.len();
        Ok(())
    }
}
pub(super) fn project_turns(
    blocks: &[Value],
) -> Result<HashMap<usize, crate::agent::TurnInfo>, String> {
    let mut turns = Turns::default();
    for block in blocks {
        turns.push(block)?;
    }
    Ok(turns.turns)
}

/// Add turn receipts to the prompts they belong to. `offset` is the display
/// row where `blocks` begin. Returns whether anything was missing.
fn apply_turns(
    blocks: &mut [Value],
    mut offset: usize,
    turns: &HashMap<usize, crate::agent::TurnInfo>,
    session_provider: &str,
    session_model: &str,
) -> Result<bool, String> {
    let mut changed = false;
    for block in blocks {
        let rows = blocks::project(std::slice::from_ref(block))?;
        let turn = rows
            .iter()
            .rposition(Row::is_prompt)
            .map(|prompt| offset + prompt + 1);
        offset += rows.len();
        let Some(info) = turn.and_then(|turn| turns.get(&turn)) else {
            continue;
        };
        let mut fields = Vec::new();
        if !info.provider.is_empty() && (!info.model.is_empty() || info.model_id.is_some()) {
            let mut model = json!({"harness":info.provider});
            if !info.model.is_empty() {
                model["name"] = json!(info.model);
            }
            if let Some(id) = &info.model_id {
                model["id"] = json!(if info.provider == session_provider
                    && super::monocode_import::native_model(session_model, session_provider)
                        .as_ref()
                        == Some(id)
                {
                    session_model.to_owned()
                } else if id.starts_with(&format!("{}:", info.provider)) {
                    id.clone()
                } else {
                    format!("{}:{id}", info.provider)
                });
            }
            fields.push(("turnModel", model));
        }
        if info.has_duration() {
            fields.push(("durationMs", json!(info.duration_ms)));
        }
        if let Some(id) = &info.provider_turn_id {
            fields.push(("providerTurnId", json!(id)));
        }
        // Native stops leave no transcript block, unlike Tauri's "Stopped"
        // notice, so the receipt carries them for completion reports.
        if info.stopped {
            fields.push(("nativeStopped", json!(true)));
        }
        if let Some(at) = info.started_at {
            // A native root prompt is written with its send time before
            // its turn receipt arrives; the desktop schema calls it startedAt.
            // A message sent after that start is a steer, never its root.
            if block["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("gpui-"))
                && block["startedAt"].is_null()
                && block["sentAt"]
                    .as_u64()
                    .is_none_or(|sent| at.saturating_add(START_SLACK_MS) >= sent)
            {
                block["startedAt"] = json!(at);
                if block["sentAt"].as_u64() == Some(at) {
                    block.as_object_mut().unwrap().remove("sentAt");
                }
                changed = true;
            }
        }
        if let Some(metrics) = info.metrics.filter(|metrics| metrics.reported()) {
            fields.push(("turnMetrics", json!({"inputTokens":metrics.input_tokens,
                    "outputTokens":metrics.output_tokens,"cacheReadTokens":metrics.cache_read_tokens,
                    "cacheWriteTokens":metrics.cache_write_tokens,"cacheHitPercent":metrics.cache_hit_percent})));
        }
        for (key, value) in fields {
            if block[key].is_null() {
                block[key] = value;
                changed = true;
            } else if key == "turnModel" {
                if let (Some(saved), Some(incoming)) =
                    (block[key].as_object_mut(), value.as_object())
                {
                    for (name, value) in incoming {
                        if !saved.contains_key(name) {
                            saved.insert(name.clone(), value.clone());
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    Ok(changed)
}

/// The names that providers give a model's effort, as the desktop stores them.
const EFFORT_CONTROLS: [&str; 5] = [
    "effort",
    "reasoning",
    "reasoningEffort",
    "reasoning_effort",
    "variant",
];
/// The other controls that change what a request asks for and costs.
const CONTROLS: [&str; 4] = ["serviceTier", "service_tier", "thinking", "context"];

/// The columns of the desktop's covering index, in its order.
const COVER_COLUMNS: [&str; 19] = [
    "cwd",
    "has_user_message",
    "updated_at",
    "id",
    "harness",
    "model",
    "runtime_mode",
    "title",
    "provider_session_id",
    "created_at",
    "branch",
    "archived",
    "pinned",
    "linked_work_item_json",
    "worktree_cwd",
    "worktree_removed",
    "is_draft",
    "automation_id",
    "sidebar_hidden",
];
/// Listing sessions without this index walks every history's overflow pages.
/// The desktop app restores the same index on each open; databases created by
/// a native build before it was part of the schema lack it. No row or column
/// changes. A database of an older shape, or a busy one, is left as it is.
fn ensure_cover_index(conn: &Connection, columns: &HashSet<String>) {
    if COVER_COLUMNS.iter().any(|name| !columns.contains(*name)) {
        return;
    }
    let exists = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='sessions_cwd_cover_idx')",
        [],
        |r| r.get::<_, bool>(0),
    );
    if exists != Ok(false) {
        return;
    }
    let list = COVER_COLUMNS
        .join(",")
        .replace("updated_at", "updated_at DESC");
    // Never hold up launch behind another window's write.
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
    let _ = conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS sessions_cwd_cover_idx ON sessions({list});"
    ));
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
}

impl Store {
    /// Open the same sessions, notes and reminders as the desktop app. Only a
    /// brand-new file gets a schema; existing data is not migrated, and only the
    /// desktop's own covering index is restored when it is missing.
    pub fn open_monocode(path: &Path) -> Result<Self, String> {
        Self::open_shared(path, false, None)
    }
    pub fn read_monocode(path: &Path) -> Result<Self, String> {
        Self::open_shared(path, true, None)
    }
    #[cfg(test)]
    pub(crate) fn read_monocode_with_preferences_for_test(
        path: &Path,
        preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    ) -> Result<Self, String> {
        Self::open_shared(path, true, Some(preferences))
    }
    #[cfg(test)]
    pub(crate) fn open_monocode_with_preferences_for_test(
        path: &Path,
        preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    ) -> Result<Self, String> {
        Self::open_shared(path, false, Some(preferences))
    }
    fn open_shared(
        path: &Path,
        read_only: bool,
        preferences: Option<std::sync::Arc<crate::desktop_preferences::DesktopPreferences>>,
    ) -> Result<Self, String> {
        let memory = path == Path::new(":memory:");
        let exists = !memory && path.exists();
        if !read_only && !exists {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let flags = if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
        let conn = sql(Connection::open_with_flags(path, flags))?;
        sql(conn.busy_timeout(std::time::Duration::from_secs(5)))?;
        sql(conn.execute_batch("PRAGMA foreign_keys=ON;"))?;
        if !exists && !read_only {
            // Only an empty file can take this on without rewriting it all.
            sql(conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; PRAGMA journal_mode=WAL;"))?;
            let tx = sql(conn.unchecked_transaction())?;
            sql(tx.execute_batch(include_str!("shared_schema.sql")))?;
            sql(tx.commit())?;
        }
        let columns = sql(sql(conn.prepare("PRAGMA table_info(sessions)"))?
            .query_map([], |r| r.get::<_, String>(1)))?
        .collect::<rusqlite::Result<HashSet<_>>>()
        .map_err(|e| e.to_string())?;
        for required in [
            "id",
            "cwd",
            "harness",
            "model",
            "model_settings",
            "runtime_mode",
            "title",
            "provider_session_id",
            "blocks_json",
            "created_at",
            "updated_at",
        ] {
            if !columns.contains(required) {
                return Err(format!(
                    "Unsupported Monocode database: missing sessions.{required}. No schema changes were made."
                ));
            }
        }
        if exists && !read_only {
            ensure_cover_index(&conn, &columns);
        }
        if !read_only {
            // A saved turn leaves the sidecar's journal once it is in here. A
            // power cut must not keep that removal and lose this commit, so
            // both files wait for the disk.
            sql(conn.execute_batch("PRAGMA synchronous=FULL;"))?;
        }
        let (extras, extras_db) = settings::open(path, read_only)?;
        let store = Self {
            conn,
            path: path.into(),
            shared: Some(Shared {
                columns,
                ids: RefCell::new(HashMap::new()),
                extras: RefCell::new(extras),
                extras_db,
                snapshots: RefCell::new(HashMap::new()),
                windows: window::Windows::default(),
                queues: RefCell::new(HashMap::new()),
                follow_ups: RefCell::new(HashMap::new()),
                drafts: RefCell::new(HashMap::new()),
                tails: RefCell::new(HashMap::new()),
                tail_clock: Cell::new(0),
                streams: RefCell::new(HashMap::new()),
                epochs: RefCell::new(HashMap::new()),
                pins: RefCell::new(HashMap::new()),
                account_source: RefCell::new(None),
                preferences: preferences.unwrap_or_else(|| {
                    std::sync::Arc::new(
                        path.parent()
                            .filter(|_| !memory)
                            .map(crate::desktop_preferences::DesktopPreferences::load)
                            .unwrap_or_default(),
                    )
                }),
                read_only,
            }),
            readers: Default::default(),
        };
        // Register only identities here. No blocks_json is read at startup.
        let mut query = sql(store.conn.prepare("SELECT id FROM sessions"))?;
        for id in sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            store.shared_register(&sql(id)?)?;
        }
        drop(query);
        Ok(store)
    }
    /// What a pooled reader shares with the store it reads beside.
    pub(super) fn shared_reader_context(&self) -> Option<ReaderContext> {
        self.shared.as_ref().map(|shared| ReaderContext {
            preferences: shared.preferences.clone(),
            windows: shared.windows.clone(),
        })
    }
    pub(super) fn open_shared_reader(path: &Path, context: &ReaderContext) -> Result<Self, String> {
        let mut store = Self::open_shared(path, true, Some(context.preferences.clone()))?;
        if let Some(shared) = store.shared.as_mut() {
            shared.windows = context.windows.clone();
        }
        Ok(store)
    }
    /// The desktop ID behind a handle. A reader can outlive the list it
    /// registered when it opened, so an unknown handle reads that list again.
    fn shared_original(&self, id: i64) -> Result<Option<String>, String> {
        let shared = self.shared.as_ref().unwrap();
        let known = shared.ids.borrow().get(&id).cloned();
        if known.is_some() || !shared.read_only {
            return Ok(known);
        }
        let mut query = sql(self.conn.prepare("SELECT id FROM sessions"))?;
        for original in sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            self.shared_register(&sql(original)?)?;
        }
        let known = shared.ids.borrow().get(&id).cloned();
        Ok(known)
    }
    pub fn uses_monocode_schema(&self) -> bool {
        self.shared.is_some()
    }
    /// Where native-only tables live: the sidecar beside a desktop database,
    /// which the desktop schema never sees, or a prototype database itself.
    pub(super) fn native_db(&self) -> Option<&Connection> {
        match &self.shared {
            Some(shared) => shared.extras_db.as_ref(),
            None => Some(&self.conn),
        }
    }
    /// A read-only snapshot of desktop preferences, shared by this store's
    /// consumers. Reopening the store refreshes it without per-message WebKit I/O.
    pub fn desktop_preferences(&self) -> Option<&crate::desktop_preferences::DesktopPreferences> {
        self.shared
            .as_ref()
            .map(|shared| shared.preferences.as_ref())
    }

    pub(super) fn shared_search_reader(&self) -> Result<Self, String> {
        Self::open_shared(
            &self.path,
            true,
            self.shared
                .as_ref()
                .map(|shared| shared.preferences.clone()),
        )
    }

    /// Resolve only a persisted identity; unlike CLI handle parsing this never
    /// treats a stale numeric-looking desktop ID as an existing session.
    pub fn resolve_existing_session_id(&self, id: &str) -> Option<i64> {
        if self.shared.is_some() {
            let exists = self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                    [id],
                    |r| r.get::<_, bool>(0),
                )
                .ok()?;
            return exists.then(|| self.shared_register(id).ok()).flatten();
        }
        let id = id.parse::<i64>().ok()?;
        self.session(id).ok().flatten().map(|s| s.id)
    }
    /// UI handles are stable hashes; the database always retains its original IDs.
    pub fn persisted_session_id(&self, id: i64) -> Result<String, String> {
        if id < 0 {
            if let Some(remote) = self.remote_session(id)? {
                return Ok(format!(
                    "remote:{}:{}",
                    remote.project.environment_id,
                    remote.session_id.unwrap_or_else(|| id.to_string())
                ));
            }
        }
        if self.shared.is_some() {
            self.shared_original(id)?
                .ok_or_else(|| "Session no longer exists".into())
        } else {
            Ok(id.to_string())
        }
    }
    pub fn resolve_session_id(&self, id: &str) -> Result<i64, String> {
        if let Some(shared) = &self.shared {
            if let Some((key, _)) = shared
                .ids
                .borrow()
                .iter()
                .find(|(_, value)| value.as_str() == id)
            {
                return Ok(*key);
            }
            if sql(self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [id],
                |r| r.get::<_, bool>(0),
            ))? {
                return self.shared_register(id);
            }
        }
        id.parse::<i64>().map_err(|_| "Unknown session ID".into())
    }
    pub(super) fn shared_register(&self, id: &str) -> Result<i64, String> {
        let key = handle(id);
        let mut ids = self.shared.as_ref().unwrap().ids.borrow_mut();
        if let Some(existing) = ids.get(&key) {
            if existing != id {
                return Err(
                    "Session identity collision; the database has not been modified".into(),
                );
            }
            return Ok(key);
        }
        ids.insert(key, id.into());
        Ok(key)
    }
    pub(super) fn shared_writable(&self) -> Result<(), String> {
        if self.shared.as_ref().unwrap().read_only {
            Err("This Monocode store is read-only".into())
        } else {
            Ok(())
        }
    }
    pub(super) fn shared_field(&self, name: &str, fallback: &str) -> String {
        if self.shared.as_ref().unwrap().columns.contains(name) {
            name.into()
        } else {
            fallback.into()
        }
    }
    pub(super) fn shared_patch(&self, id: i64, fields: &[(&str, Value)]) -> Result<(), String> {
        self.shared_writable()?;
        let session = id;
        let id = self.persisted_session_id(id)?;
        let fields: Vec<_> = fields
            .iter()
            .filter(|(name, _)| self.shared.as_ref().unwrap().columns.contains(*name))
            .collect();
        if fields.is_empty() {
            return Ok(());
        }
        if fields.iter().any(|(name, _)| *name == "blocks_json") {
            self.shared_forget_tail(session);
            self.shared_touch_history(session);
        }
        let updates = fields
            .iter()
            .enumerate()
            .map(|(ix, (name, _))| format!("{name}=?{}", ix + 2))
            .collect::<Vec<_>>()
            .join(",");
        // Borrow large strings (notably blocks_json) until SQLite binds them.
        use rusqlite::types::{ToSqlOutput, Value as SqlValue, ValueRef};
        let mut values = vec![ToSqlOutput::Borrowed(ValueRef::Text(id.as_bytes()))];
        values.extend(fields.into_iter().map(|(_, v)| match v {
            Value::Null => ToSqlOutput::Borrowed(ValueRef::Null),
            Value::Bool(v) => ToSqlOutput::from(i64::from(*v)),
            Value::Number(v) => ToSqlOutput::from(v.as_i64().unwrap_or(i64::MAX)),
            Value::String(v) => ToSqlOutput::Borrowed(ValueRef::Text(v.as_bytes())),
            v => ToSqlOutput::Owned(SqlValue::Text(v.to_string())),
        }));
        sql(self.conn.execute(
            &format!("UPDATE sessions SET {updates} WHERE id=?1"),
            rusqlite::params_from_iter(values),
        ))?;
        Ok(())
    }
    pub(super) fn evict_setting(&self, key: &str) {
        if let Some(shared) = &self.shared {
            shared.extras.borrow_mut().remove(key);
        }
    }
    pub(super) fn shared_setting(&self, key: &str) -> Result<Option<String>, String> {
        if let Some((id, message)) = key
            .strip_prefix("mono-delivered:")
            .and_then(|v| v.split_once(':'))
        {
            if let Ok(id) = id.parse::<i64>() {
                if self.shared_delivered(id, message)? {
                    return Ok(Some("1".into()));
                }
            }
        }
        let shared = self.shared.as_ref().unwrap();
        // Only short values are kept, and a reader keeps none: its copy could
        // go stale.
        // BTW heads and their legacy export change in the same transactions
        // as independent rows, possibly through a different window.
        if key.starts_with("btw:") {
            if let Some(conn) = &shared.extras_db {
                return settings::read(conn, key);
            }
        }
        if let Some(value) = shared.extras.borrow().get(key) {
            return Ok(Some(value.clone()));
        }
        match &shared.extras_db {
            Some(conn) => settings::read(conn, key),
            None => Ok(None),
        }
    }
    pub(super) fn shared_save_setting(&self, key: &str, value: &str) -> Result<(), String> {
        self.shared_writable()?;
        let shared = self.shared.as_ref().unwrap();
        if !key.starts_with("btw:")
            && shared
                .extras
                .borrow()
                .get(key)
                .is_some_and(|old| old == value)
        {
            return Ok(());
        }
        if let Some(conn) = &shared.extras_db {
            settings::save(conn, key, value)?;
        }
        // Publish only committed values. A failed save must remain retryable.
        let mut extras = shared.extras.borrow_mut();
        if shared.extras_db.is_none() || (!key.starts_with("btw:") && settings::is_cached(value)) {
            extras.insert(key.into(), value.into());
        } else {
            extras.remove(key);
        }
        Ok(())
    }
    pub(super) fn shared_sessions(&self) -> Result<Vec<Session>, String> {
        let columns = [
            "id",
            "title",
            "harness",
            "cwd",
            "provider_session_id",
            "updated_at",
        ]
        .into_iter()
        .map(str::to_string)
        .chain(
            [
                (
                    "has_user_message",
                    "CASE WHEN blocks_json!='[]' THEN 1 ELSE 0 END",
                ),
                ("archived", "0"),
                ("pinned", "0"),
                ("linked_work_item_json", "NULL"),
                ("sidebar_hidden", "0"),
            ]
            .into_iter()
            .map(|(name, default)| self.shared_field(name, default)),
        )
        .collect::<Vec<_>>()
        .join(",");
        let index = if sql(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='sessions_cwd_cover_idx')",[],|r|r.get::<_,bool>(0)))? {
            " INDEXED BY sessions_cwd_cover_idx"
        } else { "" };
        let mut filters = vec!["1=1".to_string()];
        if self.shared.as_ref().unwrap().columns.contains("inbox_ask") {
            filters.push("id NOT IN (SELECT id FROM sessions WHERE inbox_ask IS NOT NULL)".into());
        }
        if has_table(&self.conn, "orchestration_workers")? {
            filters.push("id NOT IN (SELECT session_id FROM orchestration_workers)".into());
        }
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT {columns} FROM sessions{index} WHERE {} ORDER BY updated_at DESC,id",
            filters.join(" AND ")
        )))?;
        let mut rows = sql(query.query([]))?;
        let mut result = Vec::new();
        let mut hidden = HashSet::new();
        while let Some(row) = sql(rows.next())? {
            let original = sql(row.get_ref(0))?.as_str().map_err(|e| e.to_string())?;
            let id = self.shared_register(original)?;
            if sql(row.get::<_, bool>(10))? {
                hidden.insert(id);
            }
            result.push(Session {
                id,
                title: sql(row.get(1))?,
                provider: sql(row.get(2))?,
                cwd: sql(row.get(3))?,
                provider_id: sql(row.get(4))?,
                updated_at: sql(row.get::<_, i64>(5))?.max(0) as u64,
                has_messages: sql(row.get(6))?,
                archived: sql(row.get(7))?,
                pinned: sql(row.get(8))?,
                work_item: sql(row.get::<_, Option<String>>(9))?.and_then(|raw| parse(&raw).ok()),
            });
        }
        // A streaming turn's latest save may still be in its journal only.
        let times = self.shared_stream_times()?;
        if !times.is_empty() {
            for session in &mut result {
                if let Some(at) = times.get(&session.id) {
                    session.updated_at = session.updated_at.max(*at);
                }
            }
            result.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        }
        // Opening the store already registered the original IDs. Most lists
        // have no hidden launches and need no caller or directory index.
        if hidden.is_empty() {
            return Ok(result);
        }
        let originals = self.shared.as_ref().unwrap().ids.borrow();
        // Keep the source sidebar's compatibility exception for hidden
        // /operator launches. A Mono's own hidden conversation cannot be a
        // listed caller. The UI also checks project/worktree and Mono scope.
        let shown: HashMap<_, _> = result
            .iter()
            .filter(|s| !hidden.contains(&s.id) && s.has_messages)
            .map(|s| (originals[&s.id].clone(), s.cwd.clone()))
            .collect();
        let shown_ids = shown.keys().cloned().collect();
        result.retain(|s| {
            !hidden.contains(&s.id)
                || started_caller(&originals[&s.id], &shown_ids)
                    .is_some_and(|caller| shown[caller] == s.cwd)
        });
        Ok(result)
    }
    /// Look up one visible session by handle without scanning the full table.
    pub(super) fn shared_session(&self, id: i64) -> Result<Option<Session>, String> {
        let Some(original) = self.shared_original(id)? else {
            return Ok(None);
        };
        let columns = [
            "id",
            "title",
            "harness",
            "cwd",
            "provider_session_id",
            "updated_at",
        ]
        .into_iter()
        .map(str::to_string)
        .chain(
            [
                (
                    "has_user_message",
                    "CASE WHEN blocks_json!='[]' THEN 1 ELSE 0 END",
                ),
                ("archived", "0"),
                ("pinned", "0"),
                ("linked_work_item_json", "NULL"),
                ("sidebar_hidden", "0"),
            ]
            .into_iter()
            .map(|(name, default)| self.shared_field(name, default)),
        )
        .collect::<Vec<_>>()
        .join(",");
        let mut filters = vec!["id=?1".to_string()];
        if self.shared.as_ref().unwrap().columns.contains("inbox_ask") {
            filters.push("inbox_ask IS NULL".into());
        }
        if has_table(&self.conn, "orchestration_workers")? {
            filters.push("id NOT IN (SELECT session_id FROM orchestration_workers)".into());
        }
        let query = format!(
            "SELECT {columns} FROM sessions WHERE {}",
            filters.join(" AND ")
        );
        let row = sql(self
            .conn
            .query_row(&query, [&original], |row| {
                let hidden: bool = row.get(10)?;
                let session = Session {
                    id,
                    title: row.get(1)?,
                    provider: row.get(2)?,
                    cwd: row.get(3)?,
                    provider_id: row.get(4)?,
                    updated_at: row.get::<_, i64>(5)?.max(0) as u64,
                    has_messages: row.get(6)?,
                    archived: row.get(7)?,
                    pinned: row.get(8)?,
                    work_item: row
                        .get::<_, Option<String>>(9)?
                        .and_then(|raw| parse(&raw).ok()),
                };
                Ok((session, hidden))
            })
            .optional())?;
        let Some((mut session, hidden)) = row else {
            return Ok(None);
        };
        if let Some(at) = self.shared_stream_time(id)? {
            session.updated_at = session.updated_at.max(at);
        }
        if !hidden {
            return Ok(Some(session));
        }
        // Hidden /operator launches stay visible only when their longest
        // listed caller with messages shares the same working directory.
        let Some(rest) = original.strip_prefix("app-") else {
            return Ok(None);
        };
        let has_user = self.shared_field(
            "has_user_message",
            "CASE WHEN blocks_json!='[]' THEN 1 ELSE 0 END",
        );
        let sidebar_hidden = self.shared_field("sidebar_hidden", "0");
        let mut caller_filters = vec!["id=?1".to_string()];
        if self.shared.as_ref().unwrap().columns.contains("inbox_ask") {
            caller_filters.push("inbox_ask IS NULL".into());
        }
        if has_table(&self.conn, "orchestration_workers")? {
            caller_filters.push("id NOT IN (SELECT session_id FROM orchestration_workers)".into());
        }
        let caller_query = format!(
            "SELECT cwd,{has_user},{sidebar_hidden} FROM sessions WHERE {}",
            caller_filters.join(" AND ")
        );
        let mut stmt = sql(self.conn.prepare(&caller_query))?;
        for (index, _) in rest.match_indices('-').rev() {
            let candidate = &rest[..index];
            let found = sql(stmt
                .query_row([candidate], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                })
                .optional())?;
            if let Some((caller_cwd, caller_has_messages, caller_hidden)) = found {
                if !caller_hidden && caller_has_messages {
                    return Ok((caller_cwd == session.cwd).then_some(session));
                }
            }
        }
        Ok(None)
    }
    pub(super) fn shared_create(&self, provider: &str, cwd: &str) -> Result<Session, String> {
        self.shared_create_named(provider, cwd, &crate::accounts::request_id())
            .map(|(session, _)| session)
    }
    pub(super) fn shared_create_named(
        &self,
        provider: &str,
        cwd: &str,
        original: &str,
    ) -> Result<(Session, bool), String> {
        self.shared_writable()?;
        let label = crate::provider::Kind::parse(provider)
            .ok_or_else(|| format!("Unknown provider: {provider}"))?
            .label();
        let id = self.shared_register(original)?;
        let exists: bool = sql(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [original],
            |row| row.get(0),
        ))?;
        if exists {
            let existing = self
                .shared_session(id)?
                .ok_or("The session created by this request was removed")?;
            if existing.provider != provider
                || crate::files::path_key(&existing.cwd) != crate::files::path_key(cwd)
            {
                return Err("Request ID was already used for another session".into());
            }
            return Ok((existing, false));
        }
        let now = crate::time::now_ms().min(i64::MAX as u64) as i64;
        let title = format!("New {label} session");
        sql(self.conn.execute("INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,blocks_json,created_at,updated_at)
            VALUES(?1,?2,?3,?4,'{}','supervised',?5,'[]',?6,?6)",
            params![original,cwd,provider,format!("{provider}:default"),title,now]))?;
        Ok((
            Session {
                id,
                title,
                provider: provider.into(),
                cwd: cwd.into(),
                provider_id: None,
                has_messages: false,
                updated_at: now as u64,
                archived: false,
                pinned: false,
                work_item: None,
            },
            true,
        ))
    }
    /// Streaming usage belongs to the account/provider that launched the turn.
    /// Query the authoritative columns afresh, never the potentially stale UI
    /// summary. Hidden operator tabs also pass the sidebar's caller rule; like
    /// listed tabs, they never decode history for this per-flush check.
    pub fn context_owner_matches(
        &self,
        id: i64,
        provider: &str,
        account: &str,
    ) -> Result<bool, String> {
        if self.shared.is_some()
            && id >= 0
            && self.remote_session(id)?.is_none()
            && !self.hidden_legacy_remote_sessions()?.contains(&id)
        {
            let original = self.persisted_session_id(id)?;
            let owner = self.shared_field("provider_account_id", "NULL");
            let hidden = self.shared_field("sidebar_hidden", "0");
            let inbox = self.shared_field("inbox_ask", "NULL");
            let workers = if has_table(&self.conn, "orchestration_workers")? {
                " AND id NOT IN (SELECT session_id FROM orchestration_workers)"
            } else {
                ""
            };
            let query = format!("SELECT harness,{owner},{hidden} FROM sessions WHERE id=?1 AND {inbox} IS NULL{workers}");
            let row = sql(self
                .conn
                .query_row(&query, [original], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                })
                .optional())?;
            let Some((harness, saved, hidden)) = row else {
                return Ok(false);
            };
            // agent_settings reads a local session's account from this same
            // column, but would first decode its whole history and turns.
            let owned = harness == provider
                && saved.as_deref().unwrap_or(crate::accounts::DEFAULT) == account;
            return Ok(
                owned && (!hidden || self.session(id)?.is_some_and(|s| s.provider == provider))
            );
        }
        Ok(self
            .agent_settings(id)?
            .is_some_and(|s| s.account.id == account)
            && self.session(id)?.is_some_and(|s| s.provider == provider))
    }
    /// Settings from the session's own columns and native metadata. Unlike
    /// `shared_agent`, this never decodes the history for turns and app access.
    fn shared_agent_columns(&self, id: i64) -> Result<Option<Settings>, String> {
        let fields = ["harness", "model", "model_settings", "runtime_mode"]
            .into_iter()
            .map(str::to_owned)
            .chain(
                ["worktree_cwd", "worktree_removed", "provider_account_id"]
                    .into_iter()
                    .map(|name| self.shared_field(name, "NULL")),
            )
            .chain([
                "cwd".to_owned(),
                "provider_session_id".to_owned(),
                self.shared_field(
                    "has_user_message",
                    "CASE WHEN blocks_json!='[]' THEN 1 ELSE 0 END",
                ),
            ])
            .collect::<Vec<_>>()
            .join(",");
        let raw = sql(self
            .conn
            .query_row(
                &format!("SELECT {fields} FROM sessions WHERE id=?1"),
                [self.persisted_session_id(id)?],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<bool>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, bool>(9)?,
                    ))
                },
            )
            .optional())?;
        let Some((
            provider,
            model,
            controls,
            access,
            cwd,
            removed,
            account,
            project,
            provider_id,
            has_messages,
        )) = raw
        else {
            return Ok(None);
        };
        let mut controls: HashMap<String, String> = parse(&controls)?;
        let mut settings: Settings = self
            .shared_setting(&format!("agent:{id}"))?
            .map(|raw| parse(&raw))
            .transpose()?
            .unwrap_or_default();
        settings.model = super::monocode_import::native_model(&model, &provider);
        // A prior native launch may have created an untouched default blank.
        // Seed only that blank, never a saved or resumed conversation's model.
        let default_controls = controls.iter().all(|(key, value)| {
            (key == "fast" && value == "false") || (key == "serviceTier" && value == "default")
        });
        if settings.model.is_none()
            && default_controls
            && settings.revision == 0
            && !has_messages
            && provider_id.is_none()
        {
            if let Some(defaults) = self
                .desktop_preferences()
                .and_then(|preferences| preferences.session_defaults(&provider, &project))
            {
                settings.model = defaults.model;
                controls = defaults.model_settings;
            }
        }
        settings.access = crate::agent::AccessMode::from_id(&access);
        settings.effort = EFFORT_CONTROLS
            .into_iter()
            .find_map(|key| controls.get(key).cloned());
        settings.fast = controls.get("fast").is_some_and(|v| v == "true");
        settings.service_tier = controls.get("serviceTier").cloned();
        settings.thinking = controls.get("thinking").and_then(|s| s.parse().ok());
        settings.model_settings = controls;
        settings.worktree_cwd = cwd;
        settings.worktree_removed = removed.unwrap_or(false);
        settings.account.id = account.unwrap_or_else(|| crate::accounts::DEFAULT.into());
        Ok(Some(settings))
    }
    pub(super) fn shared_agent(&self, id: i64) -> Result<Option<Settings>, String> {
        let Some(mut settings) = self.shared_agent_columns(id)? else {
            return Ok(None);
        };
        // Desktop blocks are authoritative. Native-only legacy metadata remains
        // available, but cannot override a saved desktop turn's identity/time.
        let mut turns = Turns::default();
        self.shared_visit_blocks(id, |block| {
            settings.operator_enabled = settings.operator_enabled
                || (block["role"] == "user"
                    && block["draft"] != true
                    && block["internal"] != true
                    && (block["monocode"] == true
                        || ["mono", "monocode"].into_iter().any(|command| {
                            crate::composer::consume_command(
                                block["text"].as_str().unwrap_or_default(),
                                command,
                            )
                            .is_some()
                        })));
            turns.push(&block)?;
            Ok(true)
        })?;
        for (turn, source) in turns.turns {
            let info = settings.turns.entry(turn).or_default();
            if !source.provider.is_empty() {
                info.provider = source.provider;
            }
            if !source.model.is_empty() {
                info.model = source.model;
            }
            if source.model_id.is_some() {
                info.model_id = source.model_id;
            }
            if source.provider_turn_id.is_some() {
                info.provider_turn_id = source.provider_turn_id;
            }
            if source.joined_turn.is_some() {
                info.joined_turn = source.joined_turn;
            }
            if source.duration_known {
                info.duration_ms = source.duration_ms;
                info.duration_known = true;
            }
            if source.started_at.is_some() {
                info.started_at = source.started_at;
                info.completed_at = source.completed_at;
            }
            if source.metrics.is_some() {
                info.metrics = source.metrics;
            }
        }
        Ok(Some(settings))
    }
    pub(super) fn shared_save_agent(&self, id: i64, settings: &Settings) -> Result<(), String> {
        self.shared_save_turns(id, &settings.turns)?;
        self.shared_save_agent_preferences(id, settings)
    }
    /// Preference-only updates for validated operations which already preserve
    /// their source transcript inside a surrounding transaction (rewind and
    /// worktree cleanup). These must not re-save or re-index turn receipts.
    fn shared_save_agent_preferences(&self, id: i64, settings: &Settings) -> Result<(), String> {
        let (provider, saved_model, saved): (String, String, String) = sql(self.conn.query_row(
            "SELECT harness,model,model_settings FROM sessions WHERE id=?1",
            [self.persisted_session_id(id)?],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ))?;
        let mut controls: HashMap<String, String> = parse(&saved)?;
        let same_model =
            settings.model == super::monocode_import::native_model(&saved_model, &provider);
        // Before anything is cleared: the desktop knows the effort by this name.
        let effort_key = EFFORT_CONTROLS
            .into_iter()
            .find(|key| controls.contains_key(*key) || settings.model_settings.contains_key(*key))
            .unwrap_or("effort");
        // A control that the settings had and no longer have was cleared, by
        // the user or with the model it belonged to. What this version does
        // not know was saved by another one: it only goes with its model.
        controls.retain(|key, _| {
            if same_model {
                !EFFORT_CONTROLS.contains(&key.as_str()) && !CONTROLS.contains(&key.as_str())
            } else {
                key.starts_with("monocode.")
            }
        });
        controls.extend(settings.model_settings.clone());
        if let Some(effort) = &settings.effort {
            controls.insert(effort_key.into(), effort.clone());
        } else {
            controls.remove(effort_key);
        }
        controls.insert("fast".into(), settings.fast.to_string());
        if let Some(tier) = &settings.service_tier {
            controls.insert("serviceTier".into(), tier.clone());
        }
        if let Some(thinking) = settings.thinking {
            controls.insert("thinking".into(), thinking.to_string());
        }
        let mut fields = vec![
            ("model_settings", json!(encode(&controls)?)),
            ("runtime_mode", json!(settings.access.id())),
            ("worktree_cwd", json!(settings.worktree_cwd)),
            ("worktree_removed", json!(settings.worktree_removed)),
            ("provider_account_id", json!(settings.account.id)),
        ];
        if !same_model {
            let model = settings.model.as_deref().unwrap_or("default");
            let model = if provider == "claude" {
                model.strip_prefix("claude-").unwrap_or(model)
            } else {
                model
            };
            fields.push(("model", json!(format!("{provider}:{model}"))));
        }
        self.shared_patch(id, &fields)?;
        self.shared_save_setting(&format!("agent:{id}"), &encode(settings)?)
    }
    /// Add native turn receipts to their original desktop prompt objects.
    /// Unknown rich fields and existing provenance are retained verbatim.
    fn shared_save_turns(
        &self,
        id: i64,
        turns: &HashMap<usize, crate::agent::TurnInfo>,
    ) -> Result<(), String> {
        if turns.is_empty() {
            return Ok(());
        }
        self.shared_writable()?;
        if self.shared_save_tail_turns(id, turns)? {
            return Ok(());
        }
        let tx = sql(self.conn.unchecked_transaction())?;
        let mut blocks = self.shared_blocks(id)?;
        if self
            .shared
            .as_ref()
            .unwrap()
            .snapshots
            .borrow()
            .get(&id)
            .is_some_and(|revision| !revision.matches(&blocks))
        {
            return Err("This conversation changed in another window. Reopen it before saving; its data was preserved.".into());
        }
        let (provider, model) = self.shared_provider_model(id)?;
        let changed = apply_turns(&mut blocks, 0, turns, &provider, &model)?;
        if changed {
            self.shared_store_blocks(id, &blocks)?;
        }
        sql(tx.commit())?;
        if changed {
            self.shared_history_saved(id, HistoryRevision::of(&blocks));
        }
        Ok(())
    }
    fn shared_provider_model(&self, id: i64) -> Result<(String, String), String> {
        sql(self.conn.query_row(
            "SELECT harness,model FROM sessions WHERE id=?1",
            [self.persisted_session_id(id)?],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ))
    }
    /// Save one turn's receipt beside the newest preferences. Reading the other
    /// turns first, only to store them unchanged, would decode the history.
    pub(super) fn shared_save_turn(
        &self,
        id: i64,
        turn: usize,
        info: crate::agent::TurnInfo,
    ) -> Result<(), String> {
        let mut settings = self.shared_agent_columns(id)?.unwrap_or_default();
        self.shared_save_turns(id, &HashMap::from([(turn, info.clone())]))?;
        settings.turns.insert(turn, info);
        self.shared_save_agent_preferences(id, &settings)
    }
    pub(super) fn shared_context(&self, id: i64) -> Result<Option<Usage>, String> {
        let fields = format!(
            "{},{},updated_at",
            self.shared_field("context_used", "NULL"),
            self.shared_field("context_window", "NULL")
        );
        let (used, window, saved_at) = sql(self.conn.query_row(
            &format!("SELECT {fields} FROM sessions WHERE id=?1"),
            [self.persisted_session_id(id)?],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        ))?;
        if let Some(usage) = self.shared_stream_context(id, saved_at.max(0) as u64)? {
            return Ok(Some(usage));
        }
        Ok(used.filter(|u| *u >= 0).map(|used| Usage {
            used: used as u64,
            window: window.filter(|w| *w > 0).map(|w| w as u64),
        }))
    }
    /// Any update rewrites the whole record, history included, so a repeated
    /// reading must not write at all.
    pub(super) fn shared_save_context(&self, id: i64, usage: &Usage) -> Result<(), String> {
        self.shared_writable()?;
        let columns = &self.shared.as_ref().unwrap().columns;
        if !columns.contains("context_used") || !columns.contains("context_window") {
            return self.shared_patch(
                id,
                &[
                    ("context_used", json!(usage.used)),
                    ("context_window", json!(usage.window)),
                ],
            );
        }
        let number = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        sql(self.conn.execute(
            "UPDATE sessions SET context_used=?2,context_window=?3
             WHERE id=?1 AND (context_used IS NOT ?2 OR context_window IS NOT ?3)",
            params![
                self.persisted_session_id(id)?,
                number(usage.used),
                usage.window.map(number)
            ],
        ))?;
        self.shared_stream_forget_context(id)
    }
    /// The blocks whose rows this store numbers: an indexed Mono's window, or
    /// the whole history of one stored as a blob.
    pub(super) fn shared_blocks(&self, id: i64) -> Result<Vec<Value>, String> {
        let original = self.persisted_session_id(id)?;
        if let Some(from) = self.shared_window(id, &original)? {
            self.shared_indexed_blocks(&original, from, i64::MAX)
        } else {
            self.shared_blob_blocks(id, &original)
        }
    }
    /// The same blocks in order, without holding more than one of them.
    pub(super) fn shared_visit_blocks(
        &self,
        id: i64,
        visit: impl FnMut(Value) -> Result<bool, String>,
    ) -> Result<(), String> {
        let original = self.persisted_session_id(id)?;
        if let Some(from) = self.shared_window(id, &original)? {
            self.visit_indexed_blocks(&original, from, i64::MAX, visit)
        } else {
            self.shared_visit_blob(id, &original, |_| true, visit)
        }
    }
    pub(super) fn shared_load(&self, id: i64) -> Result<Transcript, String> {
        // Project one source block at a time. A long conversation must not
        // retain a second complete JSON history alongside its display rows.
        let mut rows = Vec::new();
        let mut digest = HistoryRevision::start();
        let mut count = 0;
        self.shared_visit_blocks(id, |block| {
            count += 1;
            HistoryRevision::push(&mut digest, &block);
            rows.extend(blocks::project(std::slice::from_ref(&block))?);
            Ok(true)
        })?;
        self.shared_observe(id, HistoryRevision::finish(digest, count));
        Ok(Transcript { rows })
    }
    pub(super) fn shared_store_blocks(&self, id: i64, blocks: &[Value]) -> Result<(), String> {
        self.shared_store_blocks_with_fields(id, blocks, Vec::new())
            .map(|_| ())
    }
    // SQLite rewrites a sessions record even when only a flag changes. Commit
    // history, sidebar flags, queue and timestamp in one UPDATE inside the
    // caller's transaction instead of copying the history up to four times.
    // Returns the stored text's length, or None for an indexed history.
    fn shared_store_blocks_with_fields(
        &self,
        id: i64,
        blocks: &[Value],
        mut fields: Vec<(&str, Value)>,
    ) -> Result<Option<usize>, String> {
        let original = self.persisted_session_id(id)?;
        let mut stored = None;
        let (has_user, draft) = if let Some(from) = self.shared_window(id, &original)? {
            self.shared_store_indexed_blocks(&original, from, blocks)?;
            // Blocks before the window count too, and were never read.
            sql(self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM mono_blocks WHERE session_id=?1 AND is_user=1),
                 EXISTS(SELECT 1 FROM mono_blocks WHERE session_id=?1 AND is_user=1 AND is_draft=1)",
                [&original],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            ))?
        } else {
            self.shared_stream_replace(id, || HistoryRevision::of(blocks), &mut fields)?;
            let encoded = encode(blocks)?;
            stored = Some(encoded.len());
            fields.push(("blocks_json", Value::String(encoded)));
            (
                blocks.iter().any(|b| b["role"] == "user"),
                blocks
                    .iter()
                    .any(|b| b["role"] == "user" && b["draft"] == true),
            )
        };
        fields.push(("has_user_message", json!(has_user)));
        fields.push(("is_draft", json!(draft)));
        self.shared_patch(id, &fields)?;
        Ok(stored)
    }
    /// Replace the window's blocks, from sequence `from` on. Earlier blocks are
    /// outside every row index this store handed out, so they stay untouched.
    fn shared_store_indexed_blocks(
        &self,
        original: &str,
        from: i64,
        blocks: &[Value],
    ) -> Result<(), String> {
        let mut query = sql(self.conn.prepare(
            "SELECT seq,block_id,block_json FROM mono_blocks WHERE session_id=?1 AND seq>=?2 ORDER BY seq",
        ))?;
        let mut old = HashMap::new();
        // New blocks always land inside the window, after everything stored.
        let first = from.max(1);
        let mut max_seq = sql(self.conn.query_row(
            "SELECT coalesce(max(seq),0) FROM mono_blocks WHERE session_id=?1",
            [original],
            |row| row.get::<_, i64>(0),
        ))?
        .max(first - 1);
        let retained: HashMap<_, _> = blocks
            .iter()
            .filter_map(|b| Some((b["id"].as_str()?, b)))
            .collect();
        // Keep sequence and comparison result, not a second full window of
        // rich tool payloads. Still validate even blocks about to be deleted.
        {
            let mut records = sql(query.query(params![original, from]))?;
            while let Some(row) = sql(records.next())? {
                let seq = sql(row.get::<_, i64>(0))?;
                let id = sql(row.get::<_, String>(1))?;
                let previous: Value = parse_column(row, 2)?;
                let changed = retained.get(id.as_str()).copied() != Some(&previous);
                old.insert(id, (seq, changed));
            }
        }
        if retained.len() != blocks.len() {
            return Err("Indexed conversation contains missing or duplicate block IDs".into());
        }
        let mut previous = 0;
        let mut appended = false;
        let mut resequence = false;
        for block in blocks {
            if let Some((seq, _)) = old.get(block["id"].as_str().unwrap()) {
                if appended || *seq <= previous {
                    resequence = true;
                }
                previous = *seq;
            } else {
                appended = true;
            }
        }
        if resequence {
            // An explicit insertion/reorder changes turn positions. Payloads
            // and block identities survive, in one enclosing transaction.
            sql(self.conn.execute(
                "DELETE FROM mono_turns WHERE session_id=?1 AND seq>=?2",
                params![original, from],
            ))?;
            sql(self.conn.execute(
                "DELETE FROM mono_blocks WHERE session_id=?1 AND seq>=?2",
                params![original, from],
            ))?;
            old.clear();
            max_seq = first - 1;
        } else {
            for (id, (seq, _)) in &old {
                if !retained.contains_key(id.as_str()) {
                    sql(self.conn.execute(
                        "DELETE FROM mono_turns WHERE session_id=?1 AND seq=?2",
                        params![original, seq],
                    ))?;
                    sql(self.conn.execute(
                        "DELETE FROM mono_blocks WHERE session_id=?1 AND block_id=?2",
                        params![original, id],
                    ))?;
                }
            }
        }
        let mut after_handoff = false;
        for (ix, block) in blocks.iter().enumerate() {
            let id = block["id"].as_str().unwrap();
            let (seq, changed) = match old.get(id) {
                Some(&(seq, changed)) => (seq, changed),
                None => {
                    max_seq += 1;
                    (max_seq, true)
                }
            };
            if changed {
                let search = [
                    block["text"].as_str(),
                    block["tool"]["title"].as_str(),
                    block["tool"]["detail"].as_str(),
                    block["image"]["name"].as_str(),
                    block["image"]["alt"].as_str(),
                    block["tool"]["preview"]["path"].as_str(),
                    block["tool"]["preview"]["query"].as_str(),
                    block["tool"]["preview"]["output"].as_str(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n")
                .to_lowercase();
                sql(self.conn.execute("INSERT INTO mono_blocks(session_id,seq,block_id,block_json,search_text,is_user,is_draft)
                    VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(session_id,seq) DO UPDATE SET block_json=excluded.block_json,
                    search_text=excluded.search_text,is_user=excluded.is_user,is_draft=excluded.is_draft",
                    params![original,seq,id,encode(block)?,search,block["role"]=="user",block["draft"]==true]))?;
            }
            if ix == 0
                || after_handoff
                || (block["role"] == "user" && block["internal"] != true)
                || block.get("monoHabit").is_some()
            {
                sql(self.conn.execute(
                    "INSERT OR IGNORE INTO mono_turns(session_id,seq) VALUES(?1,?2)",
                    params![original, seq],
                ))?;
            }
            after_handoff = block["role"] == "handoff";
        }
        Ok(())
    }
    pub(super) fn shared_write_rows(
        &self,
        id: i64,
        start: usize,
        rows: &[Row],
        message_id: Option<&str>,
    ) -> Result<(), String> {
        self.shared_write_row_patches(id, &[(start, rows)], message_id, None)
    }
    pub(super) fn shared_write_row_patches(
        &self,
        id: i64,
        patches: &[(usize, &[Row])],
        message_id: Option<&str>,
        context: Option<&Usage>,
    ) -> Result<(), String> {
        self.shared_writable()?;
        if patches.is_empty() {
            if let Some(usage) = context {
                self.shared_save_context(id, usage)?;
            }
            return Ok(());
        }
        if message_id.is_none() {
            let tx = sql(Transaction::new_unchecked(
                &self.conn,
                TransactionBehavior::Immediate,
            ))?;
            let data_version = self.shared_data_version()?;
            if let Some(tail) = self.shared_write_tail(id, data_version, patches, context)? {
                sql(tx.commit())?;
                self.shared_history_saved(id, tail.revision);
                self.shared_keep_tail(id, tail);
                return Ok(());
            }
        }
        // Decode, merge and encode without blocking other writers. Nothing can
        // have changed if the versions still match when the lock is taken.
        for _ in 0..2 {
            let Some(ticket) = self.shared_history_ticket(id)? else {
                break;
            };
            let prepared = self.shared_prepare_history(&ticket, patches, message_id)?;
            if self.shared_commit_history(prepared, context)? {
                return Ok(());
            }
        }
        // Other windows keep saving, or the history is indexed and its window
        // is short. Take the write lock first: nothing may change this history
        // between the checks below and the update.
        let tx = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let data_version = self.shared_data_version()?;
        let current = self.shared_blocks(id)?;
        if self
            .shared
            .as_ref()
            .unwrap()
            .snapshots
            .borrow()
            .get(&id)
            .is_some_and(|old| !old.matches(&current))
        {
            return Err("This conversation changed in another window. Reopen it before saving; its data was preserved.".into());
        }
        let blocks::Merged {
            blocks: mut next,
            prefix,
            prefix_rows,
        } = blocks::merge_patches(current, patches)?;
        if let Some(message) = message_id {
            tail::accept_message(&mut next, message);
        }
        let written = patches.iter().any(|(_, rows)| !rows.is_empty());
        let (fields, next_queue) = self.shared_save_fields(id, message_id, written, context)?;
        let stored = self.shared_store_blocks_with_fields(id, &next, fields)?;
        sql(tx.commit())?;
        if let Some((old, queue)) = next_queue {
            self.shared_queue_accepted(id, &old, queue);
        }
        let (revision, tail) = match stored.filter(|_| tail::settled(patches, message_id)) {
            Some(stored) => tail::Tail::new(data_version, next, prefix, prefix_rows, stored)?,
            None => (HistoryRevision::of(&next), None),
        };
        self.shared_history_saved(id, revision);
        if let Some(tail) = tail {
            self.shared_keep_tail(id, tail);
        }
        // The source appRequestId is the durable, transactional receipt.
        Ok(())
    }
    /// The columns a save changes beside the history, and the message queue
    /// before and after the one just accepted left it. Call it inside the
    /// save's transaction.
    fn shared_save_fields(
        &self,
        id: i64,
        message_id: Option<&str>,
        written: bool,
        context: Option<&Usage>,
    ) -> Result<(Vec<(&'static str, Value)>, Option<(String, String)>), String> {
        let mut fields = Vec::new();
        let mut next_queue = None;
        if let Some(message) = message_id {
            let queue = self.shared_queue(id)?;
            let mut queued = queue.messages()?;
            queued.retain(|m| m["id"].as_str() != Some(message));
            let encoded = encode(&queued)?;
            fields.push(("queued_messages_json", Value::String(encoded.clone())));
            if queue.behind() {
                fields.push(("queue_status", json!(queue.status())));
            }
            let saved = queue.record.map(|record| record.queue);
            next_queue = Some((saved.unwrap_or(queue.text), encoded));
        } else if let Some(queue) = self.shared_queue_behind(id)? {
            // The record is rewritten anyway: bring the desktop's copy along.
            fields.push(("queue_status", json!(queue.status())));
            fields.push(("queued_messages_json", Value::String(queue.text)));
        }
        if written {
            fields.push(("updated_at", json!(crate::time::now_ms())));
        }
        if let Some(usage) = context {
            let number = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
            fields.push(("context_used", json!(number(usage.used))));
            fields.push(("context_window", json!(usage.window.map(number))));
        }
        Ok((fields, next_queue))
    }
    pub(super) fn shared_reset_provider_id_if(
        &self,
        id: i64,
        expected: Option<&str>,
    ) -> Result<(), String> {
        self.shared_writable()?;
        sql(self.conn.execute("UPDATE sessions SET provider_session_id=NULL WHERE id=?1 AND provider_session_id IS ?2",
            params![self.persisted_session_id(id)?,expected]))?;
        Ok(())
    }
    pub(super) fn shared_change_provider(&self, id: i64, provider: &str) -> Result<(), String> {
        self.shared_writable()?;
        sql(self.conn.execute(
            // Its controls are another provider's: a service tier or a context
            // size left behind would go out with the next request.
            "UPDATE sessions SET harness=?2,provider_session_id=NULL,model_settings='{}'
             WHERE id=?1 AND harness<>?2",
            params![self.persisted_session_id(id)?, provider],
        ))?;
        Ok(())
    }
    pub(super) fn shared_replace_title(
        &self,
        id: i64,
        expected: &str,
        title: &str,
    ) -> Result<bool, String> {
        self.shared_writable()?;
        sql(self.conn.execute(
            "UPDATE sessions SET title=?3 WHERE id=?1 AND title=?2",
            params![self.persisted_session_id(id)?, expected, title],
        ))
        .map(|n| n == 1)
    }
    pub(super) fn shared_worktrees(&self) -> Result<HashMap<i64, Option<String>>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id,{} FROM sessions",
            self.shared_field("worktree_cwd", "NULL")
        )))?;
        let mut out = HashMap::new();
        for row in sql(query.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        }))? {
            let (id, path) = sql(row)?;
            out.insert(self.shared_register(&id)?, path);
        }
        Ok(out)
    }
    pub(super) fn shared_sidebar_hidden(&self) -> Result<HashSet<i64>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id FROM sessions WHERE {}!=0",
            self.shared_field("sidebar_hidden", "0")
        )))?;
        let mut out = HashSet::new();
        for id in sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            out.insert(self.shared_register(&sql(id)?)?);
        }
        Ok(out)
    }
    pub(super) fn shared_started_links(&self) -> Result<HashMap<i64, i64>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id,{} FROM sessions",
            self.shared_field("sidebar_hidden", "0")
        )))?;
        let rows: Vec<(String, bool)> = sql(query.query_map([], |r| Ok((r.get(0)?, r.get(1)?))))?
            .collect::<rusqlite::Result<_>>()
            .map_err(|e| e.to_string())?;
        let ids = rows.iter().map(|(id, _)| id.clone()).collect();
        let shown = rows
            .iter()
            .filter(|(_, hidden)| !hidden)
            .map(|(id, _)| id.clone())
            .collect();
        rows.iter()
            .filter_map(|(id, hidden)| {
                started_caller(id, if *hidden { &shown } else { &ids }).map(|caller| (id, caller))
            })
            .map(|(id, caller)| Ok((self.shared_register(id)?, self.shared_register(caller)?)))
            .collect()
    }
    pub(super) fn shared_pins(&self, ids: &[i64], pinned: bool) -> Result<(), String> {
        let tx = sql(self.conn.unchecked_transaction())?;
        for id in ids {
            self.shared_patch(*id, &[("pinned", json!(pinned))])?;
        }
        sql(tx.commit())
    }
    /// Hand up to `pages` unused pages of both databases back to the disk.
    pub(super) fn shared_incremental_vacuum(&self, pages: u32) -> Result<u32, String> {
        self.shared_writable()?;
        let sidecar = self.shared.as_ref().unwrap().extras_db.as_ref();
        let mut freed = 0;
        for conn in [Some(&self.conn), sidecar].into_iter().flatten() {
            if freed < pages {
                freed += free_pages(conn, pages - freed)?;
            }
        }
        Ok(freed)
    }
    /// The number of sidecar settings and their total length in bytes.
    pub(super) fn shared_settings_usage(&self) -> Result<(u64, u64), String> {
        let shared = self.shared.as_ref().unwrap();
        if let Some(conn) = &shared.extras_db {
            return settings::usage(conn);
        }
        let extras = shared.extras.borrow();
        let bytes = extras.values().map(|value| value.len() as u64).sum();
        Ok((extras.len() as u64, bytes))
    }
    pub(super) fn shared_settings_with_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<(i64, String)>, String> {
        let shared = self.shared.as_ref().unwrap();
        if let Some(conn) = &shared.extras_db {
            return Ok(settings::read_prefix(conn, prefix)?
                .into_iter()
                .filter_map(|(key, value)| Some((key.strip_prefix(prefix)?.parse().ok()?, value)))
                .collect());
        }
        let found = shared
            .extras
            .borrow()
            .iter()
            .filter_map(|(key, value)| {
                Some((key.strip_prefix(prefix)?.parse().ok()?, value.clone()))
            })
            .collect();
        Ok(found)
    }
    pub(super) fn shared_drafts(&self) -> Result<HashSet<i64>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id FROM sessions WHERE {}!=0",
            self.shared_field("is_draft", "0")
        )))?;
        let mut out = HashSet::new();
        for id in sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            out.insert(self.shared_register(&sql(id)?)?);
        }
        Ok(out)
    }
    pub(super) fn shared_groups(&self, cwd: &str) -> Result<crate::session_groups::Groups, String> {
        if let Some(raw) = self.shared_setting(&format!("groups:{cwd}"))? {
            return parse(&raw);
        }
        Ok(self
            .desktop_preferences()
            .and_then(|preferences| {
                preferences.groups(cwd, |id| self.resolve_existing_session_id(id))
            })
            .unwrap_or_default())
    }
    pub(super) fn shared_ui_state(&self) -> Result<Option<String>, String> {
        let saved = self.shared_setting("workspace")?;
        let mut workspace = saved.as_deref().map(parse::<Value>).transpose()?;
        if has_table(&self.conn, "workspace_snapshot")? {
            let raw: Option<String> = sql(self
                .conn
                .query_row(
                    "SELECT snapshot_json FROM workspace_snapshot WHERE id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if let Some(raw) = raw {
                let snapshot: Value = parse(&raw)?;
                if workspace.is_none() {
                    workspace = Some(
                        crate::desktop_preferences::DesktopPreferences::workspace_snapshot(
                            &snapshot,
                            |id| self.resolve_existing_session_id(id),
                        ),
                    );
                } else if let Some(saved) = workspace.as_mut().and_then(Value::as_object_mut) {
                    // Preserve the source snapshot alongside native layouts;
                    // unsupported panes can be recovered without rewriting it.
                    saved
                        .entry("desktop_workspace_snapshot")
                        .or_insert(snapshot);
                }
            }
        }
        let mut merged = workspace.clone().unwrap_or_else(|| json!({}));
        if let Some(preferences) = self.desktop_preferences() {
            preferences.apply_workspace(&mut merged);
        }
        if merged.as_object().is_some_and(|object| !object.is_empty()) {
            Ok(Some(merged.to_string()))
        } else {
            Ok(workspace.map(|value| value.to_string()))
        }
    }
    pub(super) fn shared_reminders(&self) -> Result<Vec<Reminder>, String> {
        if !has_table(&self.conn, "session_reminders")? {
            return Ok(Vec::new());
        }
        let mut query = sql(self.conn.prepare(
            "SELECT session_id,due_at,fired_at FROM session_reminders ORDER BY due_at,session_id",
        ))?;
        let mut out = Vec::new();
        for row in sql(query.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        }))? {
            let (id, due, fired) = sql(row)?;
            out.push(Reminder {
                session_id: self.shared_register(&id)?,
                due_at: due.max(0) as u64,
                fired_at: fired.map(|at| at.max(0) as u64),
            });
        }
        Ok(out)
    }
    pub(super) fn shared_set_reminders(&self, ids: &[i64], due: u64) -> Result<(), String> {
        self.shared_writable()?;
        let tx = sql(self.conn.unchecked_transaction())?;
        for id in ids {
            sql(self.conn.execute(
                "INSERT INTO session_reminders(session_id,due_at,fired_at) VALUES(?1,?2,NULL)
                ON CONFLICT(session_id) DO UPDATE SET due_at=excluded.due_at,fired_at=NULL",
                params![
                    self.persisted_session_id(*id)?,
                    due.min(i64::MAX as u64) as i64
                ],
            ))?;
        }
        sql(tx.commit())
    }
    pub(super) fn shared_snooze_reminder_if(
        &self,
        id: i64,
        expected_due: u64,
        new_due: u64,
    ) -> Result<bool, String> {
        self.shared_writable()?;
        sql(self.conn.execute("UPDATE session_reminders SET due_at=?3,fired_at=NULL WHERE session_id=?1 AND due_at=?2",
            params![self.persisted_session_id(id)?, expected_due.min(i64::MAX as u64) as i64, new_due.min(i64::MAX as u64) as i64])).map(|changed|changed==1)
    }
    pub(super) fn shared_clear_reminders(
        &self,
        ids: &[i64],
        expected: Option<u64>,
    ) -> Result<(), String> {
        self.shared_writable()?;
        for id in ids {
            sql(self.conn.execute(
                "DELETE FROM session_reminders WHERE session_id=?1 AND (?2 IS NULL OR due_at=?2)",
                params![
                    self.persisted_session_id(*id)?,
                    expected.map(|at| at.min(i64::MAX as u64) as i64)
                ],
            ))?;
        }
        Ok(())
    }
    pub(super) fn shared_fire_reminders(
        &self,
        due: &[Reminder],
        now: u64,
    ) -> Result<Vec<Reminder>, String> {
        self.shared_writable()?;
        let tx = sql(self.conn.unchecked_transaction())?;
        let mut fired = Vec::new();
        for reminder in due {
            let changed=sql(self.conn.execute("UPDATE session_reminders SET fired_at=?2 WHERE session_id=?1 AND fired_at IS NULL AND due_at=?3",
                params![self.persisted_session_id(reminder.session_id)?, now.min(i64::MAX as u64) as i64, reminder.due_at.min(i64::MAX as u64) as i64]))?;
            if changed == 1 {
                fired.push(reminder.clone());
            }
        }
        sql(tx.commit())?;
        Ok(fired)
    }
    pub(super) fn shared_delete(&self, id: i64) -> Result<(), String> {
        self.shared_writable()?;
        let original = self.persisted_session_id(id)?;
        // Once the record is gone, this note is all that says what else was
        // the conversation's. What fails after it is made up for later.
        self.shared_queue_cleanup(id, &original).map_err(|error| {
            format!("Nothing was deleted, because what else belongs to the conversation could not be noted. Try again in a moment, or free some disk space: {error}")
        })?;
        let tx = sql(self.conn.unchecked_transaction())?;
        for (table, column) in [
            ("session_reminders", "session_id"),
            ("mono_blocks", "session_id"),
            ("mono_turns", "session_id"),
            ("mono_transcripts", "session_id"),
            ("in_flight_sessions", "session_id"),
            ("orchestration_workers", "session_id"),
            ("orchestration_sidebar", "lead_id"),
            ("orchestration_runs", "lead_id"),
        ] {
            if has_table(&self.conn, table)? {
                sql(self.conn.execute(
                    &format!("DELETE FROM {table} WHERE {column}=?1"),
                    [&original],
                ))?;
            }
        }
        sql(self
            .conn
            .execute("DELETE FROM sessions WHERE id=?1", [original]))?;
        sql(tx.commit())?;
        let files = self
            .message_files_dir(id)
            .is_some_and(|dir| dir.symlink_metadata().is_ok());
        let _ = self.shared_clean_up(id, !files);
        let shared = self.shared.as_ref().unwrap();
        shared.snapshots.borrow_mut().remove(&id);
        shared.queues.borrow_mut().remove(&id);
        shared.follow_ups.borrow_mut().remove(&id);
        shared.drafts.borrow_mut().remove(&id);
        self.shared_forget_tail(id);
        Ok(())
    }
    pub(super) fn shared_detach_worktree(
        &self,
        path: &str,
        main: &str,
    ) -> Result<Vec<(Session, Settings)>, String> {
        let tx = sql(self.conn.unchecked_transaction())?;
        let mut out = Vec::new();
        for mut session in self.shared_sessions()? {
            // Almost no session is inside: match on columns, decode only those.
            let columns = self.shared_agent_columns(session.id)?.unwrap_or_default();
            let execution = columns.worktree_cwd.as_deref().unwrap_or(&session.cwd);
            if !crate::files::is_equal_or_inside(execution, path) {
                continue;
            }
            let mut settings = self.shared_agent(session.id)?.unwrap_or_default();
            settings.worktree_cwd = Some(execution.into());
            settings.worktree_removed = true;
            settings.revision += 1;
            settings.new_worktree = false;
            settings.worktree_base = None;
            if crate::files::is_equal_or_inside(&session.cwd, path) {
                session.cwd = main.into();
            }
            session.provider_id = None;
            self.shared_patch(
                session.id,
                &[
                    ("cwd", json!(session.cwd)),
                    ("provider_session_id", Value::Null),
                ],
            )?;
            self.shared_save_agent_preferences(session.id, &settings)?;
            out.push((session, settings));
        }
        sql(tx.commit())?;
        Ok(out)
    }
    pub(super) fn shared_search(
        &self,
        query: &str,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(Vec<crate::search::Hit>, bool), String> {
        use std::sync::atomic::Ordering;
        if query.trim().is_empty() || cancel.load(Ordering::Acquire) {
            return Ok((Vec::new(), false));
        }
        let flag = cancel.clone();
        sql(self
            .conn
            .progress_handler(2000, Some(move || flag.load(Ordering::Acquire))))?;
        let result = (|| {
            let summaries = self.shared_sessions()?;
            let required = Required::by(query);
            let mut hits = Vec::new();
            let mut truncated = false;
            for summary in summaries.iter().filter(|s| !s.archived && s.has_messages) {
                if cancel.load(Ordering::Acquire) {
                    return Ok((Vec::new(), false));
                }
                let original = self.persisted_session_id(summary.id)?;
                let indexed = self.shared_indexed(&original)?;
                if indexed
                    && !self.any_indexed_block(&original, |raw| required.met_by(raw, &cancel))?
                {
                    continue;
                }
                // Each projected block starts on a message boundary. Keep the
                // absolute offset (including metadata) for reveal/search, but
                // never accumulate a whole second transcript of projected rows.
                let mut offset = 0;
                let visit = |block: Value| -> Result<bool, String> {
                    if cancel.load(Ordering::Acquire) {
                        return Ok(false);
                    }
                    let rows = blocks::project(std::slice::from_ref(&block))?;
                    let mut ix = 0;
                    while ix < rows.len() {
                        let from = ix;
                        let mut text = String::new();
                        loop {
                            let body = &rows[ix].text;
                            let mut end = body
                                .len()
                                .min((2 * 1024 * 1024usize).saturating_sub(text.len()));
                            while !body.is_char_boundary(end) {
                                end -= 1;
                            }
                            text.push_str(&body[..end]);
                            truncated |= end < body.len();
                            ix += 1;
                            if ix == rows.len() || rows[ix].first {
                                break;
                            }
                            if cancel.load(Ordering::Acquire) {
                                return Ok(false);
                            }
                        }
                        if let Some(hit) = crate::search::message_hit(
                            summary,
                            offset + from,
                            &rows[from].role,
                            &text,
                            query,
                            false,
                        ) {
                            hits.push(hit);
                        }
                        if hits.len() >= 400 {
                            truncated = true;
                            return Ok(false);
                        }
                    }
                    offset += rows.len();
                    Ok(true)
                };
                if indexed {
                    self.visit_indexed_blocks(&original, 0, i64::MAX, visit)?;
                } else {
                    let met = |raw: &str| required.met_by(raw, &cancel);
                    self.shared_visit_blob(summary.id, &original, met, visit)?;
                }
                if hits.len() >= 400 {
                    break;
                }
            }
            hits.extend(crate::search::titles(&summaries, query));
            Ok((hits, truncated))
        })();
        sql(self.conn.progress_handler(0, None::<fn() -> bool>))?;
        if cancel.load(Ordering::Acquire) {
            Ok((Vec::new(), false))
        } else {
            result
        }
    }
    pub(crate) fn shared_follow_ups(&self, id: i64) -> Result<crate::follow_up::State, String> {
        let queue = self.shared_queue(id)?;
        let shared = self.shared.as_ref().unwrap();
        if !shared.read_only {
            let _ = self.shared_agree_queue(id, &queue);
        }
        shared.queues.borrow_mut().insert(id, queue.text.clone());
        let paused = queue.status() == "paused";
        let messages = queue.messages()?.iter().map(follow_up).collect();
        let (mut state, draft_behind) = match queue.record {
            Some(record) => (record.state, record.draft_behind),
            None => (self.shared_legacy_follow_ups(id)?, false),
        };
        shared
            .follow_ups
            .borrow_mut()
            .entry(id)
            .or_default()
            .current = Some(state.revision);
        state.messages = messages;
        if !draft_behind {
            state.draft = self.shared_saved_draft(id)?.map(|(block, at)| {
                let mut draft = follow_up(&block);
                draft.at = at;
                draft
            });
        }
        state.paused = paused || !state.messages.is_empty();
        Ok(state)
    }
    /// What versions before `session_follow_up` kept beside the history. Only
    /// its revision still matters, once.
    fn shared_legacy_follow_ups(&self, id: i64) -> Result<crate::follow_up::State, String> {
        Ok(self
            .shared_setting(&format!("follow-up:{id}"))?
            .map(|raw| parse(&raw))
            .transpose()?
            .unwrap_or_default())
    }
    /// Save the queue, the draft and their revision in one commit. They are
    /// stored in the sidecar: one of these columns would rewrite the desktop's
    /// whole record, history included. The desktop's own copy follows at once
    /// if its record is short or the draft, which is part of the history,
    /// changed. Otherwise it follows with the history's next save.
    pub(crate) fn shared_save_follow_ups(
        &self,
        id: i64,
        state: &crate::follow_up::State,
    ) -> Result<(), String> {
        self.shared_writable()?;
        // Holding the lock keeps another window from saving either copy
        // between these checks and the commits.
        let tx = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let queue = self.shared_queue(id)?;
        let revision = match &queue.record {
            Some(record) => record.state.revision,
            None => self.shared_legacy_follow_ups(id)?.revision,
        };
        let shared = self.shared.as_ref().unwrap();
        let seen = shared
            .follow_ups
            .borrow()
            .get(&id)
            .copied()
            .unwrap_or_default();
        // This store's own saves can finish out of order: a newer one already
        // has everything in this one.
        if revision > state.revision && seen.saved == Some(revision) {
            return Ok(());
        }
        // Anything else newer, or not what the view continues, is another
        // window's. Saving over it would drop its changes, and reporting this
        // one as saved would drop ours.
        if revision > state.revision
            || seen.current.is_some_and(|current| current != revision)
            || shared
                .queues
                .borrow()
                .get(&id)
                .is_some_and(|expected| *expected != queue.text)
        {
            return Err("The message queue changed in another window. Reopen it before saving; its data was preserved.".into());
        }
        let saved_draft = self.shared_checked_draft(id)?;
        let old = queue.messages()?;
        let messages = state
            .messages
            .iter()
            .map(|m| {
                let mut value = old
                    .iter()
                    .find(|v| v["id"].as_str() == Some(&m.id))
                    .cloned()
                    .unwrap_or(json!({}));
                update_follow_up(&mut value, m);
                value
            })
            .collect::<Vec<_>>();
        let next = encode(&messages)?;
        let draft_changed = match (&state.draft, &saved_draft) {
            (None, None) => false,
            (Some(draft), Some((block, at))) => draft.at != *at || draft_differs(block, draft),
            _ => true,
        };
        let saved = SeenFollowUps {
            current: Some(state.revision),
            saved: Some(state.revision),
        };
        let sidecar = self.shared_queue_db()?;
        let rest = encode(&crate::follow_up::State {
            revision: state.revision,
            messages: Vec::new(),
            paused: state.paused,
            draft: state.draft.clone(),
        })?;
        if let Some(conn) = sidecar {
            sql(conn.execute(
                "INSERT INTO session_follow_up(session_id,revision,state_json,queue_json,
                   shared_json,draft_behind,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(session_id) DO UPDATE SET revision=excluded.revision,
                   state_json=excluded.state_json,queue_json=excluded.queue_json,
                   shared_json=excluded.shared_json,draft_behind=excluded.draft_behind,
                   updated_at=excluded.updated_at",
                params![
                    id,
                    i64::try_from(state.revision).unwrap_or(i64::MAX),
                    rest,
                    next,
                    queue.raw,
                    draft_changed,
                    i64::try_from(crate::time::now_ms()).unwrap_or(i64::MAX)
                ],
            ))?;
            shared.follow_ups.borrow_mut().insert(id, saved);
        }
        if sidecar.is_none() || draft_changed || self.shared_record_is_short(id)? {
            let stored = self
                .shared_store_follow_ups(id, state, &next, draft_changed)
                .and_then(|revision| {
                    sql(tx.commit())?;
                    Ok(revision)
                });
            match (stored, sidecar) {
                (Ok(revision), _) => {
                    if draft_changed || next != queue.raw {
                        // If this fails, the sidecar's equal copies are read,
                        // and the next load finds that the queues agree.
                        let _ = self.shared_follow_ups_exported(
                            id,
                            state.revision,
                            (rest.as_str(), next.as_str()),
                            &next,
                        );
                    }
                    if let Some(revision) = revision {
                        self.shared_history_saved(id, revision);
                    }
                }
                // Already saved above; only the desktop's copy is behind.
                (Err(_), Some(_)) => {}
                (Err(error), None) => return Err(error),
            }
        }
        shared.queues.borrow_mut().insert(id, next);
        if sidecar.is_none() {
            self.shared_save_setting(&format!("follow-up:{id}"), &encode(state)?)?;
            shared.follow_ups.borrow_mut().insert(id, saved);
        }
        Ok(())
    }
    /// The desktop's record now has the draft of this `saved` row, and `queue`.
    /// Only that row says so: another window may already have saved a newer
    /// draft over it that the desktop's record does not have.
    fn shared_follow_ups_exported(
        &self,
        id: i64,
        revision: u64,
        saved: (&str, &str),
        queue: &str,
    ) -> Result<(), String> {
        if let Some(conn) = self.shared_queue_db()? {
            sql(conn.execute(
                "UPDATE session_follow_up SET queue_json=?5,shared_json=?5,draft_behind=0
                 WHERE session_id=?1 AND revision=?2 AND state_json=?3 AND queue_json=?4",
                params![
                    id,
                    i64::try_from(revision).unwrap_or(i64::MAX),
                    saved.0,
                    saved.1,
                    queue
                ],
            ))?;
        }
        Ok(())
    }
    /// Write both to the desktop's record, inside the caller's transaction.
    /// Returns the history's revision if its draft had to change.
    fn shared_store_follow_ups(
        &self,
        id: i64,
        state: &crate::follow_up::State,
        queue: &str,
        draft_changed: bool,
    ) -> Result<Option<HistoryRevision>, String> {
        let fields = vec![
            ("queued_messages_json", json!(queue)),
            (
                "queue_status",
                json!(if state.paused { "paused" } else { "active" }),
            ),
        ];
        if !draft_changed {
            self.shared_patch(id, &fields)?;
            return Ok(None);
        }
        let mut blocks = self.shared_blocks(id)?;
        let old_draft = blocks.iter().find(|b| b["draft"] == true).cloned();
        blocks.retain(|b| b["draft"] != true);
        if let Some(draft) = &state.draft {
            let mut value = old_draft
                .filter(|v| v["id"].as_str() == Some(&draft.id))
                .unwrap_or(json!({"id":draft.id,"role":"user","draft":true}));
            update_follow_up(&mut value, draft);
            let mut at = blocks.len();
            let mut row = 0;
            for (ix, block) in blocks.iter().enumerate() {
                if row >= draft.at {
                    at = ix;
                    break;
                }
                row += blocks::project(std::slice::from_ref(block))?.len();
            }
            blocks.insert(at, value);
        }
        self.shared_store_blocks_with_fields(id, &blocks, fields)?;
        Ok(Some(HistoryRevision::of(&blocks)))
    }
    /// Bring the desktop's copy of the queue and the draft up to date. The queue
    /// otherwise waits for the history's next save, which an idle conversation
    /// may never have, and a draft that could not be written waits for its next
    /// change. Returns whether anything was behind. An error leaves what could
    /// not be written saved here, and only here.
    pub(crate) fn shared_export_follow_ups(&self, id: i64) -> Result<bool, String> {
        self.shared_writable()?;
        if self
            .shared_queue_record(id)?
            .is_some_and(|record| record.draft_behind)
        {
            return self.shared_export_draft(id).map_err(|error| {
                // The queue does not depend on the history.
                let _ = self.shared_export_queue(id);
                format!("The saved draft is not in the conversation yet: {error}")
            });
        }
        self.shared_export_queue(id)
    }
    /// Write a draft that is not in the history yet, and the queue with it.
    fn shared_export_draft(&self, id: i64) -> Result<bool, String> {
        let tx = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let queue = self.shared_queue(id)?;
        let Some(record) = queue.record.as_ref().filter(|record| record.draft_behind) else {
            // Another window wrote it meanwhile.
            return Ok(false);
        };
        // Not onto a history that changed since this store's view loaded it.
        self.shared_checked_draft(id)?;
        let mut state = record.state.clone();
        if let Some(draft) = &state.draft {
            if self.shared_delivered(id, &draft.id)? {
                state.draft = None;
            }
        }
        let revision = self.shared_store_follow_ups(id, &state, &queue.text, true)?;
        sql(tx.commit())?;
        // If this fails, the same draft is written once more.
        let _ = self.shared_follow_ups_exported(
            id,
            record.state.revision,
            (record.saved.as_str(), record.queue.as_str()),
            &queue.text,
        );
        if let Some(revision) = revision {
            self.shared_history_saved(id, revision);
        }
        Ok(true)
    }
    fn shared_export_queue(&self, id: i64) -> Result<bool, String> {
        let tx = sql(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ))?;
        let Some(queue) = self.shared_queue_behind(id)? else {
            return Ok(false);
        };
        self.shared_patch(
            id,
            &[
                ("queue_status", json!(queue.status())),
                ("queued_messages_json", Value::String(queue.text)),
            ],
        )?;
        sql(tx.commit())?;
        self.shared_queue_agreed(id);
        Ok(true)
    }
    /// The sidecar, once it has the queue table. An older version's has none.
    fn shared_queue_db(&self) -> Result<Option<&Connection>, String> {
        self.shared_side_table("session_follow_up")
    }
    fn shared_queue_record(&self, id: i64) -> Result<Option<QueueRecord>, String> {
        let Some(conn) = self.shared_queue_db()? else {
            return Ok(None);
        };
        let record = sql(conn
            .query_row(
                "SELECT state_json,queue_json,shared_json,draft_behind
                 FROM session_follow_up WHERE session_id=?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                },
            )
            .optional())?;
        record
            .map(
                |(state, queue, shared, draft_behind)| -> Result<_, String> {
                    Ok(QueueRecord {
                        state: parse(&state)?,
                        saved: state,
                        queue,
                        shared,
                        draft_behind,
                    })
                },
            )
            .transpose()
    }
    /// The current queue. Reading it records nothing: a validation must leave
    /// the guard of the view that is being validated alone.
    fn shared_queue(&self, id: i64) -> Result<Queue, String> {
        let fields = format!(
            "{},{}",
            self.shared_field("queued_messages_json", "'[]'"),
            self.shared_field("queue_status", "NULL")
        );
        let (raw, status) = sql(self.conn.query_row(
            &format!("SELECT {fields} FROM sessions WHERE id=?1"),
            [self.persisted_session_id(id)?],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        ))?;
        Queue::new(raw, status, self.shared_queue_record(id)?)
    }
    /// The current queue, if the desktop's copy is older.
    fn shared_queue_behind(&self, id: i64) -> Result<Option<Queue>, String> {
        // Reading the desktop's copy can mean walking a long record.
        if self
            .shared_queue_record(id)?
            .is_none_or(|record| record.queue == record.shared)
        {
            return Ok(None);
        }
        Ok(Some(self.shared_queue(id)?).filter(Queue::behind))
    }
    /// Once the desktop's record holds the whole queue, that copy is what its
    /// later changes are compared with. Compared with an older one, a message
    /// that the desktop app or an older version withdrew would look like a new
    /// one of ours and come back. A crash before this leaves two equal queues,
    /// which the next load recognises.
    fn shared_queue_agreed(&self, id: i64) {
        let agree = || -> Result<(), String> {
            // Reading the desktop's copy can mean walking a long record.
            if self
                .shared_queue_record(id)?
                .is_some_and(|record| record.queue != record.shared)
            {
                self.shared_agree_queue(id, &self.shared_queue(id)?)?;
            }
            Ok(())
        };
        let _ = agree();
    }
    /// The same for a queue just read. It writes only if that is news, and not
    /// over anything another window saved meanwhile.
    fn shared_agree_queue(&self, id: i64, queue: &Queue) -> Result<(), String> {
        let Some(record) = queue
            .record
            .as_ref()
            .filter(|record| !queue.behind() && record.shared != queue.raw)
        else {
            return Ok(());
        };
        if let Some(conn) = self.shared_queue_db()? {
            sql(conn.execute(
                "UPDATE session_follow_up SET queue_json=?2,shared_json=?2
                 WHERE session_id=?1 AND revision=?3 AND queue_json=?4 AND shared_json=?5",
                params![
                    id,
                    queue.raw,
                    i64::try_from(record.state.revision).unwrap_or(i64::MAX),
                    record.queue,
                    record.shared
                ],
            ))?;
        }
        Ok(())
    }
    /// The history now records a message as accepted, and the desktop's queue
    /// has dropped it in the same commit.
    fn shared_queue_accepted(&self, id: i64, old: &str, next: String) {
        if let Ok(Some(conn)) = self.shared_queue_db() {
            // If this fails, comparing both copies still drops the message,
            // and its receipt in the history keeps it from being sent again.
            let _ = conn.execute(
                "UPDATE session_follow_up SET queue_json=?3,shared_json=?3
                 WHERE session_id=?1 AND queue_json=?2",
                params![id, old, next],
            );
        }
        let shared = self.shared.as_ref().unwrap();
        shared.queues.borrow_mut().insert(id, next);
    }
    /// Whether updating a column of this record costs little.
    fn shared_record_is_short(&self, id: i64) -> Result<bool, String> {
        sql(self.conn.query_row(
            "SELECT octet_length(blocks_json)<=?2 FROM sessions WHERE id=?1",
            params![self.persisted_session_id(id)?, SHORT_RECORD],
            |row| row.get(0),
        ))
    }
    /// The draft in the history and the display row it precedes.
    fn shared_saved_draft(&self, id: i64) -> Result<Option<(Value, usize)>, String> {
        // Most conversations have no saved draft; do not decode them to see that.
        let original = self.persisted_session_id(id)?;
        if !self.shared_indexed(&original)? && !self.shared_blob_mentions(&original, "\"draft\"")? {
            return Ok(None);
        }
        let mut draft = None;
        let mut position = 0;
        self.shared_visit_blocks(id, |block| {
            if block["draft"] == true {
                draft = Some(block);
                return Ok(false);
            }
            position += 1;
            Ok(true)
        })?;
        let Some(draft) = draft else {
            return Ok(None);
        };
        let mut row = 0;
        self.shared_visit_blocks(id, |block| {
            if position == 0 {
                return Ok(false);
            }
            position -= 1;
            row += blocks::project(std::slice::from_ref(&block))?.len();
            Ok(true)
        })?;
        Ok(Some((draft, row)))
    }
    /// The same, after making sure that the history is still the one this
    /// store's view shows. Only a history that changed since is read again.
    fn shared_checked_draft(&self, id: i64) -> Result<Option<(Value, usize)>, String> {
        let shared = self.shared.as_ref().unwrap();
        let version = (self.shared_data_version()?, self.shared_history_epoch(id));
        let revision = shared.snapshots.borrow().get(&id).copied();
        let checked = shared
            .drafts
            .borrow()
            .get(&id)
            .filter(|checked| checked.version == version)
            .cloned();
        // A streaming turn moves the revision without touching the history.
        let unchanged = revision.is_none()
            || checked
                .as_ref()
                .is_some_and(|checked| checked.revision == revision)
            || self.shared_tail_serves(id, &[])?;
        if !unchanged {
            let mut digest = HistoryRevision::start();
            let mut count = 0;
            self.shared_visit_blocks(id, |block| {
                count += 1;
                HistoryRevision::push(&mut digest, &block);
                Ok(true)
            })?;
            if revision != Some(HistoryRevision::finish(digest, count)) {
                return Err("This conversation changed in another window. Reopen it before saving; its data was preserved.".into());
            }
        }
        let draft = match checked {
            Some(checked) => checked.draft,
            None => self.shared_saved_draft(id)?,
        };
        shared.drafts.borrow_mut().insert(
            id,
            CheckedDraft {
                version,
                revision,
                draft: draft.clone(),
            },
        );
        Ok(draft)
    }
}

/// Updating a column of a longer record is put off; see `shared_save_follow_ups`.
const SHORT_RECORD: i64 = 256 * 1024;

#[derive(Clone)]
struct CheckedDraft {
    /// `data_version` and epoch: no other or own write of the history since.
    version: (i64, u64),
    revision: Option<HistoryRevision>,
    draft: Option<(Value, usize)>,
}

/// See `Shared::follow_ups`.
#[derive(Clone, Copy, Default)]
struct SeenFollowUps {
    current: Option<u64>,
    saved: Option<u64>,
}

/// A row of `session_follow_up`.
struct QueueRecord {
    /// Without its messages.
    state: crate::follow_up::State,
    /// The same as it is stored, to recognise the row by.
    saved: String,
    /// The messages, with every field the desktop app gave them.
    queue: String,
    /// The last copy that this version knows the desktop had. Anything else
    /// there, except `queue` itself, was saved by another program later.
    shared: String,
    /// The draft is not in the history yet.
    draft_behind: bool,
}

/// A conversation's message queue, from both databases.
struct Queue {
    /// The desktop's copy.
    raw: String,
    raw_status: Option<String>,
    record: Option<QueueRecord>,
    /// The current queue.
    text: String,
}
impl Queue {
    fn new(
        raw: String,
        raw_status: Option<String>,
        record: Option<QueueRecord>,
    ) -> Result<Self, String> {
        let text = match &record {
            None => raw.clone(),
            Some(record) if raw == record.queue || raw == record.shared => record.queue.clone(),
            Some(record) => Self::merge(&raw, record)?,
        };
        Ok(Self {
            raw,
            raw_status,
            record,
            text,
        })
    }
    /// The desktop app or an older version changed its copy while ours had
    /// changes too. Keep both, and never bring back a message either removed.
    fn merge(raw: &str, record: &QueueRecord) -> Result<String, String> {
        fn find<'a>(list: &'a [Value], message: &Value) -> Option<&'a Value> {
            list.iter().find(|other| other["id"] == message["id"])
        }
        let theirs: Vec<Value> = parse(raw)?;
        let ours: Vec<Value> = parse(&record.queue)?;
        let base: Vec<Value> = parse(&record.shared)?;
        let mut merged = Vec::new();
        for message in &theirs {
            if find(&base, message) == Some(message) {
                merged.extend(find(&ours, message).cloned());
            } else {
                merged.push(message.clone());
            }
        }
        for message in &ours {
            if find(&theirs, message).is_none() && find(&base, message).is_none() {
                merged.push(message.clone());
            }
        }
        encode(&merged)
    }
    fn messages(&self) -> Result<Vec<Value>, String> {
        parse(&self.text)
    }
    fn behind(&self) -> bool {
        self.text != self.raw
    }
    fn status(&self) -> &'static str {
        let paused = match &self.record {
            Some(record) if self.behind() => record.state.paused,
            _ => self.raw_status.as_deref() == Some("paused"),
        };
        if paused {
            "paused"
        } else {
            "active"
        }
    }
}

/// Whether saving `message` would change what its stored block says.
fn draft_differs(block: &Value, message: &crate::follow_up::Message) -> bool {
    block["id"].as_str() != Some(&message.id)
        || block["text"].as_str() != Some(&message.text)
        || block["preparedPrompt"].as_str() != message.prepared_prompt.as_deref()
        || (message.mode.is_some() && block["intent"].as_str() != message.mode.as_deref())
        || (message.error.is_some() && block["error"].as_str() != message.error.as_deref())
        || (block["attachments"].is_null() && !message.attachments.is_empty())
}
fn follow_up(value: &Value) -> crate::follow_up::Message {
    crate::follow_up::Message {
        id: value["id"].as_str().unwrap_or("").into(),
        text: value["text"].as_str().unwrap_or("").into(),
        prepared_prompt: value["preparedPrompt"].as_str().map(str::to_owned),
        attachments: value["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["path"].as_str())
            .map(PathBuf::from)
            .collect(),
        mode: value["intent"].as_str().map(str::to_owned),
        error: value["error"].as_str().map(str::to_owned),
        ..Default::default()
    }
}
fn update_follow_up(value: &mut Value, message: &crate::follow_up::Message) {
    value["id"] = json!(message.id);
    value["text"] = json!(message.text);
    value["preparedPrompt"] = json!(message.prepared_prompt);
    if let Some(mode) = &message.mode {
        value["intent"] = json!(mode);
    }
    if let Some(error) = &message.error {
        value["error"] = json!(error);
    }
    if value["attachments"].is_null() {
        value["attachments"]=json!(message.attachments.iter().map(|p|json!({"id":p.to_string_lossy(),"path":p,"name":p.file_name().unwrap_or_default().to_string_lossy(),
            "mimeType":"application/octet-stream","kind":"file","size":std::fs::metadata(p).map(|m|m.len()).unwrap_or(0)})).collect::<Vec<_>>());
    }
}
