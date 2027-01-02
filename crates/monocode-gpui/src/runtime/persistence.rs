//! UI batches stay responsive while the shared JSON transcript is saved at a
//! bounded cadence. Delivery receipts and settled turns always flush immediately.
use super::*;
use std::time::Instant;

// Match the desktop's routine-save window. Accepted messages and settled turns
// still commit immediately, independently of this streaming debounce.
const SHARED_SAVE_INTERVAL: Duration = Duration::from_millis(650);

pub(super) struct PendingSave {
    dirty: RowDelta,
    initial_message: Option<String>,
    context_dirty: bool,
    last_flush: Instant,
    interval: Duration,
    context_owner: Option<(String, String)>,
    /// The history itself has accepted rows of this turn. Only then are
    /// routine saves left to its journal.
    accepted: bool,
}

/// Save rows, and the usage that `usage` still allows, in one step. A long
/// history is decoded and merged on a read-only connection; the store is held
/// only to look for a quick way, and to store the result.
pub(super) fn save_rows(
    store: &Database,
    session: i64,
    patches: &[(usize, &[Row])],
    message: Option<&str>,
    streaming: bool,
    usage: impl Fn(&Store) -> Result<Option<monocode_core::context::Usage>, String>,
) -> Result<(), String> {
    let (ticket, pool) = {
        let store = locked(store)?;
        (
            store.history_ticket(session, patches, message)?,
            store.read_pool(),
        )
    };
    if let Some(ticket) = ticket
        && let Some(pool) = pool
        // A refusal is repeated below, against the newest state.
        && let Ok(prepared) =
            pool.read(|reader| reader.prepare_history(&ticket, patches, message))
    {
        let mut store = locked(store)?;
        let usage = usage(&store)?;
        if store.commit_history(prepared, usage.as_ref())? {
            return Ok(());
        }
    }
    let mut store = locked(store)?;
    let usage = usage(&store)?;
    if streaming {
        store.append_stream_journal(session, patches, usage.as_ref())
    } else if !patches.is_empty() {
        store.write_row_patches(session, patches, message, usage.as_ref())
    } else if let Some(usage) = usage {
        store.save_context_usage(session, &usage)
    } else {
        Ok(())
    }
}

/// Keeps the saves of a running turn checked against the history it loaded.
pub(super) struct HistoryPin(Database, i64);

impl HistoryPin {
    pub(super) fn new(store: &Database, session: i64) -> Result<Self, String> {
        locked(store)?.pin_history(session);
        Ok(Self(store.clone(), session))
    }
}

impl Drop for HistoryPin {
    fn drop(&mut self) {
        if let Ok(store) = locked(&self.0) {
            store.unpin_history(self.1);
        }
    }
}

impl PendingSave {
    pub(super) fn new(shared: bool, now: Instant) -> Self {
        Self {
            dirty: RowDelta::default(),
            initial_message: None,
            context_dirty: false,
            last_flush: now,
            interval: if shared {
                SHARED_SAVE_INTERVAL
            } else {
                Duration::ZERO
            },
            context_owner: None,
            accepted: false,
        }
    }

    pub(super) fn own_context(&mut self, provider: &str, account: &str) {
        self.context_owner = Some((provider.into(), account.into()));
    }

    // Stop can arrive during configuration or the first transaction. Keep
    // both the complete prompt and its acceptance id pending until committed.
    pub(super) fn begin_initial(&mut self, row: usize, message: Option<String>) {
        self.initial_message = message;
        self.changed(row);
    }

    pub(super) fn initial_saved(&mut self) {
        self.initial_message = None;
        self.dirty.clear();
    }

    pub(super) fn changed(&mut self, row: usize) {
        self.dirty.mark_tail(row);
    }

    pub(super) fn changed_row(&mut self, row: usize) {
        self.dirty.mark_row(row);
    }

    pub(super) fn context_changed(&mut self) {
        self.context_dirty = true;
    }

    pub(super) fn due(&self, boundary: bool, now: Instant) -> bool {
        (!self.dirty.is_empty() || self.context_dirty)
            && (boundary || now.saturating_duration_since(self.last_flush) >= self.interval)
    }

    /// Save pending changes to the conversation's own history.
    pub(super) fn flush(
        &mut self,
        store: &Database,
        session: i64,
        transcript: &impl TranscriptWindow,
        context: &monocode_core::context::Usage,
        now: Instant,
    ) -> Result<(), String> {
        self.save(store, session, transcript, context, now, false)
    }

    /// Save pending changes of a turn that still runs. They are as durable as
    /// a `flush`, but a long history is rewritten only once the turn settles.
    pub(super) fn stream(
        &mut self,
        store: &Database,
        session: i64,
        transcript: &impl TranscriptWindow,
        context: &monocode_core::context::Usage,
        now: Instant,
    ) -> Result<(), String> {
        self.save(store, session, transcript, context, now, true)
    }

    /// The turn ended: save what is pending, and leave its whole history where
    /// the desktop app and older versions read it.
    pub(super) fn settle(
        &mut self,
        store: &Database,
        session: i64,
        transcript: &impl TranscriptWindow,
        context: &monocode_core::context::Usage,
        now: Instant,
    ) -> Result<(), String> {
        self.flush(store, session, transcript, context, now)?;
        // Usage alone is saved without touching the history.
        locked(store)?.settle_stream_journal(session).map(|_| ())
    }

    fn save(
        &mut self,
        store: &Database,
        session: i64,
        transcript: &impl TranscriptWindow,
        context: &monocode_core::context::Usage,
        now: Instant,
        streaming: bool,
    ) -> Result<(), String> {
        if self.dirty.is_empty() && !self.context_dirty {
            return Ok(());
        }
        let patches = self.dirty.patches(transcript);
        save_rows(
            store,
            session,
            &patches,
            self.initial_message.as_deref(),
            streaming && self.accepted,
            |store| {
                if !self.context_dirty {
                    return Ok(None);
                }
                let selected = if let Some((provider, account)) = &self.context_owner {
                    store.context_owner_matches(session, provider, account)?
                } else {
                    true
                };
                Ok(selected.then_some(*context))
            },
        )?;
        self.accepted |= !patches.is_empty();
        self.initial_message = None;
        // Keep pending changes after a failed write so final cleanup retries.
        self.dirty.clear();
        self.context_dirty = false;
        self.last_flush = now;
        Ok(())
    }

    pub(super) fn accept(
        &mut self,
        store: &Database,
        session: i64,
        from: usize,
        transcript: &impl TranscriptWindow,
        message: &str,
        now: Instant,
    ) -> Result<(), String> {
        let patches = self.dirty.patches_with_tail(transcript, Some(from));
        save_rows(store, session, &patches, Some(message), false, |_| Ok(None))?;
        self.dirty.clear();
        self.last_flush = now;
        Ok(())
    }
}

/// Read without waiting for whoever is using the store.
pub(crate) fn read<T>(
    store: &Database,
    read: impl Fn(&Store) -> Result<T, String>,
) -> Result<T, String> {
    // The window registers its pool at startup. Only standalone stores
    // need the writer lock to discover a pool.
    let pool = match crate::shell::readers(store) {
        Some(pool) => Some(pool),
        None => locked(store)?.read_pool(),
    };
    if let Some(pool) = pool
        && let Ok(value) = pool.read(&read)
    {
        return Ok(value);
    }
    read(&*locked(store)?)
}

/// Load a conversation as `Store::load` does, without holding the store while
/// a long history is read and decoded.
pub(super) fn load_history(store: &Database, session: i64) -> Result<Transcript, String> {
    let (pool, known) = {
        let store = locked(store)?;
        (store.read_pool(), store.history_token(session))
    };
    if let Some(pool) = pool
        && let Ok((transcript, token)) =
            pool.read(|reader| Ok((reader.load(session)?, reader.history_token(session))))
    {
        let store = locked(store)?;
        // A save in between makes the loaded rows old; read them again below.
        if store.history_token(session) == known {
            if let Some(token) = token {
                store.adopt_history(session, token);
            }
            return Ok(transcript);
        }
    }
    locked(store)?.load(session)
}

pub(super) fn save_turn_receipt(
    store: &Database,
    session: i64,
    turn: usize,
    info: monocode_core::agent::TurnInfo,
) -> Result<(), String> {
    // The picker/composer may have changed during the run. Update only its
    // immutable turn receipts, using the latest settings revision.
    locked(store)?.save_turn_receipt(session, turn, info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::follow_up::{Message, State};

    fn conversation() -> (Database, i64, Transcript) {
        let mut store = Store::open_monocode(std::path::Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let mut transcript = Transcript::default();
        transcript.begin("user");
        transcript.append("Prompt");
        transcript.begin("assistant");
        store.write_rows(session.id, 0, &transcript.rows).unwrap();
        (Arc::new(Mutex::new(store)), session.id, transcript)
    }

    #[test]
    fn four_active_turns_release_large_histories_and_keep_absolute_rows() {
        let mut active = Vec::new();
        for _ in 0..4 {
            let mut history = Transcript::default();
            history.begin("assistant");
            history.append(&"x".repeat(20 * 1024 * 1024));
            let base = history.rows.len();
            let mut turn = ActiveTranscript::from_loaded(history);
            assert_eq!(turn.begin("user"), base);
            turn.append(&"问".repeat(2000));
            let reply = turn.begin("assistant");
            turn.drop_before(base);
            assert_eq!(turn.latest_turn_key(), reply);
            assert_eq!(turn.append("Answer"), reply);
            assert_eq!(turn.len(), reply + 1);
            assert!(turn.transcript.rows.capacity() < 10);
            active.push(turn);
        }
        assert_eq!(active.len(), 4);
    }

    #[test]
    fn dropped_history_keeps_absolute_steer_and_save_offsets() {
        let (store, id, history) = conversation();
        let old = history.rows.clone();
        let mut turn = ActiveTranscript::from_loaded(history);
        let start = turn.begin("user");
        turn.append("Question");
        turn.begin("assistant");
        turn.drop_before(start);
        let now = Instant::now();
        let mut pending = PendingSave::new(true, now);
        pending.changed(start);
        turn.append(&"段".repeat(2500));
        let steer = turn.begin("user");
        turn.append("Steer");
        let reply = turn.begin("assistant");
        assert_eq!(turn.latest_turn_key(), reply);
        pending
            .accept(&store, id, steer, &turn, "steer", now)
            .unwrap();
        pending.changed(turn.append("Done"));
        pending
            .flush(&store, id, &turn, &Default::default(), now)
            .unwrap();
        let saved = locked(&store).unwrap().load(id).unwrap();
        assert_eq!(&saved.rows[..start], old.as_slice());
        assert_eq!(&saved.rows[start..], turn.rows());
    }

    #[test]
    fn token_batches_coalesce_but_final_stop_flush_preserves_all_pending_rows() {
        let (store, id, mut transcript) = conversation();
        let now = Instant::now();
        let mut pending = PendingSave::new(true, now);
        for text in ["One ", "two ", "three"] {
            pending.changed(transcript.append(text));
        }
        assert!(!pending.due(false, now + Duration::from_millis(200)));
        assert!(!pending.due(false, now + Duration::from_millis(600)));
        assert!(pending.due(true, now + Duration::from_millis(200)));
        assert!(pending.due(false, now + SHARED_SAVE_INTERVAL));
        assert!(
            locked(&store).unwrap().load(id).unwrap().rows[1]
                .text
                .is_empty()
        );
        let stopped = transcript.begin("error");
        transcript.append("Stopped");
        pending.changed(stopped);
        pending
            .flush(&store, id, &transcript, &Default::default(), now)
            .unwrap();
        assert_eq!(
            locked(&store).unwrap().load(id).unwrap().rows,
            transcript.rows
        );
        assert!(!pending.due(true, now));
    }

    #[test]
    fn accepted_queue_message_flushes_prior_tokens_and_its_receipt_atomically() {
        let (store, id, mut transcript) = conversation();
        locked(&store)
            .unwrap()
            .save_follow_ups(
                id,
                &State {
                    revision: 1,
                    messages: vec![Message {
                        id: "queued".into(),
                        text: "Next".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        let now = Instant::now();
        let mut pending = PendingSave::new(true, now);
        pending.changed(transcript.append("Still streaming"));
        let from = transcript.begin("user");
        transcript.append("Next");
        pending
            .accept(&store, id, from, &transcript, "queued", now)
            .unwrap();
        let store = locked(&store).unwrap();
        assert_eq!(store.load(id).unwrap().rows, transcript.rows);
        assert!(store.follow_ups(id).unwrap().messages.is_empty());
        assert_eq!(
            store
                .setting(&format!("mono-delivered:{id}:queued"))
                .unwrap(),
            Some("1".into())
        );
    }

    #[test]
    fn background_flush_keeps_tail_but_never_overwrites_another_owners_usage() {
        let (store, id, mut transcript) = conversation();
        let now = Instant::now();
        let mut pending = PendingSave::new(true, now);
        for (provider, account, count) in [
            ("codex", monocode_core::accounts::DEFAULT, 10),
            ("pi", monocode_core::accounts::DEFAULT, 20),
            ("codex", "other", 30),
        ] {
            pending.own_context(provider, account);
            pending.context_changed();
            pending.changed(transcript.append("后台末段🙂"));
            let usage = monocode_core::context::Usage {
                used: count,
                window: Some(100),
            };
            pending.flush(&store, id, &transcript, &usage, now).unwrap();
            let saved = locked(&store).unwrap();
            assert_eq!(saved.context_usage(id).unwrap().unwrap().used, 10);
            assert_eq!(saved.load(id).unwrap().rows, transcript.rows);
        }
    }

    #[test]
    fn legacy_row_store_keeps_incremental_save_behavior() {
        let now = Instant::now();
        let mut pending = PendingSave::new(false, now);
        pending.changed(0);
        assert!(pending.due(false, now));
    }

    #[test]
    fn settled_turn_receipt_persists_without_a_view_and_keeps_newer_picker_settings() {
        let (store, id, transcript) = conversation();
        let mut settings = locked(&store).unwrap().agent_settings(id).unwrap().unwrap();
        settings.revision = 42;
        settings.model = Some("next-turn-model".into());
        locked(&store)
            .unwrap()
            .save_agent_settings(id, &settings)
            .unwrap();
        let started_at = transcript.rows[0].sent_at.unwrap();
        save_turn_receipt(
            &store,
            id,
            1,
            monocode_core::agent::TurnInfo {
                provider: "codex".into(),
                model: "Turn Model".into(),
                model_id: Some("turn-model".into()),
                provider_turn_id: Some("turn-id".into()),
                started_at: Some(started_at),
                duration_ms: 9000,
                duration_known: true,
                completed_at: Some(started_at + 9000),
                metrics: Some(monocode_core::agent::TurnMetrics {
                    output_tokens: 5,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let store = locked(&store).unwrap();
        let saved = store.agent_settings(id).unwrap().unwrap();
        assert_eq!(saved.revision, 42);
        assert_eq!(saved.model.as_deref(), Some("next-turn-model"));
        assert_eq!(saved.turns[&1].model, "Turn Model");
        assert_eq!(saved.turns[&1].duration_ms, 9000);
        assert_eq!(saved.turns[&1].provider_turn_id.as_deref(), Some("turn-id"));
        assert_eq!(store.load(id).unwrap().rows, transcript.rows);
    }

    #[test]
    fn cancelled_initial_delivery_replays_accepted_rows_in_the_final_update() {
        let (store, id, history) = conversation();
        let mut summary = locked(&store).unwrap().sessions().unwrap().pop().unwrap();
        // Even a regression in cancellation must never launch a real provider.
        summary.provider = "invalid-test-provider".into();
        let (tx, rx) = async_channel::bounded(8);
        let (_control, controls) = std::sync::mpsc::channel();
        run_turn(
            summary,
            "Accepted before stopping".into(),
            Settings::default(),
            controls,
            store.clone(),
            Arc::new(AtomicBool::new(true)),
            tx,
        );
        let result = rx.try_recv().unwrap();
        assert!(result.finished);
        assert_eq!(result.status, "Ready");
        assert_eq!(result.start, history.rows.len());
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0].text, "Accepted before stopping");
        assert_eq!(result.rows[1].role, "assistant");
        let mut visible = history.rows;
        visible.extend(result.rows);
        assert_eq!(visible, locked(&store).unwrap().load(id).unwrap().rows);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn first_write_failure_with_stop_is_not_ready_and_retry_includes_prompt() {
        for stopped in [true, false] {
            let dir = std::env::temp_dir().join(monocode_core::mono::new_id());
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("sessions.db");
            let store = Store::open_monocode(&path).unwrap();
            let summary = store.create("codex", dir.to_str().unwrap()).unwrap();
            let id = summary.id;
            rusqlite::Connection::open(&path).unwrap().execute_batch(
                "CREATE TRIGGER reject_initial BEFORE UPDATE OF blocks_json ON sessions
                 WHEN instr(NEW.blocks_json,'Keep this') > 0 AND json_array_length(NEW.blocks_json) <= 2
                 BEGIN SELECT RAISE(ABORT,'test busy'); END;"
            ).unwrap();
            let (tx, rx) = async_channel::bounded(8);
            let (_control, controls) = std::sync::mpsc::channel();
            run_turn_with_checkpoints(
                TurnInput {
                    summary,
                    prompt: "Keep this".into(),
                    settings: Settings::default(),
                },
                controls,
                Arc::new(Mutex::new(store)),
                Arc::new(AtomicBool::new(stopped)),
                tx,
                |_| panic!("the first save failed"),
                None,
            );
            let update = rx.try_recv().unwrap();
            assert!(update.finished && update.status != "Ready");
            assert_eq!(update.history_saved, !stopped);
            assert_eq!(update.rows[0].text, "Keep this");
            let rows = Store::read_monocode(&path).unwrap().load(id).unwrap().rows;
            if stopped {
                assert!(rows.is_empty());
            } else {
                assert_eq!(rows, update.rows);
                assert_eq!(rows[1].role, "assistant");
                assert_eq!(rows[2].role, "error");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn rejected_preflight_preserves_existing_history_without_a_provider_launch() {
        let (store, id, transcript) = conversation();
        let summary = locked(&store).unwrap().sessions().unwrap().pop().unwrap();
        let (tx, rx) = async_channel::bounded(2);
        let (_control, controls) = std::sync::mpsc::channel();
        run_turn(
            summary,
            "Unsent".into(),
            Settings {
                worktree_removed: true,
                mono_message_id: Some("not-accepted".into()),
                ..Default::default()
            },
            controls,
            store.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
        );
        let result = rx.try_recv().unwrap();
        assert!(result.finished);
        assert!(result.status.contains("worktree"));
        assert!(result.rows.is_empty());
        assert!(
            result.delivered.is_none(),
            "Rejected messages must stay queued"
        );
        assert_eq!(
            locked(&store).unwrap().load(id).unwrap().rows,
            transcript.rows
        );
    }

    #[test]
    fn worktree_creation_follows_message_acceptance_and_reports_the_checkout_in_the_final_update() {
        let root = std::env::temp_dir().join(format!(
            "monocode-optimistic-worktree-{}",
            monocode_core::mono::new_id()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-qm",
                "Initial",
            ],
        ] {
            let result = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", repo.to_str().unwrap()).unwrap();
        summary.provider = "invalid-test-provider".into();
        let id = summary.id;
        let store = Arc::new(Mutex::new(store));
        let (tx, rx) = async_channel::bounded(8);
        let (_control, controls) = std::sync::mpsc::channel();
        run_turn(
            summary,
            "Create the checkout".into(),
            Settings {
                new_worktree: true,
                ..Default::default()
            },
            controls,
            store.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
        );
        let first = rx.try_recv().unwrap();
        assert!(!first.finished);
        assert_eq!(first.status, "Creating worktree…");
        assert_eq!(first.rows[0].text, "Create the checkout");
        assert!(first.worktree_cwd.is_none());
        let created = rx.try_recv().unwrap();
        let cwd = created.worktree_cwd.unwrap();
        assert!(std::path::Path::new(&cwd).is_dir());
        let finished = rx.try_recv().unwrap();
        assert!(finished.finished);
        assert_eq!(finished.worktree_cwd.as_deref(), Some(cwd.as_str()));
        let store = locked(&store).unwrap();
        let settings = store.agent_settings(id).unwrap().unwrap();
        assert!(!settings.new_worktree);
        assert_eq!(settings.worktree_cwd.as_deref(), Some(cwd.as_str()));
        let rows = store.load(id).unwrap().rows;
        assert_eq!(
            rows.iter()
                .filter(|row| row.first && row.is_prompt())
                .count(),
            1
        );
        assert_eq!(rows[0].text, "Create the checkout");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn routine_flush_merges_body_and_context_usage_atomically_on_shared_store() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-persist-s1-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("sessions.db");
        let mut store = Store::open_monocode(&db_path).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let id = session.id;
        let persisted_id = store.persisted_session_id(id).unwrap();
        let mut transcript = Transcript::default();
        transcript.begin("user");
        transcript.append("Prompt text");
        transcript.begin("assistant");
        store.write_rows(id, 0, &transcript.rows).unwrap();
        let db: Database = Arc::new(Mutex::new(store));

        let now = Instant::now();
        let mut pending = PendingSave::new(true, now);
        pending.own_context("codex", monocode_core::accounts::DEFAULT);
        pending.changed(transcript.append("Streamed body"));
        pending.context_changed();
        let usage = monocode_core::context::Usage {
            used: 50,
            window: Some(200),
        };
        assert!(pending.due(false, now + SHARED_SAVE_INTERVAL));
        pending
            .flush(&db, id, &transcript, &usage, now + SHARED_SAVE_INTERVAL)
            .unwrap();
        let reader = Store::read_monocode(&db_path).unwrap();
        assert_eq!(reader.load(id).unwrap().rows, transcript.rows);
        assert_eq!(reader.context_usage(id).unwrap(), Some(usage));
        drop(reader);

        // Concurrent external change causes the merged flush to fail atomically:
        // neither rows nor context usage may advance, and pending stays dirty.
        let other = rusqlite::Connection::open(&db_path).unwrap();
        other
            .execute(
                "UPDATE sessions SET blocks_json=replace(blocks_json,'Prompt text','Other window') WHERE id=?1",
                [&persisted_id],
            )
            .unwrap();
        drop(other);
        pending.changed(transcript.append(" conflicting"));
        pending.context_changed();
        let next_usage = monocode_core::context::Usage {
            used: 999,
            window: Some(200),
        };
        let err = pending
            .flush(
                &db,
                id,
                &transcript,
                &next_usage,
                now + SHARED_SAVE_INTERVAL * 2,
            )
            .unwrap_err();
        assert!(err.contains("changed in another window"), "{err}");
        assert!(pending.due(true, now + SHARED_SAVE_INTERVAL * 2));
        assert_eq!(
            locked(&db).unwrap().context_usage(id).unwrap(),
            Some(usage),
            "context usage must not be written when the merged body save fails"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sparse_early_tool_flush_and_accept_only_emit_changed_patches_and_preserve_middle() {
        let (store, id, mut transcript) = conversation();
        let mut tool = monocode_core::tool::ToolCall::new("early", "Bash");
        tool.display = Some(serde_json::json!({"title": "early-fixture"}));
        let tool_row = transcript.begin("tool");
        transcript.rows[tool_row].text = serde_json::to_string(&tool).unwrap();
        for ix in 0..500 {
            transcript.begin("assistant");
            transcript.append(&format!("middle-row-{ix}"));
        }
        locked(&store)
            .unwrap()
            .write_rows(id, 0, &transcript.rows)
            .unwrap();

        let now = Instant::now();
        let mut pending = PendingSave::new(true, now);
        tool.output = "progress-1".into();
        transcript.rows[tool_row].text = serde_json::to_string(&tool).unwrap();
        pending.changed_row(tool_row);
        let patches = pending.dirty.patches(&transcript);
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].0, tool_row);
        assert_eq!(patches[0].1.len(), 1);
        pending
            .flush(&store, id, &transcript, &Default::default(), now)
            .unwrap();
        assert_eq!(
            locked(&store).unwrap().load(id).unwrap().rows,
            transcript.rows
        );

        // Combine another early tool update with an accepted steer at the tail.
        locked(&store)
            .unwrap()
            .save_follow_ups(
                id,
                &State {
                    revision: 1,
                    messages: vec![Message {
                        id: "steer-l2".into(),
                        text: "Steer now".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        tool.state = monocode_core::tool::ToolState::Completed;
        tool.output = "done-after-500".into();
        transcript.rows[tool_row].text = serde_json::to_string(&tool).unwrap();
        pending.changed_row(tool_row);
        let steer = transcript.begin("user");
        transcript.append("Steer now");
        transcript.begin("assistant");
        let accept_patches = pending.dirty.patches_with_tail(&transcript, Some(steer));
        assert_eq!(accept_patches.len(), 2);
        assert_eq!(
            (accept_patches[0].0, accept_patches[0].1.len()),
            (tool_row, 1)
        );
        assert_eq!((accept_patches[1].0, accept_patches[1].1.len()), (steer, 2));
        pending
            .accept(&store, id, steer, &transcript, "steer-l2", now)
            .unwrap();
        let guard = locked(&store).unwrap();
        assert_eq!(guard.load(id).unwrap().rows, transcript.rows);
        assert!(guard.follow_ups(id).unwrap().messages.is_empty());
    }

    #[test]
    fn a_turn_loads_its_history_from_a_reader_and_still_detects_other_windows() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-persist-reader-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("sessions.db");
        let mut store = Store::open_monocode(&db_path).unwrap();
        let id = store.create("codex", "/project").unwrap().id;
        let mut transcript = Transcript::default();
        transcript.begin("user");
        transcript.append("Prompt");
        store.write_rows(id, 0, &transcript.rows).unwrap();
        let pool = store.read_pool().unwrap();
        let store: Database = Arc::new(Mutex::new(store));
        {
            // Another task holds the store for long.
            let _busy = locked(&store).unwrap();
            let rows = pool.read(|reader| Ok(reader.load(id)?.rows)).unwrap();
            assert_eq!(rows, transcript.rows);
        }
        let mut loaded = load_history(&store, id).unwrap();
        assert_eq!(loaded.rows, transcript.rows);
        let from = loaded.begin("assistant");
        loaded.append("Reply");
        locked(&store)
            .unwrap()
            .write_rows(id, from, &loaded.rows[from..])
            .unwrap();

        let mut loaded = load_history(&store, id).unwrap();
        assert_eq!(loaded.rows.len(), 2);
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE sessions SET blocks_json=replace(blocks_json,'Prompt','Edited')",
                [],
            )
            .unwrap();
        loaded.append(" more");
        let error = locked(&store)
            .unwrap()
            .write_rows(id, from, &loaded.rows[from..])
            .unwrap_err();
        assert!(error.contains("changed in another window"), "{error}");
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_streaming_turn_rewrites_its_history_only_when_it_settles() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-persist-journal-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("sessions.db");
        let mut store = Store::open_monocode(&db_path).unwrap();
        let id = store.create("codex", "/project").unwrap().id;
        let mut transcript = Transcript::default();
        transcript.begin("user");
        transcript.append("Prompt");
        transcript.begin("assistant");
        store.write_rows(id, 0, &transcript.rows).unwrap();
        let store: Database = Arc::new(Mutex::new(store));
        let raw = || -> String {
            rusqlite::Connection::open(&db_path)
                .unwrap()
                .query_row("SELECT blocks_json FROM sessions", [], |row| row.get(0))
                .unwrap()
        };
        let now = Instant::now();
        let mut pending = PendingSave::new(true, now);
        let mut usage = monocode_core::context::Usage::default();
        // The first save of a turn proves that its history accepts rows.
        pending.changed(transcript.append("First "));
        pending
            .stream(&store, id, &transcript, &usage, now)
            .unwrap();
        let before = raw();
        assert!(before.contains("First "));
        for step in 1..=5 {
            pending.changed(transcript.append("streamed "));
            pending.context_changed();
            usage.used = step;
            pending
                .stream(&store, id, &transcript, &usage, now)
                .unwrap();
            assert_eq!(raw(), before);
            let reader = Store::read_monocode(&db_path).unwrap();
            assert_eq!(reader.load(id).unwrap().rows, transcript.rows);
            assert_eq!(reader.context_usage(id).unwrap(), Some(usage));
        }
        // Nothing is pending any more, yet settling still moves the journal.
        assert!(!pending.due(true, now));
        pending
            .settle(&store, id, &transcript, &usage, now)
            .unwrap();
        assert!(raw().contains("streamed streamed"));
        let saved = locked(&store).unwrap();
        assert_eq!(saved.load(id).unwrap().rows, transcript.rows);
        assert_eq!(saved.context_usage(id).unwrap(), Some(usage));
        drop(saved);
        let _ = std::fs::remove_dir_all(dir);
    }
}
