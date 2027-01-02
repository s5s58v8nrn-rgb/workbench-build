use crate::i18n::{message_label, t, tf};
use monocode_core::agent::{Approval, Control, Settings};
use monocode_core::{
    provider::{self, Event, Kind, Request},
    store::{Session, Store},
    transcript::{Row, Transcript},
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
pub(crate) const EMPTY_TURN: &str = "The provider ended the turn without replying.";
pub(crate) const EARLY_EXIT: &str = "The provider exited before completing the turn.";
pub(crate) const PARTIAL_EXIT: &str = "The provider exited before completing the turn. The response so far is available above.";

pub(crate) fn interrupted(status: &str) -> bool {
    matches!(status, EMPTY_TURN | EARLY_EXIT | PARTIAL_EXIT)
}

pub(crate) fn turn_has_output(rows: &[Row]) -> bool {
    rows.iter().any(|row| {
        (matches!(row.role.as_str(), "assistant" | "visual" | "mono-card")
            && !row.text.trim().is_empty())
            || (row.role == "tool"
                && serde_json::from_str::<monocode_core::tool::ToolCall>(&row.text).is_ok_and(|tool| {
                    tool.name != monocode_core::tool::HANDOFF
                        && tool.state == monocode_core::tool::ToolState::Completed
                }))
    })
}

fn settle_reply(result: Result<(), String>, rows: &[Row]) -> Result<(), String> {
    match result {
        Ok(()) if !turn_has_output(rows) => Err(EMPTY_TURN.into()),
        Err(error) if error.starts_with("Provider exited before completing the turn.") => {
            Err(if turn_has_output(rows) { PARTIAL_EXIT } else { EARLY_EXIT }.into())
        }
        result => result,
    }
}
fn missing_binary_message(kind: Kind) -> String {
    // Core supplies the platform-specific binary name and install instructions.
    let hint = kind.unavailable_hint();
    let translated = hint
        .strip_suffix(". Install it, or restart MonoCode if it is already installed.")
        .and_then(|message| {
            if let Some(name) = message.strip_suffix(" not found") {
                return Some(tf("error.cli_missing", &[("name", name)]));
            }
            let (name, install) = message.strip_suffix("`)")?.split_once(" not found (`")?;
            let install = if kind == Kind::Hermes {
                t("error.cli_hermes_install")
            } else {
                install
            };
            Some(tf(
                "error.cli_missing_install",
                &[("name", name), ("install", install)],
            ))
        })
        .unwrap_or(hint);
    tf(
        "error.cli_binary_path",
        &[
            ("hint", &translated),
            (
                "variable",
                &format!("MONOCODE_{}_BINARY", kind.id().to_uppercase()),
            ),
        ],
    )
}

pub(crate) mod contributions;
#[cfg(all(test, unix))]
mod follow_up_tests;
mod handoff;
#[cfg(all(test, unix))]
mod handoff_tests;
mod persistence;
pub(crate) mod remote;
mod visual_discovery;
#[cfg(all(test, unix))]
mod visual_tests;
use persistence::PendingSave;
pub(crate) use persistence::read as read_store;
pub(crate) type Database = Arc<Mutex<Store>>;

pub(super) trait TranscriptWindow {
    fn base(&self) -> usize;
    fn rows(&self) -> &[Row];
}

impl TranscriptWindow for Transcript {
    fn base(&self) -> usize {
        0
    }

    fn rows(&self) -> &[Row] {
        &self.rows
    }
}

/// Active turn transcript buffer with an absolute base row offset so prior
/// historical turns can be dropped right after prompt assembly (O-M2).
#[derive(Default)]
pub(super) struct ActiveTranscript {
    base: usize,
    transcript: Transcript,
}

impl TranscriptWindow for ActiveTranscript {
    fn base(&self) -> usize {
        self.base
    }

    fn rows(&self) -> &[Row] {
        &self.transcript.rows
    }
}

impl ActiveTranscript {
    pub(super) fn from_loaded(transcript: Transcript) -> Self {
        Self {
            base: 0,
            transcript,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.base + self.transcript.rows.len()
    }

    pub(super) fn last(&self) -> Option<&Row> {
        self.transcript.rows.last()
    }

    pub(super) fn begin(&mut self, role: &str) -> usize {
        self.base + self.transcript.begin(role)
    }

    pub(super) fn append(&mut self, text: &str) -> usize {
        self.base + self.transcript.append(text)
    }

    pub(super) fn attach_files(&mut self, paths: &[std::path::PathBuf]) {
        self.transcript.attach_files(paths);
    }

    pub(super) fn row_mut(&mut self, absolute: usize) -> &mut Row {
        &mut self.transcript.rows[absolute - self.base]
    }

    pub(super) fn slice_from(&self, absolute: usize) -> &[Row] {
        &self.transcript.rows[absolute - self.base..]
    }

    pub(super) fn slice_from_mut(&mut self, absolute: usize) -> &mut [Row] {
        &mut self.transcript.rows[absolute - self.base..]
    }

    pub(super) fn prefix(&self, absolute: usize) -> &[Row] {
        debug_assert_eq!(self.base, 0);
        &self.transcript.rows[..absolute - self.base]
    }

    pub(super) fn latest_turn_key(&self) -> usize {
        self.transcript
            .rows
            .iter()
            .rposition(Row::is_prompt)
            .map_or(self.base, |at| self.base + at + 1)
    }

    /// Release all rows strictly before `absolute` and their backing buffer.
    pub(super) fn drop_before(&mut self, absolute: usize) {
        let count = absolute
            .saturating_sub(self.base)
            .min(self.transcript.rows.len());
        if count > 0 {
            let kept = self.transcript.rows.split_off(count);
            self.transcript.rows = kept;
            self.base += count;
        }
    }
}

/// Tracks changed row indices within a turn without forcing an early in-place
/// tool update to copy or rewrite the entire unchanged suffix behind it (O-L2).
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct RowDelta {
    sparse: std::collections::BTreeSet<usize>,
    tail: Option<usize>,
}

impl RowDelta {
    pub(super) fn is_empty(&self) -> bool {
        self.sparse.is_empty() && self.tail.is_none()
    }

    pub(super) fn clear(&mut self) {
        self.sparse.clear();
        self.tail = None;
    }

    pub(super) fn mark_row(&mut self, row: usize) {
        if self.tail.is_none_or(|from| row < from) {
            self.sparse.insert(row);
        }
    }

    pub(super) fn mark_tail(&mut self, from: usize) {
        let next = self.tail.map_or(from, |old| old.min(from));
        self.tail = Some(next);
        self.sparse.retain(|&ix| ix < next);
    }

    pub(super) fn patches<'a>(
        &self,
        transcript: &'a impl TranscriptWindow,
    ) -> Vec<(usize, &'a [Row])> {
        self.patches_with_tail(transcript, None)
    }

    pub(super) fn patches_with_tail<'a>(
        &self,
        transcript: &'a impl TranscriptWindow,
        extra_tail: Option<usize>,
    ) -> Vec<(usize, &'a [Row])> {
        let base = transcript.base();
        let rows = transcript.rows();
        let total = base + rows.len();
        let mut tail_start = match (self.tail, extra_tail) {
            (Some(a), Some(b)) => Some(a.min(b).min(total)),
            (Some(a), None) | (None, Some(a)) => Some(a.min(total)),
            (None, None) => None,
        };
        let limit = tail_start.unwrap_or(total);
        let mut patches = Vec::new();
        let mut run: Option<(usize, usize)> = None;
        for &ix in &self.sparse {
            if ix >= limit {
                break;
            }
            debug_assert!(ix >= base);
            match run {
                Some((start, end)) if ix == end => run = Some((start, end + 1)),
                Some((start, end)) => {
                    patches.push((start, &rows[start - base..end - base]));
                    run = Some((ix, ix + 1));
                }
                None => run = Some((ix, ix + 1)),
            }
        }
        if let Some((start, end)) = run {
            if tail_start == Some(end) {
                tail_start = Some(start);
            } else {
                patches.push((start, &rows[start - base..end - base]));
            }
        }
        if let Some(start) = tail_start
            && start < total
        {
            debug_assert!(start >= base);
            patches.push((start, &rows[start - base..]));
        }
        patches
    }

    fn single_span(&self, transcript: &impl TranscriptWindow) -> (usize, Vec<Row>) {
        let patches = self.patches(transcript);
        let Some(&(first_start, first_rows)) = patches.first() else {
            return (transcript.base() + transcript.rows().len(), Vec::new());
        };
        if patches.len() == 1 {
            return (first_start, first_rows.to_vec());
        }
        let &(last_start, last_rows) = patches.last().unwrap();
        let base = transcript.base();
        let end = last_start + last_rows.len();
        (
            first_start,
            transcript.rows()[first_start - base..end - base].to_vec(),
        )
    }
}

struct TurnInput {
    summary: Session,
    prompt: String,
    settings: Settings,
}
pub(crate) struct Update {
    pub(crate) worktree_cwd: Option<String>,
    pub(crate) commands: Option<Vec<provider::NativeCommand>>,
    pub(crate) provider_turn_id: Option<String>,
    pub(crate) turn_ready: bool,
    pub(crate) follow_up_delivered: Vec<String>,
    pub(crate) follow_up_errors: Vec<(String, String)>,
    pub(crate) delivered: Option<String>,
    pub(crate) start: usize,
    pub(crate) rows: Vec<Row>,
    pub(crate) provider_id: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) config_model: Option<String>,
    pub(crate) config_settings: Option<std::collections::HashMap<String, String>>,
    /// A title the host changed since the last update; never written back.
    pub(crate) title: Option<String>,
    pub(crate) context: Option<monocode_core::context::Usage>,
    pub(crate) metrics: Option<monocode_core::agent::TurnMetrics>,
    pub(crate) usage_limit: Option<monocode_core::usage::Limit>,
    /// The tasks a yielded turn still waits on, when that changed.
    pub(crate) background: Option<Vec<provider::BackgroundTask>>,
    /// Tools running out of sight of the transcript, when that changed.
    pub(crate) tool_waits: Option<Vec<provider::ToolWait>>,
    pub(crate) approvals: Vec<Approval>,
    pub(crate) approvals_resolved: Vec<String>,
    pub(crate) questions: Vec<monocode_core::agent::Question>,
    pub(crate) questions_resolved: Vec<String>,
    pub(crate) handoff: Option<Option<monocode_core::agent::Handoff>>,
    pub(crate) status: String,
    pub(crate) finished: bool,
    /// The final update of a local turn whose rows (including its error row)
    /// were written to storage: the history can be released and reloaded.
    pub(crate) history_saved: bool,
}

impl Update {
    fn rows_only(start: usize, rows: Vec<Row>, status: String) -> Self {
        Self {
            worktree_cwd: None,
            commands: None,
            provider_turn_id: None,
            turn_ready: false,
            follow_up_delivered: Vec::new(),
            follow_up_errors: Vec::new(),
            delivered: None,
            start,
            rows,
            provider_id: None,
            model: None,
            config_model: None,
            config_settings: None,
            title: None,
            context: None,
            metrics: None,
            usage_limit: None,
            background: None,
            tool_waits: None,
            approvals: Vec::new(),
            approvals_resolved: Vec::new(),
            questions: Vec::new(),
            questions_resolved: Vec::new(),
            handoff: None,
            status,
            finished: false,
            history_saved: false,
        }
    }

    pub(crate) fn is_immediate(&self) -> bool {
        self.finished
            || self.title.is_some()
            || !self.approvals.is_empty()
            || !self.approvals_resolved.is_empty()
            || !self.questions.is_empty()
            || !self.questions_resolved.is_empty()
    }
}

/// Coalesces backlogged streaming updates within a single UI refresh cycle
/// without copying unchanged middle rows or dropping receipts/approvals (O-L3).
pub(crate) struct CoalescedUpdate {
    pub(crate) worktree_cwd: Option<String>,
    pub(crate) commands: Option<Vec<provider::NativeCommand>>,
    pub(crate) provider_turn_id: Option<String>,
    pub(crate) turn_ready: bool,
    pub(crate) follow_up_delivered: Vec<String>,
    pub(crate) follow_up_errors: Vec<(String, String)>,
    pub(crate) delivered: Vec<String>,
    pub(crate) patches: Vec<(usize, Vec<Row>)>,
    pub(crate) provider_id: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) config_model: Option<String>,
    pub(crate) config_settings: Option<std::collections::HashMap<String, String>>,
    pub(crate) title: Option<String>,
    pub(crate) context: Option<monocode_core::context::Usage>,
    pub(crate) metrics: Option<monocode_core::agent::TurnMetrics>,
    pub(crate) usage_limit: Option<monocode_core::usage::Limit>,
    pub(crate) background: Option<Vec<provider::BackgroundTask>>,
    pub(crate) tool_waits: Option<Vec<provider::ToolWait>>,
    pub(crate) approvals: Vec<Approval>,
    pub(crate) approvals_resolved: Vec<String>,
    pub(crate) questions: Vec<monocode_core::agent::Question>,
    pub(crate) questions_resolved: Vec<String>,
    pub(crate) handoff: Option<Option<monocode_core::agent::Handoff>>,
    pub(crate) status: String,
    pub(crate) finished: bool,
    pub(crate) history_saved: bool,
}

fn merge_row_patch(patches: &mut Vec<(usize, Vec<Row>)>, start: usize, rows: Vec<Row>) {
    if rows.is_empty() {
        return;
    }
    let end = start + rows.len();
    if let Some((last_start, last_rows)) = patches.last_mut() {
        let last_end = *last_start + last_rows.len();
        if start > last_end {
            patches.push((start, rows));
            return;
        }
        if start >= *last_start && start <= last_end {
            let offset = start - *last_start;
            let overlap = last_rows.len().saturating_sub(offset);
            let mut incoming = rows.into_iter();
            for existing in &mut last_rows[offset..offset + overlap] {
                if let Some(row) = incoming.next() {
                    *existing = row;
                } else {
                    break;
                }
            }
            last_rows.extend(incoming);
            return;
        }
    }
    let first = patches.partition_point(|(p_start, p_rows)| p_start + p_rows.len() < start);
    let mut last = first;
    while last < patches.len() && patches[last].0 <= end {
        last += 1;
    }
    if first == last {
        patches.insert(first, (start, rows));
        return;
    }
    if last == first + 1 {
        let (p_start, p_rows) = &mut patches[first];
        if start >= *p_start && end <= *p_start + p_rows.len() {
            let offset = start - *p_start;
            for (slot, row) in p_rows[offset..offset + rows.len()].iter_mut().zip(rows) {
                *slot = row;
            }
            return;
        }
    }
    let merged_start = start.min(patches[first].0);
    let merged_end = end.max(patches[last - 1].0 + patches[last - 1].1.len());
    let mut merged: Vec<Option<Row>> = vec![None; merged_end - merged_start];
    for (p_start, p_rows) in patches.drain(first..last) {
        let base = p_start - merged_start;
        for (offset, row) in p_rows.into_iter().enumerate() {
            merged[base + offset] = Some(row);
        }
    }
    let base = start - merged_start;
    for (offset, row) in rows.into_iter().enumerate() {
        merged[base + offset] = Some(row);
    }
    let merged_rows = merged
        .into_iter()
        .map(|row| row.expect("merged patch range must be contiguous"))
        .collect();
    patches.insert(first, (merged_start, merged_rows));
}

impl CoalescedUpdate {
    pub(crate) fn from_update(update: Update) -> Self {
        let mut batch = Self {
            worktree_cwd: None,
            commands: None,
            provider_turn_id: None,
            turn_ready: false,
            follow_up_delivered: Vec::new(),
            follow_up_errors: Vec::new(),
            delivered: Vec::new(),
            patches: Vec::new(),
            provider_id: None,
            model: None,
            config_model: None,
            config_settings: None,
            title: None,
            context: None,
            metrics: None,
            usage_limit: None,
            background: None,
            tool_waits: None,
            approvals: Vec::new(),
            approvals_resolved: Vec::new(),
            questions: Vec::new(),
            questions_resolved: Vec::new(),
            handoff: None,
            status: String::new(),
            finished: false,
            history_saved: false,
        };
        batch.merge(update);
        batch
    }

    pub(crate) fn merge(&mut self, next: Update) {
        let Update {
            worktree_cwd,
            commands,
            provider_turn_id,
            turn_ready,
            follow_up_delivered,
            follow_up_errors,
            delivered,
            start,
            rows,
            provider_id,
            model,
            config_model,
            config_settings,
            title,
            context,
            metrics,
            usage_limit,
            background,
            tool_waits,
            approvals,
            approvals_resolved,
            questions,
            questions_resolved,
            handoff,
            status,
            finished,
            history_saved,
        } = next;
        if worktree_cwd.is_some() {
            self.worktree_cwd = worktree_cwd;
        }
        if commands.is_some() {
            self.commands = commands;
        }
        if provider_turn_id.is_some() {
            self.provider_turn_id = provider_turn_id;
        }
        self.turn_ready |= turn_ready;
        self.follow_up_delivered.extend(follow_up_delivered);
        self.follow_up_errors.extend(follow_up_errors);
        if let Some(id) = delivered
            && !self.delivered.contains(&id)
        {
            self.delivered.push(id);
        }
        merge_row_patch(&mut self.patches, start, rows);
        if provider_id.is_some() {
            self.provider_id = provider_id;
        }
        if model.is_some() {
            self.model = model;
        }
        if config_model.is_some() {
            self.config_model = config_model;
        }
        if let Some(settings) = config_settings {
            self.config_settings
                .get_or_insert_with(std::collections::HashMap::new)
                .extend(settings);
        }
        if title.is_some() {
            self.title = title;
        }
        if context.is_some() {
            self.context = context;
        }
        if metrics.is_some() {
            self.metrics = metrics;
        }
        if usage_limit.is_some() {
            self.usage_limit = usage_limit;
        }
        if background.is_some() {
            self.background = background;
        }
        if tool_waits.is_some() {
            self.tool_waits = tool_waits;
        }
        self.approvals.extend(approvals);
        for id in approvals_resolved {
            self.approvals.retain(|approval| approval.id != id);
            self.approvals_resolved.push(id);
        }
        self.questions.extend(questions);
        for id in questions_resolved {
            self.questions.retain(|question| question.id != id);
            self.questions_resolved.push(id);
        }
        if handoff.is_some() {
            self.handoff = handoff;
        }
        self.status = status;
        if finished {
            self.finished = true;
            self.history_saved = history_saved;
        }
    }

    pub(crate) fn drain(first: Update, rx: &async_channel::Receiver<Update>) -> Self {
        let mut batch = Self::from_update(first);
        while !batch.finished && batch.title.is_none() {
            match rx.try_recv() {
                Ok(next) => batch.merge(next),
                Err(_) => break,
            }
        }
        batch
    }
}
fn publish(
    tx: &async_channel::Sender<Update>,
    cancel: &AtomicBool,
    mut update: Update,
) -> Result<(), String> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Stopped".into());
        }
        match tx.try_send(update) {
            Ok(()) => return Ok(()),
            Err(async_channel::TrySendError::Closed(_)) => return Err("Window closed".into()),
            Err(async_channel::TrySendError::Full(value)) => update = value,
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
pub(crate) fn locked(store: &Database) -> Result<std::sync::MutexGuard<'_, Store>, String> {
    match store.lock() {
        Ok(guard) => Ok(guard),
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            match guard.recover_after_poison() {
                Ok(()) => {
                    store.clear_poison();
                    Ok(guard)
                }
                Err(error) => {
                    log::error!("Native session store recovery failed after poison: {error}");
                    Err(format!("Native session store unavailable: {error}"))
                }
            }
        }
    }
}

pub(crate) fn run_turn(
    summary: Session,
    prompt: String,
    settings: Settings,
    controls: std::sync::mpsc::Receiver<Control>,
    store: Database,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<Update>,
) {
    if summary.cwd.starts_with("remote://") {
        remote::run(summary, prompt, settings, controls, store, cancel, tx);
        return;
    }
    run_turn_using(
        TurnInput {
            summary,
            prompt,
            settings,
        },
        controls,
        store,
        cancel,
        tx,
        provider::resolve,
    );
}

fn run_turn_using(
    input: TurnInput,
    controls: std::sync::mpsc::Receiver<Control>,
    store: Database,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<Update>,
    resolve_binary: impl FnOnce(Kind) -> Option<std::path::PathBuf>,
) {
    run_turn_with_checkpoints(
        input,
        controls,
        store,
        cancel,
        tx,
        resolve_binary,
        monocode_core::checkpoint::store(),
    );
}

fn run_turn_with_checkpoints(
    input: TurnInput,
    controls: std::sync::mpsc::Receiver<Control>,
    store: Database,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<Update>,
    resolve_binary: impl FnOnce(Kind) -> Option<std::path::PathBuf>,
    checkpoints: Option<&monocode_core::checkpoint::Store>,
) {
    let TurnInput {
        summary,
        prompt,
        mut settings,
    } = input;
    if settings.account.root.is_none() && settings.account.id != monocode_core::accounts::DEFAULT {
        settings.account.root = locked(&store)
            .ok()
            .and_then(|s| s.data_dir().map(std::path::Path::to_path_buf));
    }
    let source_account = settings.account.id.clone();
    let user_request = prompt.clone();
    let mut transcript = ActiveTranscript::default();
    let mut history_loaded = false;
    let (shared, db_path) = locked(&store)
        .map(|s| {
            (
                s.uses_monocode_schema(),
                Some(s.database_path().to_path_buf()),
            )
        })
        .unwrap_or((false, None));
    let edited_key = match db_path.filter(|p| p != std::path::Path::new(":memory:")) {
        Some(path) => EditedPathsKey::File(path, summary.id),
        None => EditedPathsKey::Memory(Arc::as_ptr(&store) as usize, summary.id),
    };
    let mut pending = PendingSave::new(shared, std::time::Instant::now());
    pending.own_context(&summary.provider, &source_account);
    let mut history_pin = None;
    let initial_message = settings.mono_message_id.clone();
    let mut initial_delivery = None;
    let mut accepted_messages = Vec::new();
    let mut provider_id = summary.provider_id.clone();
    let mut turn_start = 0;
    let mut turn_receipt: Option<(usize, monocode_core::agent::TurnInfo)> = None;
    let mut mono_fingerprint = None;
    let mut visual_introduction = None;
    let mut prepared_handoff = None;
    let mut handoff_accepted = false;
    // SessionReview's recorded turn: its project and id, once the baseline is taken.
    let mut checkpoint: Option<(String, String)> = None;
    let mut unprotected = false;
    let mut created_worktree = None;
    let mut context = locked(&store)
        .ok()
        .and_then(|s| s.context_usage(summary.id).ok().flatten())
        .unwrap_or_default();
    let mut usage_limit = None;
    let result = (|| {
        if let Some(reason) = locked(&store)?.edit_recovery_reason(summary.id)? {
            return Err(reason);
        }
        if settings.worktree_removed {
            return Err("Select a branch or worktree to continue this conversation.".into());
        }
        if settings.account.id != monocode_core::accounts::DEFAULT
            && !locked(&store)?
                .provider_accounts()?
                .exists(Kind::from_id(&summary.provider), &settings.account.id)
        {
            return Err(
                "This provider account was removed. Choose another account to continue.".into(),
            );
        }
        transcript = ActiveTranscript::from_loaded(persistence::load_history(&store, summary.id)?);
        history_pin = Some(persistence::HistoryPin::new(&store, summary.id)?);
        history_loaded = true;
        turn_start = transcript.len();
        settings.operator_enabled |= settings.operator;
        let mut persisted = settings.clone();
        persisted.handoff = None;
        // These modes belong to this turn, not the next composer draft.
        persisted.plan = false;
        persisted.operator = false;
        persisted.orchestrator = false;
        let start = transcript.begin(if settings.internal_message {
            "mono-system"
        } else {
            "user"
        });
        if let Some(at) = settings
            .turn_model
            .as_ref()
            .and_then(|turn| turn.started_at)
        {
            transcript.row_mut(start).sent_at = Some(at);
        }
        if settings.mono.is_some()
            && let Some(at) = settings.mono_sent_at
        {
            transcript.row_mut(start).sent_at = Some(at);
        }
        let started_at = transcript.row_mut(start).sent_at;
        transcript.append(&prompt);
        transcript.attach_files(&settings.attachments);
        // Show the working receipt while connecting, before the first token.
        transcript.begin("assistant");
        // Keep the already painted prompt in the failure replay even if saving
        // the turn's configuration fails before its first transcript write.
        pending.begin_initial(start, initial_message.clone());
        locked(&store)?.configure_agent(summary.id, &summary.provider, &persisted)?;
        persistence::save_rows(
            &store,
            summary.id,
            &[(start, transcript.slice_from(start))],
            settings.mono_message_id.as_deref(),
            false,
            |_| Ok(None),
        )?;
        pending.initial_saved();
        initial_delivery = initial_message.clone();
        let mut info =
            settings
                .turn_model
                .clone()
                .unwrap_or_else(|| monocode_core::agent::TurnInfo {
                    provider: summary.provider.clone(),
                    model_id: settings.model.clone(),
                    ..Default::default()
                });
        info.started_at = info.started_at.or(started_at);
        // The receipt's key follows all continuation rows of the prompt.
        let turn = transcript.latest_turn_key();
        persistence::save_turn_receipt(&store, summary.id, turn, info.clone())?;
        turn_receipt = Some((turn, info));
        let creating_worktree = settings.new_worktree && settings.worktree_cwd.is_none();
        publish(
            &tx,
            &cancel,
            Update {
                worktree_cwd: None,
                commands: None,
                provider_turn_id: None,
                turn_ready: false,
                follow_up_delivered: Vec::new(),
                follow_up_errors: Vec::new(),
                delivered: settings.mono_message_id.clone(),
                start,
                rows: transcript.slice_from(start).to_vec(),
                provider_id: None,
                model: None,
                config_model: None,
                config_settings: None,
                title: None,
                context: None,
                metrics: None,
                usage_limit: None,
                background: None,
                tool_waits: None,
                approvals: Vec::new(),
                approvals_resolved: Vec::new(),
                questions: Vec::new(),
                questions_resolved: Vec::new(),
                handoff: None,
                status: if creating_worktree {
                    "Creating worktree…"
                } else if settings.pending_provider_switch.is_some() {
                    "Preparing handoff…"
                } else {
                    "Connecting…"
                }
                .into(),
                finished: false,
                history_saved: false,
            },
        )?;
        if creating_worktree {
            let path = monocode_core::git::create_worktree(
                std::path::Path::new(&summary.cwd),
                settings.worktree_base.as_deref().unwrap_or("HEAD"),
                summary.id,
            )?;
            let cwd = path.to_string_lossy().into_owned();
            created_worktree = Some(cwd.clone());
            settings.worktree_cwd = Some(cwd.clone());
            settings.new_worktree = false;
            {
                let store = locked(&store)?;
                let mut persisted = store.agent_settings(summary.id)?.unwrap_or_default();
                persisted.worktree_cwd = Some(cwd.clone());
                persisted.new_worktree = false;
                store.save_agent_settings(summary.id, &persisted)?;
            }
            publish(
                &tx,
                &cancel,
                Update {
                    worktree_cwd: Some(cwd),
                    commands: None,
                    provider_turn_id: None,
                    turn_ready: false,
                    follow_up_delivered: Vec::new(),
                    follow_up_errors: Vec::new(),
                    delivered: None,
                    start: transcript.len(),
                    rows: Vec::new(),
                    provider_id: None,
                    model: None,
                    config_model: None,
                    config_settings: None,
                    title: None,
                    context: None,
                    metrics: None,
                    usage_limit: None,
                    background: None,
                    tool_waits: None,
                    approvals: Vec::new(),
                    approvals_resolved: Vec::new(),
                    questions: Vec::new(),
                    questions_resolved: Vec::new(),
                    handoff: None,
                    status: "Connecting…".into(),
                    finished: false,
                    history_saved: false,
                },
            )?;
        }
        if let Some(source) = settings.pending_provider_switch.take() {
            // The turn's first step: the outgoing model's recap can take a while.
            let mut transfer = monocode_core::tool::ToolCall::new(
                "provider-handoff",
                monocode_core::tool::HANDOFF,
            );
            let from = if source.model_label.is_empty() {
                Kind::from_id(&source.from).label()
            } else {
                source.model_label.as_str()
            };
            transfer.input = serde_json::json!({ "from": from }).to_string();
            let transfer_row = transcript.begin("tool");
            transcript.row_mut(transfer_row).text =
                serde_json::to_string(&transfer).map_err(|e| e.to_string())?;
            pending.changed(transfer_row);
            publish(
                &tx,
                &cancel,
                Update {
                    worktree_cwd: None,
                    commands: None,
                    provider_turn_id: None,
                    turn_ready: false,
                    follow_up_delivered: Vec::new(),
                    follow_up_errors: Vec::new(),
                    delivered: None,
                    start: transfer_row,
                    rows: transcript.slice_from(transfer_row).to_vec(),
                    provider_id: None,
                    model: None,
                    config_model: None,
                    config_settings: None,
                    title: None,
                    context: None,
                    metrics: None,
                    usage_limit: None,
                    background: None,
                    tool_waits: None,
                    approvals: Vec::new(),
                    approvals_resolved: Vec::new(),
                    questions: Vec::new(),
                    questions_resolved: Vec::new(),
                    handoff: None,
                    status: "Preparing handoff…".into(),
                    finished: false,
                    history_saved: false,
                },
            )?;
            let root = locked(&store)?.data_dir().map(std::path::Path::to_path_buf);
            let prepared = handoff::prepare(
                summary.id,
                &source,
                settings.worktree_cwd.as_deref().unwrap_or(&summary.cwd),
                &user_request,
                transcript.prefix(turn_start),
                root,
                cancel.clone(),
            );
            transfer.state = if cancel.load(Ordering::Relaxed) {
                monocode_core::tool::ToolState::Cancelled
            } else {
                monocode_core::tool::ToolState::Completed
            };
            transcript.row_mut(transfer_row).text =
                serde_json::to_string(&transfer).map_err(|e| e.to_string())?;
            pending.changed(transfer_row);
            settings.handoff = Some(prepared.clone());
            prepared_handoff = Some(prepared.clone());
            provider_id = None;
            {
                let store = locked(&store)?;
                store.reset_provider_id(summary.id)?;
                let mut persisted = store.agent_settings(summary.id)?.unwrap_or_default();
                persisted.pending_provider_switch = None;
                persisted.handoff = Some(prepared.clone());
                store.save_agent_settings(summary.id, &persisted)?;
            }
            publish(
                &tx,
                &cancel,
                Update {
                    worktree_cwd: None,
                    commands: None,
                    provider_turn_id: None,
                    turn_ready: false,
                    follow_up_delivered: Vec::new(),
                    follow_up_errors: Vec::new(),
                    delivered: None,
                    start: transfer_row,
                    rows: transcript.slice_from(transfer_row).to_vec(),
                    provider_id: None,
                    model: None,
                    config_model: None,
                    config_settings: None,
                    title: None,
                    context: None,
                    metrics: None,
                    usage_limit: None,
                    background: None,
                    tool_waits: None,
                    approvals: Vec::new(),
                    approvals_resolved: Vec::new(),
                    questions: Vec::new(),
                    questions_resolved: Vec::new(),
                    handoff: Some(Some(prepared)),
                    status: "Connecting…".into(),
                    finished: false,
                    history_saved: false,
                },
            )?;
        }
        let kind = Kind::parse(&summary.provider)
            .ok_or_else(|| tf("error.unknown_provider", &[("provider", &summary.provider)]))?;
        let binary = resolve_binary(kind).ok_or_else(|| missing_binary_message(kind))?;
        // Recording a large project's files takes a while. Nothing before the
        // provider receives its prompt can change them, so prepare meanwhile.
        let mut baseline = None;
        if let Some(store) = checkpoints
            && settings.mono.is_none()
        {
            let cwd = settings.worktree_cwd.as_deref().unwrap_or(&summary.cwd);
            if cwd != "~" {
                let cwd = cwd.to_owned();
                let id = monocode_core::checkpoint::new_turn_id();
                checkpoint = Some((cwd.clone(), id.clone()));
                let store = store.clone();
                let session = summary.id.to_string();
                let prior_edited = prior_edited_paths(edited_key, transcript.prefix(turn_start));
                let slot = CheckpointSlot::reserve(summary.id, &cwd);
                baseline = Some(Baseline::record(move || {
                    // A previous worker can still be finishing after delivering Ready.
                    slot.wait();
                    // Capture errors are persisted and shown in the review.
                    store.exclusive_for(&cwd, |store| {
                        // An interrupted turn continues with this session's edit evidence.
                        store.capture(&session, &cwd, &prior_edited)?;
                        store.begin_turn(&session, &cwd, &id)
                    })
                }));
            }
        }
        // These providers parse slash arguments themselves. App context before
        // the command would turn it into an ordinary message instead.
        let prompt = settings.prepared_prompt.take().unwrap_or(prompt);
        let raw_native_command = matches!(kind, Kind::Omp | Kind::Devin)
            && provider::native_prompt(kind, &prompt)
                .trim_start()
                .starts_with('/');
        let prompt = if raw_native_command {
            prompt
        } else if let Some(mono) = &settings.mono {
            let files = monocode_core::mono::load_files(&mono.root, &mono.mono)?;
            let rotated = provider_id.is_some() && context.ratio().is_some_and(|r| r >= 0.8);
            if rotated {
                provider_id = None;
                locked(&store)?.reset_provider_id(summary.id)?;
            }
            let receipt = locked(&store)?.setting(&format!("mono-context:{}", summary.id))?;
            let rules = monocode_core::mono::files::content_hash(
                &monocode_core::mono::instructions(&mono.mono, &mono.executable),
            );
            let held_rules = receipt
                .as_deref()
                .and_then(|r| serde_json::from_str::<serde_json::Value>(r).ok())
                .and_then(|r| r["rules"].as_str().map(str::to_owned));
            let added = monocode_core::mono::context(
                &mono.mono,
                &files,
                &mono.executable,
                monocode_core::mono::rules_in_system(
                    kind,
                    provider_id.is_some(),
                    held_rules.as_deref(),
                    &rules,
                ),
            );
            let fingerprint = monocode_core::mono::files::content_hash(&added);
            mono_fingerprint = Some((fingerprint.clone(), rules.clone()));
            let expected =
                serde_json::json!({"provider":provider_id,"hash":fingerprint,"rules":rules})
                    .to_string();
            let intro = if provider_id.is_none() || receipt.as_deref() != Some(&expected) {
                added
            } else {
                String::new()
            };
            let brief = if provider_id.is_none() && turn_start > 0 {
                monocode_core::mono::rotation_brief(transcript.prefix(turn_start))
            } else {
                String::new()
            };
            let prompt = if let Some(handoff) = &settings.handoff {
                monocode_core::response::wrap_handoff_prompt(&handoff.from, &handoff.brief, &prompt)
            } else {
                prompt
            };
            // Outside the hashed context, so the clock never resends it.
            let now = chrono::Local::now().format("%A %-d %B %Y, %H:%M");
            format!("{intro}\n\n{brief}\n\n<local_time>{now}</local_time>\n{prompt}")
        } else if let Some(handoff) = &settings.handoff {
            monocode_core::response::wrap_handoff_prompt(&handoff.from, &handoff.brief, &prompt)
        } else if provider_id.is_none() && turn_start > 0 {
            let mut history = String::new();
            for row in transcript
                .prefix(turn_start)
                .iter()
                .rev()
                .filter(|r| matches!(r.role.as_str(), "user" | "assistant"))
            {
                if history.len() + row.text.len() > 32_000 {
                    break;
                }
                history = format!("{}: {}\n\n{history}", row.role, row.text);
            }
            format!(
                "Continue this conversation, using the prior messages as context.\n\n{history}\nCurrent user message:\n{prompt}"
            )
        } else {
            prompt
        };
        let cwd = settings.worktree_cwd.as_deref().unwrap_or(&summary.cwd);
        // Prompt assembly and the baseline no longer need historical turns.
        // Drop prior rows so concurrent running turns retain only this turn.
        transcript.drop_before(turn_start);
        let mut prompt = provider::prepare_prompt(kind, &prompt, cwd, &settings.attachments)?;
        if !raw_native_command && prompt.contains("@note:") {
            let notes = persistence::read(&store, |store| store.notes())?;
            for note in notes {
                let token = format!("@note:{}", note.id);
                if prompt
                    .lines()
                    .filter(|line| !line.trim_start().starts_with('>'))
                    .flat_map(str::split_whitespace)
                    .any(|word| word.trim_end_matches([',', '.', ';']) == token)
                {
                    prompt = format!(
                        "Referenced note: {}\n<note>\n{}\n</note>\n\n{prompt}",
                        note.title,
                        monocode_core::response::limit(&note.body, 64_000)
                    );
                }
            }
        }
        if !raw_native_command && settings.orchestrator {
            prompt = format!(
                "{}\n\nUser request:\n{prompt}",
                monocode_core::orchestration::INSTRUCTIONS
            );
        }
        if !raw_native_command && settings.operator_enabled {
            let cli = std::env::current_exe().map_err(|e| e.to_string())?;
            prompt = format!(
                "You have MonoCode app access for this project. Use the CLI: {} app ACTION --json JSON. Supported actions: models.list {{}}, sessions.list {{}}, sessions.read {{sessionId}}, sessions.start {{prompt,harness?,model?,title?,draft?,reveal?}}, sessions.send/draft {{sessionId,prompt}}, sessions.stop {{sessionId}}, folders.list {{}}, folders.move {{sessionId,folderId?,newFolderName?}}, notes.list {{}}, notes.read {{id}}, notes.write {{id?,title,body}}, worktrees.list {{}}. Scope is this thread's project. App credentials are in the environment; never print them. Respect the user’s request and selected access policy.\n\n{prompt}",
                shlex_quote(&cli.to_string_lossy())
            );
        }
        // Every foreground session receives an independent visual capability.
        // This happens after configuration was persisted, and Settings' env is
        // transport-only, so credentials never enter saved conversation settings.
        let visual_bridge = if !settings.text_only && !raw_native_command {
            Some(monocode_core::visual_bridge::Server::start(summary.id)?)
        } else {
            None
        };
        if let Some(visual_bridge) = &visual_bridge {
            let executable = std::env::current_exe().map_err(|e| e.to_string())?;
            settings
                .environment
                .extend(visual_bridge.environment(&executable));
            visual_introduction = visual_discovery::Discovery::prepare(
                &*locked(&store)?,
                summary.id,
                kind,
                &settings.account.id,
                provider_id.as_deref(),
                &executable,
            )?;
            if let Some(discovery) = &visual_introduction {
                prompt = discovery.prepend(prompt);
            }
        }
        let request = Request {
            kind,
            binary,
            cwd: settings
                .worktree_cwd
                .as_deref()
                .unwrap_or(&summary.cwd)
                .into(),
            prompt,
            provider_id: provider_id.clone(),
            model: settings.model.clone(),
            settings,
        };
        let mut tool_rows = std::collections::HashMap::new();
        // The provider's first tool can change files as soon as it has the
        // prompt. An early return above waits as well, by dropping this.
        let before_prompt = || {
            // Wait for the baseline even on failure. A missing checkpoint is
            // not a provider failure and must not consume the prompt unsent.
            unprotected = baseline.is_some_and(|recording| recording.wait().is_err());
            Ok(())
        };
        // The running-work list attributes the provider and its tools to this session.
        let result = monocode_core::process::owned_by(summary.id, || {
            provider::run_with_controls(request, cancel.clone(), Some(controls), before_prompt, |events| {
                // Cancellation freezes the transcript, even while the native
                // provider drains its interrupt acknowledgement.
                if cancel.load(Ordering::Relaxed) {
                    return Err("Stopped".into());
                }
                let publications = visual_bridge
                    .as_ref()
                    .map(|bridge| bridge.drain())
                    .unwrap_or_default();
                if events.is_empty() && publications.is_empty() {
                    return Ok(());
                }
                let mut delta = RowDelta::default();
                let mut status = "Streaming…".to_string();
                let mut changed_id = None;
                let mut model = None;
                let mut config_model = None;
                let mut config_settings = None;
                let mut context_changed = false;
                let mut metrics = None;
                let mut background = None;
                let mut tool_waits = None;
                let mut approvals = Vec::new();
                let mut approvals_resolved = Vec::new();
                let mut questions = Vec::new();
                let mut questions_resolved = Vec::new();
                let mut handoff = None;
                let mut turn_ready = false;
                let mut follow_up_delivered = Vec::new();
                let mut follow_up_errors = Vec::new();
                let mut boundary = false;
                let mut commands = None;
                let mut provider_turn_id = None;
                for event in events {
                    match event {
                        Event::Commands(discovered) => commands = Some(discovered),
                        Event::TurnId(id) => {
                            if let Some((_, info)) = &mut turn_receipt {
                                info.provider_turn_id = Some(id.clone());
                            }
                            provider_turn_id = Some(id);
                        }
                        Event::Ready => {
                            turn_ready = true;
                            boundary = true;
                            if prepared_handoff.is_some() && !handoff_accepted {
                                handoff_accepted = true;
                                handoff = Some(None);
                                let store = locked(&store)?;
                                let mut persisted =
                                    store.agent_settings(summary.id)?.unwrap_or_default();
                                persisted.handoff = None;
                                store.save_agent_settings(summary.id, &persisted)?;
                            }
                        }
                        Event::FollowUp(message) => {
                            let at = transcript.begin("user");
                            if let Some(sent_at) = message.sent_at {
                                transcript.row_mut(at).sent_at = Some(sent_at);
                            }
                            delta.mark_tail(at);
                            transcript.append(&message.text);
                            transcript.attach_files(&message.attachments);
                            // Paint the working receipt with the accepted steer,
                            // even when the provider has no new output yet.
                            transcript.begin("assistant");
                            let turn = transcript.latest_turn_key();
                            pending.accept(
                                &store,
                                summary.id,
                                at,
                                &transcript,
                                &message.id,
                                std::time::Instant::now(),
                            )?;
                            if let Some((root_turn, root)) = &turn_receipt {
                                // A steer keeps its send time and model identity,
                                // while timing/metrics belong to the original run.
                                let steer = monocode_core::agent::TurnInfo {
                                    joined_turn: Some(*root_turn),
                                    provider: root.provider.clone(),
                                    model: root.model.clone(),
                                    model_id: root.model_id.clone(),
                                    provider_turn_id: root.provider_turn_id.clone(),
                                    ..Default::default()
                                };
                                persistence::save_turn_receipt(&store, summary.id, turn, steer)?;
                            }
                            accepted_messages.push(message.id.clone());
                            follow_up_delivered.push(message.id);
                        }
                        Event::FollowUpFailed { id, error } => follow_up_errors.push((id, error)),
                        Event::BeginAssistant => {
                            if transcript
                                .last()
                                .is_none_or(|r| r.role != "assistant" || !r.text.is_empty())
                            {
                                let at = transcript.begin("assistant");
                                delta.mark_row(at);
                                pending.changed_row(at);
                            }
                        }
                        Event::Text(text) => {
                            if transcript.last().is_none_or(|r| r.role != "assistant") {
                                let at = transcript.begin("assistant");
                                delta.mark_tail(at);
                                pending.changed(at);
                            }
                            let at = transcript.append(&text);
                            delta.mark_tail(at);
                            pending.changed(at);
                        }
                        Event::Reasoning(text) => {
                            if text.is_empty() {
                                continue;
                            }
                            if transcript.last().is_none_or(|r| r.role != "reasoning") {
                                let at = transcript.begin("reasoning");
                                delta.mark_tail(at);
                                pending.changed(at);
                            }
                            let at = transcript.append(&text);
                            delta.mark_tail(at);
                            pending.changed(at);
                        }
                        Event::Tool(tool) => {
                            if tool.is_compaction() {
                                status = if tool.state == monocode_core::tool::ToolState::Running {
                                    "Compacting context…"
                                } else {
                                    "Working…"
                                }
                                .into();
                            }
                            let ix = *tool_rows
                                .entry(tool.id.clone())
                                .or_insert_with(|| transcript.begin("tool"));
                            transcript.row_mut(ix).text =
                                serde_json::to_string(&tool).map_err(|e| e.to_string())?;
                            delta.mark_row(ix);
                            pending.changed_row(ix);
                            contributions::record(&store, summary.id, &summary.cwd, &tool);
                        }
                        Event::SessionId(id) => {
                            if provider_id.as_ref() != Some(&id) {
                                let store = locked(&store)?;
                                let mut settings =
                                    store.agent_settings(summary.id)?.unwrap_or_default();
                                if let Some(pending) = settings.pending_provider_switch.as_mut()
                                    && pending.from == summary.provider
                                    && pending.account.id == source_account
                                {
                                    pending.provider_id = Some(id.clone());
                                    store.save_agent_settings(summary.id, &settings)?;
                                } else if settings.account.id == source_account
                                    && store
                                        .session(summary.id)?
                                        .is_some_and(|session| session.provider == summary.provider)
                                {
                                    store.provider_id(summary.id, &id)?;
                                }
                                provider_id = Some(id.clone());
                                changed_id = Some(id);
                            }
                        }
                        Event::Model(id) => model = Some(id),
                        Event::ConfigChanged {
                            model: changed_model,
                            model_settings,
                        } => {
                            let store = locked(&store)?;
                            let mut settings =
                                store.agent_settings(summary.id)?.unwrap_or_default();
                            if let Some(pending) = settings.pending_provider_switch.as_mut()
                                && pending.from == summary.provider
                                && pending.account.id == source_account
                            {
                                if let Some(id) = &changed_model {
                                    pending.model = Some(id.clone());
                                }
                                pending.model_settings.extend(model_settings.clone());
                            } else if settings.account.id == source_account
                                && store
                                    .session(summary.id)?
                                    .is_some_and(|session| session.provider == summary.provider)
                            {
                                if let Some(id) = &changed_model {
                                    settings.model = Some(id.clone());
                                }
                                settings.model_settings.extend(model_settings.clone());
                            }
                            store.save_agent_settings(summary.id, &settings)?;
                            if changed_model.is_some() {
                                model = changed_model.clone();
                                config_model = changed_model;
                            }
                            config_settings
                                .get_or_insert_with(std::collections::HashMap::new)
                                .extend(model_settings);
                        }
                        Event::Interjection {
                            text,
                            custom_type,
                            severity,
                        } => {
                            let note = monocode_core::transcript::Interjection {
                                text,
                                custom_type,
                                severity,
                            };
                            let at = transcript.begin("interjection");
                            transcript
                                .append(&serde_json::to_string(&note).map_err(|e| e.to_string())?);
                            delta.mark_tail(at);
                            pending.changed(at);
                            boundary = true;
                        }
                        Event::Metrics(reading) => {
                            if let Some((_, info)) = &mut turn_receipt {
                                info.metrics = Some(reading);
                            }
                            metrics = Some(reading);
                        }
                        Event::Context { used, window } => {
                            context.merge(used, window);
                            context_changed = true;
                            pending.context_changed();
                        }
                        Event::Approval(approval) => {
                            status = "Waiting for approval".into();
                            approvals.push(approval);
                            boundary = true;
                        }
                        Event::ApprovalResolved(id) => {
                            approvals_resolved.push(id);
                            boundary = true;
                        }
                        Event::Question(question) => {
                            status = "Waiting for your answer".into();
                            questions.push(question);
                            boundary = true;
                        }
                        Event::QuestionResolved(id) => {
                            questions_resolved.push(id);
                            boundary = true;
                        }
                        Event::Status(text) => status = text,
                        Event::Background(tasks) => background = Some(tasks),
                        Event::ToolWaits(waits) => tool_waits = Some(waits),
                        Event::UsageLimited(limit) => usage_limit = Some(limit),
                        Event::Done => {
                            status = "Ready".into();
                            boundary = true;
                        }
                    }
                }
                for publication in &publications {
                    let document =
                        serde_json::to_string(&publication.document).map_err(|e| e.to_string())?;
                    let at = transcript.begin("visual");
                    transcript.append(&document);
                    delta.mark_tail(at);
                    pending.changed(at);
                    boundary = true;
                }
                let now = std::time::Instant::now();
                let publication_result = (|| {
                    if pending.due(boundary, now) {
                        pending.stream(&store, summary.id, &transcript, &context, now)?;
                    }
                    let patches = delta.patches(&transcript);
                    for &(patch_start, patch_rows) in &patches[..patches.len().saturating_sub(1)] {
                        publish(
                            &tx,
                            &cancel,
                            Update::rows_only(patch_start, patch_rows.to_vec(), status.clone()),
                        )?;
                    }
                    let (start, rows) = patches.last().map_or_else(
                        || (transcript.len(), Vec::new()),
                        |&(start, rows)| (start, rows.to_vec()),
                    );
                    publish(
                        &tx,
                        &cancel,
                        Update {
                            worktree_cwd: None,
                            commands,
                            provider_turn_id,
                            turn_ready,
                            follow_up_delivered,
                            follow_up_errors,
                            delivered: None,
                            start,
                            rows,
                            provider_id: changed_id,
                            model,
                            config_model,
                            config_settings,
                            title: None,
                            context: context_changed.then_some(context),
                            metrics,
                            usage_limit: None,
                            background,
                            tool_waits,
                            approvals,
                            approvals_resolved,
                            questions,
                            questions_resolved,
                            handoff,
                            status,
                            finished: false,
                            history_saved: false,
                        },
                    )
                })();
                // A tool succeeds only after both durable storage and the live
                // transcript update have accepted the visual.
                for publication in publications {
                    let result = publication_result.as_ref().map(|_| {
                        serde_json::json!({"id":publication.document.id,"title":publication.document.title,"saved":true})
                    }).map_err(Clone::clone);
                    let _ = publication.reply.send(result);
                }
                publication_result
            })
        });
        if result.is_ok()
            && let Some((fingerprint, rules)) = &mono_fingerprint
        {
            locked(&store)?.save_setting(
                &format!("mono-context:{}", summary.id),
                &serde_json::json!({"provider":provider_id,"hash":fingerprint,"rules":rules})
                    .to_string(),
            )?;
        }
        if result.is_ok()
            && !cancel.load(Ordering::Relaxed)
            && let Some(discovery) = &visual_introduction
        {
            discovery.remember(&*locked(&store)?, provider_id.as_deref())?;
        }
        result
    })();
    let cancelled =
        cancel.load(Ordering::Relaxed) || result.as_ref().is_err_and(|error| error == "Stopped");
    let handoff = prepared_handoff.map(|mut ready| {
        if handoff_accepted {
            None
        } else {
            // This accepted user message never reached the incoming provider.
            // Carry it with the ready packet when the user continues later.
            if !user_request.trim().is_empty() {
                ready
                    .brief
                    .push_str("\n\nAfter the switch, before this message, the user also sent:\n\n");
                ready.brief.push_str(&user_request);
            }
            Some(ready)
        }
    });
    let handoff_save = if let Some(ready) = &handoff {
        locked(&store).and_then(|store| {
            let mut persisted = store.agent_settings(summary.id)?.unwrap_or_default();
            persisted.pending_provider_switch = None;
            persisted.handoff = ready.clone();
            store.save_agent_settings(summary.id, &persisted)
        })
    } else {
        Ok(())
    };
    // A storage error or cancelled publish can leave this turn's latest rows
    // unseen by the UI. Replay the turn on failure before sending an error or
    // settled tools; starting after those missing rows would abort in patch().
    let mut final_delta = RowDelta::default();
    if result.is_err() && history_loaded {
        final_delta.mark_tail(turn_start);
    }
    if history_loaded {
        for (offset, row) in transcript.slice_from_mut(turn_start).iter_mut().enumerate() {
            if row.role != "tool" {
                continue;
            }
            if let Ok(mut tool) = serde_json::from_str::<monocode_core::tool::ToolCall>(&row.text)
                && tool.state == monocode_core::tool::ToolState::Running
            {
                tool.state = if cancelled {
                    monocode_core::tool::ToolState::Cancelled
                } else {
                    monocode_core::tool::ToolState::Failed
                };
                if tool.output.is_empty() {
                    tool.output = if cancelled {
                        t("run.cancelled").into()
                    } else {
                        result
                            .as_ref()
                            .err()
                            .cloned()
                            .unwrap_or_else(|| t("run.no_completion").into())
                    };
                }
                row.text = serde_json::to_string(&tool).unwrap();
                final_delta.mark_row(turn_start + offset);
                pending.changed_row(turn_start + offset);
            }
        }
    }
    if unprotected {
        let notice = transcript.begin("system");
        transcript.append("无法记录工作区快照，本回合的文件修改没有撤销保护。");
        final_delta.mark_tail(notice);
        pending.changed(notice);
    }
    let result = if history_loaded && !cancelled {
        settle_reply(result, transcript.slice_from(turn_start))
    } else {
        result
    };
    let (start, rows, mut status, history_saved) = if !history_loaded {
        // A rejected preflight has no row baseline. Writing an error at row 0
        // would replace a real conversation's first saved message.
        (
            0,
            Vec::new(),
            if cancelled {
                "Ready".into()
            } else {
                result
                    .err()
                    .unwrap_or_else(|| "Conversation was not loaded".into())
            },
            false,
        )
    } else if let Err(error) = result
        && !cancelled
    {
        let err_start = transcript.begin("error");
        transcript.append(message_label(&error));
        final_delta.mark_tail(err_start);
        pending.changed(err_start);
        let (error, saved) = match pending.settle(
            &store,
            summary.id,
            &transcript,
            &context,
            std::time::Instant::now(),
        ) {
            Ok(()) => (error, true),
            Err(storage) => (
                crate::i18n::tf(
                    "error.save_failed",
                    &[
                        ("error", message_label(&error)),
                        ("storage", &storage.to_string()),
                    ],
                ),
                false,
            ),
        };
        let (start, rows) = final_delta.single_span(&transcript);
        (start, rows, error, saved)
    } else {
        let flushed = pending.settle(
            &store,
            summary.id,
            &transcript,
            &context,
            std::time::Instant::now(),
        );
        let saved = flushed.is_ok();
        let status = flushed.map(|_| "Ready".into()).unwrap_or_else(|error| {
            crate::i18n::tf("error.saving_failed", &[("error", &error.to_string())])
        });
        let (start, rows) = final_delta.single_span(&transcript);
        (start, rows, status, saved)
    };
    // Settle provenance in storage before notifying the view, including when
    // its window has closed or the provider was cancelled.
    let mut checkpoint_ready = history_saved && handoff_save.is_ok();
    if let Some((turn, mut info)) = turn_receipt {
        let completed = monocode_core::time::now_ms();
        info.duration_ms = info.started_at.map_or(0, |at| completed.saturating_sub(at));
        info.duration_known = true;
        info.completed_at = info.started_at.map(|_| completed);
        info.stopped = cancelled;
        if let Err(error) = persistence::save_turn_receipt(&store, summary.id, turn, info) {
            checkpoint_ready = false;
            status = tf(
                "error.save_turn_metadata",
                &[
                    ("status", message_label(&status)),
                    ("error", &error.to_string()),
                ],
            );
        }
    }
    if let Err(error) = handoff_save {
        status = tf(
            "error.save_handoff",
            &[
                ("status", message_label(&status)),
                ("error", &error.to_string()),
            ],
        );
    }
    // Every save of this turn is done; the next view decides what it shows.
    drop(history_pin);
    // Final status must still arrive after cancellation. Dropping a window closes
    // the receiver, so the worker never keeps a closed viewport alive.
    let update = Update {
        // A stop can make the UI skip intermediate updates. Keep the created
        // checkout in the final receipt so the next Send cannot create it twice.
        worktree_cwd: created_worktree,
        commands: None,
        provider_turn_id: None,
        turn_ready: false,
        follow_up_delivered: accepted_messages,
        follow_up_errors: Vec::new(),
        delivered: if history_saved {
            initial_message
        } else {
            initial_delivery
        },
        start,
        rows,
        provider_id,
        model: None,
        config_model: None,
        config_settings: None,
        title: None,
        context: None,
        metrics: None,
        usage_limit: if cancelled { None } else { usage_limit },
        background: None,
        tool_waits: None,
        approvals: Vec::new(),
        approvals_resolved: Vec::new(),
        questions: Vec::new(),
        questions_resolved: Vec::new(),
        handoff,
        status,
        finished: true,
        history_saved,
    };
    let Some((cwd, id)) = checkpoint else {
        let _ = tx.send_blocking(update);
        return;
    };
    let session = summary.id.to_string();
    if !checkpoint_ready {
        if let Some(store) = checkpoints {
            let _ = store.interrupt_turn(&session, &cwd, &id);
        }
        let _ = tx.send_blocking(update);
        return;
    }
    // Reserve publication order before Ready, but freeze the workspace now:
    // even a queued archive must not include edits made after the receipt.
    let slot = CheckpointSlot::reserve(summary.id, &cwd);
    let paths = edited_paths(transcript.slice_from(turn_start));
    drop(transcript);
    let sealed = checkpoints.filter(|store| {
        let result = store.exclusive(|store| {
            store.capture(&session, &cwd, &paths)?;
            store.seal_turn(&session, &cwd, &id)
        });
        if result.is_err() {
            let _ = store.interrupt_turn(&session, &cwd, &id);
        }
        result.is_ok()
    });
    let _ = tx.send_blocking(update);
    if let Some(store) = sealed {
        slot.wait();
        if store.finish_turn(&session, &cwd, &id).is_err() {
            let _ = store.interrupt_turn(&session, &cwd, &id);
        }
    }
}

/// The recording of the files a turn starts from. Dropping it waits until the
/// recording is complete, so no path can edit files, finish the turn or clean
/// it up before.
struct Baseline(Option<std::thread::JoinHandle<Result<(), String>>>);

impl Baseline {
    fn record(record: impl FnOnce() -> Result<(), String> + Send + 'static) -> Self {
        Self(Some(std::thread::spawn(record)))
    }

    fn wait(mut self) -> Result<(), String> {
        self.0.take().unwrap().join().map_err(|_| "Checkpoint recording failed".to_owned())?
    }
}

impl Drop for Baseline {
    fn drop(&mut self) {
        if let Some(recording) = self.0.take() {
            let _ = recording.join();
        }
    }
}

// Order runtime submissions independently of the checkpoint store's own
// locking. No queue mutex is held while publishing, accessing SQLite or Git.
struct CheckpointKey {
    session: i64,
    checkout: std::path::PathBuf,
}
struct CheckpointSlot(Arc<CheckpointKey>);
static CHECKPOINT_QUEUE: Mutex<Vec<Arc<CheckpointKey>>> = Mutex::new(Vec::new());
static CHECKPOINT_CHANGED: std::sync::Condvar = std::sync::Condvar::new();

impl CheckpointSlot {
    fn reserve(session: i64, cwd: &str) -> Self {
        use std::path::Path;
        let path =
            monocode_core::files::document::resolve_path(Path::new(cwd.trim()), Path::new("."));
        let root = path.canonicalize().unwrap_or(path);
        let checkout = root
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .unwrap_or(&root)
            .to_owned();
        let key = Arc::new(CheckpointKey { session, checkout });
        CHECKPOINT_QUEUE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(key.clone());
        Self(key)
    }

    fn blocked(&self, queue: &[Arc<CheckpointKey>]) -> bool {
        queue
            .iter()
            .take_while(|prior| !Arc::ptr_eq(prior, &self.0))
            .any(|prior| prior.session == self.0.session || prior.checkout == self.0.checkout)
    }

    fn wait(&self) {
        let queue = CHECKPOINT_QUEUE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(
            CHECKPOINT_CHANGED
                .wait_while(queue, |queue| self.blocked(queue))
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
}

impl Drop for CheckpointSlot {
    fn drop(&mut self) {
        CHECKPOINT_QUEUE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|slot| !Arc::ptr_eq(slot, &self.0));
        CHECKPOINT_CHANGED.notify_all();
    }
}

const EDITED_PATHS_CACHE_CAP: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum EditedPathsKey {
    File(std::path::PathBuf, i64),
    Memory(usize, i64),
}

// Cache the projection loaded from disk. A desktop reload may enrich a
// freshly streamed tool with presentation data, so advance on the next load.
#[derive(Default)]
struct EditedPathsEntry {
    scanned: usize,
    fingerprint: u64,
    paths: Vec<String>,
}

impl EditedPathsEntry {
    fn collect(&mut self, rows: &[Row]) -> (Vec<String>, usize) {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        let boundary = self.scanned.min(rows.len());
        // Validate every old tool (including edits in the middle), without
        // parsing its JSON, hashing assistant output or retaining any rows.
        for row in rows[..boundary].iter().filter(|r| r.role == "tool") {
            row.text.hash(&mut hash);
        }
        let from = if self.scanned == boundary && hash.finish() == self.fingerprint {
            boundary
        } else {
            self.paths.clear();
            0
        };
        for row in rows[boundary..].iter().filter(|r| r.role == "tool") {
            row.text.hash(&mut hash);
        }
        let parsed = collect_edited_paths_into(&rows[from..], &mut self.paths);
        self.scanned = rows.len();
        self.fingerprint = hash.finish();
        (self.paths.clone(), parsed)
    }
}

fn prior_edited_paths(key: EditedPathsKey, rows: &[Row]) -> Vec<String> {
    type Entry = Arc<Mutex<EditedPathsEntry>>;
    type Cache = std::collections::VecDeque<(EditedPathsKey, Entry)>;
    static CACHE: Mutex<Cache> = Mutex::new(Cache::new());
    // Keep the global lock out of hashing and JSON decoding.
    let entry = {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = cache
            .iter()
            .position(|(id, _)| *id == key)
            .and_then(|ix| cache.remove(ix))
            .map(|(_, entry)| entry)
            .unwrap_or_default();
        if cache.len() >= EDITED_PATHS_CACHE_CAP {
            cache.pop_front();
        }
        cache.push_back((key, entry.clone()));
        entry
    };
    let mut entry = entry.lock().unwrap_or_else(|poison| {
        let mut entry = poison.into_inner();
        *entry = EditedPathsEntry::default();
        entry
    });
    entry.collect(rows).0
}

fn collect_edited_paths_into(rows: &[Row], paths: &mut Vec<String>) -> usize {
    let mut parsed = 0;
    let mut seen = std::collections::HashSet::new();
    for row in rows.iter().filter(|r| r.role == "tool") {
        parsed += 1;
        let Ok(tool) = serde_json::from_str::<monocode_core::tool::ToolCall>(&row.text) else {
            continue;
        };
        if tool.state != monocode_core::tool::ToolState::Completed {
            continue;
        }
        let shown = tool.presentation();
        if matches!(
            shown.action.as_str(),
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
        ) {
            let input = serde_json::from_str::<serde_json::Value>(&tool.input).unwrap_or_default();
            let many = input["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|path| path.as_str());
            let desktop = tool.display.as_ref().unwrap_or(&input["__desktop"]);
            let desktop_paths = desktop["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|path| path.as_str());
            for path in shown
                .file_path
                .as_deref()
                .into_iter()
                .chain(many)
                .chain(desktop_paths)
            {
                if !path.is_empty() {
                    if seen.is_empty() {
                        seen.extend(paths.iter().cloned());
                    }
                    if seen.insert(path.to_owned()) {
                        paths.push(path.to_owned());
                    }
                }
            }
        }
    }
    parsed
}

/// checkpointEdits.ts's sessionEditPaths: files named by successful edit tools.
pub(crate) fn edited_paths(rows: &[Row]) -> Vec<String> {
    let mut paths = Vec::new();
    collect_edited_paths_into(rows, &mut paths);
    paths
}

fn shlex_quote(text: &str) -> String {
    format!(
        "\"{}\"",
        text.replace('\\', "\\\\")
            .replace('\"', "\\\"")
            .replace('$', "\\$")
            .replace('`', "\\`")
    )
}

#[cfg(test)]
mod edited_paths_tests {
    use super::*;
    use monocode_core::tool::{ToolCall, ToolState};
    use serde_json::json;

    #[test]
    fn edit_cache_parses_only_new_tools_and_revalidates_rewritten_history() {
        let edit = |path: &str| {
            let mut tool = ToolCall::new("edit", "Edit");
            tool.input = json!({"file_path":path}).to_string();
            tool.state = ToolState::Completed;
            Row {
                role: "tool".into(),
                text: serde_json::to_string(&tool).unwrap(),
                first: true,
                sent_at: None,
            }
        };
        let mut rows = vec![edit("/repo/first.rs"); 10_000];
        rows[5000] = edit("/repo/middle.rs");
        let mut cache = EditedPathsEntry::default();
        assert_eq!(cache.collect(&rows).1, 10_000);
        assert_eq!(cache.collect(&rows).1, 0);
        rows.push(edit("/repo/latest.rs"));
        let (paths, parsed) = cache.collect(&rows);
        assert_eq!(parsed, 1);
        assert_eq!(
            paths,
            ["/repo/first.rs", "/repo/middle.rs", "/repo/latest.rs"]
        );
        rows[5000] = edit("/repo/replaced.rs");
        assert_eq!(
            cache.collect(&rows).0,
            ["/repo/first.rs", "/repo/replaced.rs", "/repo/latest.rs"]
        );
        rows.truncate(2);
        assert_eq!(cache.collect(&rows).0, ["/repo/first.rs"]);
    }

    #[test]
    fn successful_edits_keep_real_paths_across_the_whole_session() {
        let row = |name: &str, state, input: serde_json::Value| {
            let mut tool = ToolCall::new("tool", name);
            tool.state = state;
            tool.input = input.to_string();
            Row {
                role: "tool".into(),
                text: serde_json::to_string(&tool).unwrap(),
                first: true,
                sent_at: None,
            }
        };
        let rows = vec![
            row(
                "Edit",
                ToolState::Completed,
                json!({"file_path":"/repo/a.rs", "cwd":"/repo"}),
            ),
            row(
                "Read",
                ToolState::Completed,
                json!({"file_path":"/repo/read.rs"}),
            ),
            row(
                "Write",
                ToolState::Failed,
                json!({"file_path":"/repo/failed.rs"}),
            ),
            row(
                "Edit",
                ToolState::Running,
                json!({"file_path":"/repo/running.rs"}),
            ),
            Row {
                role: "user".into(),
                text: "A plain question".into(),
                first: true,
                sent_at: None,
            },
            row(
                "fileChange",
                ToolState::Completed,
                json!({"path":"/repo/a.rs", "paths":["/repo/a.rs", "relative.rs"]}),
            ),
        ];
        assert_eq!(edited_paths(&rows), ["/repo/a.rs", "relative.rs"]);
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn empty_and_interrupted_turns_distinguish_output_from_reasoning() {
        let mut turn = Transcript::default();
        turn.begin("user");
        turn.append("prompt");
        turn.begin("reasoning");
        turn.append("internal reasoning");
        assert_eq!(settle_reply(Ok(()), &turn.rows), Err(EMPTY_TURN.into()));
        let exit = || Err("Provider exited before completing the turn. Closed pipe".into());
        assert_eq!(settle_reply(exit(), &turn.rows), Err(EARLY_EXIT.into()));
        turn.begin("assistant");
        turn.append("visible reply");
        assert_eq!(settle_reply(exit(), &turn.rows), Err(PARTIAL_EXIT.into()));
        assert!(settle_reply(Ok(()), &turn.rows).is_ok());
    }

    #[test]
    fn a_completed_tool_can_be_the_entire_reply() {
        use monocode_core::tool::{ToolCall, ToolState};
        let mut turn = Transcript::default();
        turn.begin("user");
        turn.append("run a command");
        let row = turn.begin("tool");
        let mut tool = ToolCall::new("command", "Bash");
        turn.rows[row].text = serde_json::to_string(&tool).unwrap();
        assert!(!turn_has_output(&turn.rows));
        tool.state = ToolState::Completed;
        turn.rows[row].text = serde_json::to_string(&tool).unwrap();
        assert!(settle_reply(Ok(()), &turn.rows).is_ok());
    }

    #[test]
    fn locked_recovers_poisoned_store_after_confirmed_rollback_and_allows_subsequent_io() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-poison-recovery-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("sessions.db");
        let store = Store::open_monocode(&db_path).unwrap();
        let session = store.create("codex", "/project").unwrap();
        store.save_setting("workspace", "before-panic").unwrap();
        let db: Database = Arc::new(Mutex::new(store));

        // Poison the mutex by panicking while holding the guard.
        let poisoned = db.clone();
        let handle = std::thread::spawn(move || {
            let guard = poisoned.lock().unwrap();
            let _ = guard.session(session.id);
            panic!("simulated crash while holding store lock");
        });
        assert!(handle.join().is_err());
        assert!(db.is_poisoned());

        // Recovery validates connections, clears poison, and restores normal I/O.
        {
            let mut guard = locked(&db).unwrap();
            assert!(!db.is_poisoned());
            assert_eq!(
                guard.setting("workspace").unwrap().as_deref(),
                Some("before-panic")
            );
            let mut transcript = Transcript::default();
            transcript.begin("user");
            transcript.append("After recovery");
            guard.write_rows(session.id, 0, &transcript.rows).unwrap();
            guard.save_setting("workspace", "after-panic").unwrap();
        }
        let guard = locked(&db).unwrap();
        assert_eq!(
            guard.setting("workspace").unwrap().as_deref(),
            Some("after-panic")
        );
        assert_eq!(
            guard.load(session.id).unwrap().rows[0].text,
            "After recovery"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    fn mock_provider(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let binary = dir.join("mock-provider");
        std::fs::write(
            &binary,
            r#"#!/usr/bin/env python3
import json, sys, pathlib, time
pathlib.Path(__file__).with_name("process-started").touch()
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    value = json.loads(line)
    method = value.get('method')
    if method == 'initialize':
        send({'id': value['id'], 'result': {}})
    elif method == 'thread/start':
        send({'id': value['id'], 'result': {'thread': {'id': 'thread-s6-single-row'}}})
    elif method == 'turn/start':
        send({'id': value['id'], 'result': {'turn': {'id': 'turn-1'}}})
        if pathlib.Path("wait-for-test").exists():
            pathlib.Path("running").touch()
            deadline = time.monotonic() + 10
            while not pathlib.Path("resume").exists():
                assert time.monotonic() < deadline
                time.sleep(0.01)
        send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'msg', 'delta': 'Done'}})
        send({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
        break
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        binary
    }

    #[cfg(unix)]
    #[test]
    fn final_save_and_ready_precede_snapshot_and_failed_save_skips_it() {
        use std::time::Instant;
        for fail in [false, true] {
            let dir = std::env::temp_dir().join(format!(
                "monocode-checkpoint-order-{}",
                monocode_core::mono::new_id()
            ));
            let repo = dir.join("repo");
            let nested = repo.join("sub");
            std::fs::create_dir_all(&nested).unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&repo)
                    .status()
                    .unwrap()
                    .success()
            );
            std::fs::write(repo.join("wait-for-test"), "").unwrap();
            let binary = mock_provider(&dir);
            let path = dir.join("sessions.db");
            let store = Store::open_monocode(&path).unwrap();
            let summary = store.create("codex", repo.to_str().unwrap()).unwrap();
            let session = summary.id;
            if fail {
                rusqlite::Connection::open(&path).unwrap().execute_batch(
                    "CREATE TRIGGER reject_body BEFORE UPDATE OF blocks_json ON sessions
                     WHEN instr(NEW.blocks_json,'Done') > 0 BEGIN SELECT RAISE(ABORT,'test save failure'); END;"
                ).unwrap();
            }
            let root = dir.join("checkpoints");
            let checkpoints = monocode_core::checkpoint::Store::new(root.clone());
            let worker_checkpoints = checkpoints.clone();
            let (tx, rx) = async_channel::bounded(32);
            let (_controls, controls) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                run_turn_with_checkpoints(
                    TurnInput {
                        summary,
                        prompt: "Start".into(),
                        settings: Settings {
                            text_only: true,
                            ..Default::default()
                        },
                    },
                    controls,
                    Arc::new(Mutex::new(store)),
                    Arc::new(AtomicBool::new(false)),
                    tx,
                    |_| Some(binary),
                    Some(&worker_checkpoints),
                );
            });
            let deadline = Instant::now() + Duration::from_secs(15);
            while !repo.join("running").exists() {
                assert!(Instant::now() < deadline && !worker.is_finished());
                std::thread::sleep(Duration::from_millis(5));
            }
            let turns = root.join(session.to_string()).join("turns");
            // Hold archive publication until the user has edited after Ready.
            let earlier = CheckpointSlot::reserve(session.wrapping_add(3), repo.to_str().unwrap());
            checkpoints
                .exclusive(|_| {
                    std::fs::write(repo.join("resume"), "").unwrap();
                    loop {
                        if let Ok(update) = rx.try_recv()
                            && update.finished
                        {
                            assert_eq!(update.history_saved, !fail);
                            break;
                        }
                        assert!(Instant::now() < deadline, "Ready waited for snapshot");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let reader = Store::read_monocode(&path).unwrap();
                    assert_eq!(
                        reader
                            .load(session)
                            .unwrap()
                            .rows
                            .iter()
                            .any(|row| row.text == "Done"),
                        !fail
                    );
                    assert!(!turns.exists());
                    std::fs::write(repo.join("personal.txt"), "mine").unwrap();
                    if !fail {
                        assert!(
                            reader.agent_settings(session).unwrap().unwrap().turns[&1]
                                .duration_known
                        );
                        let unrelated =
                            CheckpointSlot::reserve(session.wrapping_add(2), dir.to_str().unwrap());
                        let same_repo = CheckpointSlot::reserve(
                            session.wrapping_add(1),
                            nested.to_str().unwrap(),
                        );
                        let other_dir = dir.join("other");
                        let same_session =
                            CheckpointSlot::reserve(session, other_dir.to_str().unwrap());
                        let queue = CHECKPOINT_QUEUE
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        assert!(!unrelated.blocked(&queue));
                        assert!(same_repo.blocked(&queue));
                        assert!(same_session.blocked(&queue));
                        drop(queue);
                    }
                    Ok(())
                })
                .unwrap();
            drop(earlier);
            worker.join().unwrap();
            assert_eq!(turns.exists(), !fail);
            if fail {
                let cwd = repo.to_str().unwrap();
                assert!(checkpoints.status(&session.to_string(), cwd).is_err());
                checkpoints.begin_turn("other", cwd, "next").unwrap();
                std::fs::write(repo.join("other.txt"), "other").unwrap();
                checkpoints.finish_turn("other", cwd, "next").unwrap();
                assert!(checkpoints.status("other", cwd).unwrap().files[0].undoable);
            } else {
                checkpoints
                    .undo(&session.to_string(), repo.to_str().unwrap(), None)
                    .unwrap();
                assert_eq!(std::fs::read(repo.join("personal.txt")).unwrap(), b"mine");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_baseline_is_recorded_beside_other_work_and_always_waited_for() {
        use std::time::Instant;
        let done = Arc::new(AtomicBool::new(false));
        let record = || {
            let done = done.clone();
            done.store(false, Ordering::SeqCst);
            Baseline::record(move || {
                std::thread::sleep(Duration::from_millis(300));
                done.store(true, Ordering::SeqCst);
                Ok(())
            })
        };
        let start = Instant::now();
        let baseline = record();
        std::thread::sleep(Duration::from_millis(300));
        drop(baseline);
        let elapsed = start.elapsed();
        assert!(done.load(Ordering::SeqCst));
        assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
        assert_eq!(Baseline::record(|| Err("no space".into())).wait().unwrap_err(), "no space");
        // Failing meanwhile does not leave the recording behind.
        let failed = || -> Result<(), String> {
            let _baseline = record();
            Err("Attachment missing".into())
        };
        assert!(failed().is_err());
        assert!(done.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn a_provider_gets_its_prompt_only_after_the_baseline_is_recorded() {
        use std::time::Instant;
        let dir = std::env::temp_dir().join(format!(
            "monocode-baseline-{}",
            monocode_core::mono::new_id()
        ));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        // The provider creates "running" as soon as its turn starts.
        std::fs::write(repo.join("wait-for-test"), "").unwrap();
        std::fs::write(repo.join("resume"), "").unwrap();
        let binary = mock_provider(&dir);
        let store = Store::open_monocode(&dir.join("sessions.db")).unwrap();
        let summary = store.create("codex", repo.to_str().unwrap()).unwrap();
        let session = summary.id.to_string();
        let checkpoints = monocode_core::checkpoint::Store::new(dir.join("checkpoints"));
        let worker_checkpoints = checkpoints.clone();
        let (tx, rx) = async_channel::bounded(32);
        let (_controls, controls) = std::sync::mpsc::channel();
        let turns = dir.join("checkpoints").join(&session).join("turns");
        // A recording that takes long: this thread holds the project.
        let worker = checkpoints
            .exclusive_for(repo.to_str().unwrap(), |_| {
                let worker = std::thread::spawn(move || {
                    run_turn_with_checkpoints(
                        TurnInput {
                            summary,
                            prompt: "Start".into(),
                            settings: Settings {
                                text_only: true,
                                ..Default::default()
                            },
                        },
                        controls,
                        Arc::new(Mutex::new(store)),
                        Arc::new(AtomicBool::new(false)),
                        tx,
                        |_| Some(binary),
                        Some(&worker_checkpoints),
                    );
                });
                let until = Instant::now() + Duration::from_secs(10);
                while !dir.join("process-started").exists() {
                    assert!(Instant::now() < until, "provider startup blocked by checkpoint");
                    assert!(!repo.join("running").exists());
                    assert!(!worker.is_finished());
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(!repo.join("running").exists());
                assert!(!turns.exists());
                Ok(worker)
            })
            .unwrap();
        worker.join().unwrap();
        let mut finished = false;
        while let Ok(update) = rx.try_recv() {
            finished |= update.finished && update.status == "Ready";
        }
        assert!(finished);
        assert!(turns.exists());
        // So the provider's own file is a change of this turn.
        let status = checkpoints
            .status(&session, repo.to_str().unwrap())
            .unwrap();
        let changed: Vec<_> = status.files.iter().map(|f| f.relative.as_str()).collect();
        assert_eq!(changed, ["running"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn sparse_checkout_sends_prompt_and_persists_undo_warning() {
        let dir = std::env::temp_dir().join(monocode_core::mono::new_id());
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "core.sparseCheckout", "true"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&repo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let binary = mock_provider(&dir);
        let path = dir.join("sessions.db");
        let store = Store::open_monocode(&path).unwrap();
        let summary = store.create("codex", repo.to_str().unwrap()).unwrap();
        let id = summary.id;
        let (tx, rx) = async_channel::bounded(32);
        let (_controls, controls) = std::sync::mpsc::channel();
        run_turn_with_checkpoints(
            TurnInput {
                summary,
                prompt: "Just answer".into(),
                settings: Settings {
                    text_only: true,
                    ..Default::default()
                },
            },
            controls,
            Arc::new(Mutex::new(store)),
            Arc::new(AtomicBool::new(false)),
            tx,
            |_| Some(binary),
            Some(&monocode_core::checkpoint::Store::new(
                dir.join("checkpoints"),
            )),
        );
        let last = std::iter::from_fn(|| rx.try_recv().ok()).last().unwrap();
        assert!(last.finished && last.history_saved && last.status == "Ready");
        let rows = Store::read_monocode(&path).unwrap().load(id).unwrap().rows;
        assert!(rows.iter().any(|row| row.text == "Done"));
        assert!(
            rows.iter()
                .any(|row| row.role == "system" && row.text.contains("没有撤销保护"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn runtime_session_id_and_config_changed_use_single_session_lookup() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-runtime-s6-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("sessions.db");
        let store = Store::open_monocode(&db_path).unwrap();
        let summary = store.create("codex", dir.to_str().unwrap()).unwrap();
        let target_original = store.persisted_session_id(summary.id).unwrap();
        drop(store);

        // Populate 1,000 unrelated sessions with BLOB titles so a full sessions() scan fails.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            for ix in 0..1000 {
                tx.execute(
                    "INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,blocks_json,created_at,updated_at)
                     VALUES(?1,'/project','codex','codex:default','{}','supervised',X'DEADBEEF','[]',1,1)",
                    [format!("bulk-{ix:04}")],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        let binary = mock_provider(&dir);
        let store = Arc::new(Mutex::new(Store::open_monocode(&db_path).unwrap()));
        assert!(locked(&store).unwrap().sessions().is_err());
        let session_id = summary.id;
        let (tx, rx) = async_channel::bounded(32);
        let (_controls, control_rx) = std::sync::mpsc::channel();
        run_turn_using(
            TurnInput {
                summary,
                prompt: "Verify single-row lookup".into(),
                settings: Settings {
                    text_only: true,
                    ..Default::default()
                },
            },
            control_rx,
            store.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
            |_| Some(binary),
        );
        let mut final_status = String::new();
        while let Ok(update) = rx.try_recv() {
            if update.finished {
                final_status = update.status;
            }
        }
        assert_eq!(final_status, "Ready");
        let saved = locked(&store)
            .unwrap()
            .session(session_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.provider_id.as_deref(), Some("thread-s6-single-row"));
        assert_eq!(
            locked(&store)
                .unwrap()
                .persisted_session_id(session_id)
                .unwrap(),
            target_original
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn early_tool_updates_after_500_rows_send_only_changed_row_and_stay_consistent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "monocode-runtime-l2-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("mock-provider");
        std::fs::write(
            &binary,
            r#"#!/usr/bin/env python3
import json, pathlib, sys, time
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    value = json.loads(line)
    method = value.get('method')
    if method == 'initialize':
        send({'id': value['id'], 'result': {}})
    elif method == 'thread/start':
        send({'id': value['id'], 'result': {'thread': {'id': 'thread-l2'}}})
    elif method == 'turn/start':
        send({'id': value['id'], 'result': {'turn': {'id': 'turn-l2'}}})
        send({'method': 'item/started', 'params': {'item': {
            'id': 'early-cmd', 'type': 'commandExecution',
            'command': 'cargo test', 'status': 'inProgress'
        }}})
        chunk = ('x' * 2048) + '\n'
        for _ in range(520):
            send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'prose', 'delta': chunk}})
        deadline = time.monotonic() + 10
        while not pathlib.Path('rows-seen').exists():
            assert time.monotonic() < deadline, 'Receiver never observed 520 rows'
            time.sleep(0.01)
        for i in range(10):
            send({'method': 'item/commandExecution/outputDelta', 'params': {
                'itemId': 'early-cmd', 'delta': f'step-{i}\n'
            }})
        send({'method': 'item/completed', 'params': {'item': {
            'id': 'early-cmd', 'type': 'commandExecution',
            'command': 'cargo test', 'status': 'completed',
            'aggregatedOutput': 'final-early-output'
        }}})
        send({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
        break
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let db_path = dir.join("sessions.db");
        let store = Store::open_monocode(&db_path).unwrap();
        let summary = store.create("codex", dir.to_str().unwrap()).unwrap();
        let session_id = summary.id;
        let db = Arc::new(Mutex::new(store));
        let worker_db = db.clone();
        let (tx, rx) = async_channel::bounded(64);
        let (_controls, controls) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            run_turn_with_checkpoints(
                TurnInput {
                    summary,
                    prompt: "Run early tool then stream".into(),
                    settings: Settings {
                        text_only: true,
                        ..Default::default()
                    },
                },
                controls,
                worker_db,
                Arc::new(AtomicBool::new(false)),
                tx,
                |_| Some(binary),
                None,
            );
        });

        let mut visible: Vec<Row> = Vec::new();
        let mut early_ix: Option<usize> = None;
        let mut rows_seen = false;
        let mut early_updates_after_500 = 0usize;
        let mut final_status = String::new();
        while let Ok(update) = rx.recv_blocking() {
            if !update.rows.is_empty() {
                assert!(update.start <= visible.len());
                if rows_seen && early_ix == Some(update.start) {
                    assert_eq!(
                        update.rows.len(),
                        1,
                        "early tool update after 500+ rows must transmit only the changed row"
                    );
                    early_updates_after_500 += 1;
                }
                for (offset, row) in update.rows.into_iter().enumerate() {
                    let ix = update.start + offset;
                    if ix < visible.len() {
                        visible[ix] = row;
                    } else {
                        visible.push(row);
                    }
                }
                if early_ix.is_none() {
                    early_ix = visible.iter().position(|row| row.role == "tool");
                }
                if !rows_seen && early_ix.is_some() && visible.len() >= 520 {
                    rows_seen = true;
                    std::fs::write(dir.join("rows-seen"), "ok").unwrap();
                }
            }
            if update.finished {
                final_status = update.status;
                break;
            }
        }
        worker.join().unwrap();
        assert_eq!(final_status, "Ready");
        assert!(rows_seen);
        assert!(early_updates_after_500 >= 1);
        let early_ix = early_ix.unwrap();
        let saved = Store::read_monocode(&db_path)
            .unwrap()
            .load(session_id)
            .unwrap();
        assert_eq!(saved.rows.len(), visible.len());
        for (ix, (stored, shown)) in saved.rows.iter().zip(&visible).enumerate() {
            if ix == early_ix {
                let stored_tool: monocode_core::tool::ToolCall =
                    serde_json::from_str(&stored.text).unwrap();
                let shown_tool: monocode_core::tool::ToolCall =
                    serde_json::from_str(&shown.text).unwrap();
                assert_eq!(stored_tool.id, shown_tool.id);
                assert_eq!(stored_tool.name, shown_tool.name);
                assert_eq!(stored_tool.state, monocode_core::tool::ToolState::Completed);
                assert_eq!(shown_tool.state, monocode_core::tool::ToolState::Completed);
                assert_eq!(stored_tool.output, shown_tool.output);
                assert!(stored_tool.output.contains("final-early-output"));
            } else {
                assert_eq!(stored, shown);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn backlogged_updates_coalesce_without_copying_middle_or_dropping_receipts() {
        fn row(role: &str, text: &str, first: bool) -> Row {
            Row {
                role: role.into(),
                text: text.into(),
                first,
                sent_at: None,
            }
        }
        fn apply_patch(target: &mut Vec<Row>, start: usize, rows: Vec<Row>) {
            assert!(start <= target.len());
            for (offset, row) in rows.into_iter().enumerate() {
                let ix = start + offset;
                if ix < target.len() {
                    target[ix] = row;
                } else {
                    target.push(row);
                }
            }
        }

        // 1) Eight backlogged tail updates coalesce into a single patch (one rebuild).
        let (tx, rx) = async_channel::bounded(8);
        let base_rows: Vec<Row> = (0..500)
            .map(|i| row("assistant", &format!("row-{i}"), i == 0))
            .collect();
        let mut expected = base_rows.clone();
        for i in 0..8 {
            let start = 500 + (i / 2);
            let patch = vec![row("assistant", &format!("chunk-{i}"), i == 0)];
            apply_patch(&mut expected, start, patch.clone());
            tx.try_send(Update::rows_only(start, patch, "Streaming…".into()))
                .unwrap();
        }
        let first = rx.try_recv().unwrap();
        assert!(!first.is_immediate());
        let coalesced = CoalescedUpdate::drain(first, &rx);
        assert!(rx.is_empty());
        assert_eq!(coalesced.patches.len(), 1);
        assert_eq!(coalesced.patches[0].0, 500);
        let mut actual = base_rows;
        for (start, rows) in coalesced.patches {
            apply_patch(&mut actual, start, rows);
        }
        assert_eq!(actual, expected);

        // 2) Interleaved early-tool progress, tail updates, receipts, approvals,
        // questions and final status merge without touching unchanged middle rows.
        let mut baseline: Vec<Row> = (0..1000)
            .map(|i| {
                if i == 2 {
                    row("tool", "v0", true)
                } else {
                    row("assistant", &format!("mid-{i}"), i == 0)
                }
            })
            .collect();
        let mut expected_sparse = baseline.clone();
        let (tx, rx) = async_channel::bounded(16);

        let mut u1 = Update::rows_only(2, vec![row("tool", "v1", true)], "Streaming…".into());
        u1.delivered = Some("m0".into());
        u1.follow_up_delivered.push("f1".into());
        u1.config_settings = Some(std::collections::HashMap::from([("a".into(), "1".into())]));
        u1.approvals.push(Approval {
            id: "a1".into(),
            title: "Run 1".into(),
            detail: "d1".into(),
            can_remember: false,
        });
        u1.questions.push(monocode_core::agent::Question {
            id: "q1".into(),
            title: "Q1".into(),
            items: Vec::new(),
            auto_resolve_at: None,
        });
        assert!(u1.is_immediate());

        let mut u2 = Update::rows_only(
            1000,
            vec![row("assistant", "tail-1", true)],
            "Streaming…".into(),
        );
        u2.approvals.push(Approval {
            id: "a2".into(),
            title: "Run 2".into(),
            detail: "d2".into(),
            can_remember: true,
        });
        u2.approvals_resolved.push("a1".into());
        u2.questions.push(monocode_core::agent::Question {
            id: "q2".into(),
            title: "Q2".into(),
            items: Vec::new(),
            auto_resolve_at: None,
        });
        u2.questions_resolved.push("q1".into());
        u2.config_settings = Some(std::collections::HashMap::from([("b".into(), "2".into())]));
        u2.follow_up_errors.push(("f2".into(), "rejected".into()));

        let u3 = Update::rows_only(2, vec![row("tool", "v2", true)], "Streaming…".into());
        let mut u4 = Update::rows_only(
            1000,
            vec![
                row("assistant", "tail-2", true),
                row("assistant", "tail-3", false),
            ],
            "Ready".into(),
        );
        u4.delivered = Some("m0".into());
        u4.finished = true;
        u4.history_saved = true;
        assert!(u4.is_immediate());

        for u in [u1, u2, u3, u4] {
            apply_patch(&mut expected_sparse, u.start, u.rows.clone());
            tx.try_send(u).unwrap();
        }
        let first = rx.try_recv().unwrap();
        let coalesced = CoalescedUpdate::drain(first, &rx);
        assert!(rx.is_empty());
        assert_eq!(coalesced.patches.len(), 2);
        assert_eq!(coalesced.patches[0].0, 2);
        assert_eq!(coalesced.patches[0].1.len(), 1);
        assert_eq!(coalesced.patches[0].1[0].text, "v2");
        assert_eq!(coalesced.patches[1].0, 1000);
        assert_eq!(coalesced.patches[1].1.len(), 2);
        assert_eq!(coalesced.delivered, vec!["m0"]);
        assert_eq!(coalesced.follow_up_delivered, vec!["f1"]);
        assert_eq!(
            coalesced.follow_up_errors,
            vec![("f2".to_string(), "rejected".to_string())]
        );
        assert_eq!(
            coalesced
                .approvals
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a2"]
        );
        assert_eq!(coalesced.approvals_resolved, vec!["a1"]);
        assert_eq!(
            coalesced
                .questions
                .iter()
                .map(|q| q.id.as_str())
                .collect::<Vec<_>>(),
            vec!["q2"]
        );
        assert_eq!(coalesced.questions_resolved, vec!["q1"]);
        let cfg = coalesced.config_settings.unwrap();
        assert_eq!(cfg.get("a").map(String::as_str), Some("1"));
        assert_eq!(cfg.get("b").map(String::as_str), Some("2"));
        assert!(coalesced.finished);
        assert!(coalesced.history_saved);
        assert_eq!(coalesced.status, "Ready");

        for (start, rows) in coalesced.patches {
            apply_patch(&mut baseline, start, rows);
        }
        assert_eq!(baseline, expected_sparse);
    }

    #[test]
    fn coalesced_update_stops_before_finished_after_live_title_change() {
        let (tx, rx) = async_channel::bounded(8);
        let u1 = Update::rows_only(0, Vec::new(), "Working…".into());
        let mut u2 = Update::rows_only(0, Vec::new(), "Working…".into());
        u2.title = Some("Named by the host".into());
        assert!(u2.is_immediate());
        let mut u3 = Update::rows_only(0, Vec::new(), "Ready".into());
        u3.finished = true;

        tx.try_send(u1).unwrap();
        tx.try_send(u2).unwrap();
        tx.try_send(u3).unwrap();

        let first = rx.try_recv().unwrap();
        let live = CoalescedUpdate::drain(first, &rx);
        assert_eq!(live.title.as_deref(), Some("Named by the host"));
        assert!(!live.finished);

        let next = rx.try_recv().unwrap();
        let terminal = CoalescedUpdate::drain(next, &rx);
        assert!(terminal.finished);
        assert!(rx.is_empty());
    }
}
