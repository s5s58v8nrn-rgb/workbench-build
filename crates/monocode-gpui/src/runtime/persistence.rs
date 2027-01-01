//! UI batches stay responsive while the shared JSON transcript is saved at a
//! bounded cadence. Delivery receipts and settled turns always flush immediately.
use super::*;
use std::time::Instant;

// Match the desktop's routine-save window. Accepted messages and settled turns
// still commit immediately, independently of this streaming debounce.
const SHARED_SAVE_INTERVAL: Duration = Duration::from_millis(650);

pub(super) struct PendingSave {
    dirty: RowDelta,
    context_dirty: bool,
    last_flush: Instant,
    interval: Duration,
    context_owner: Option<(String, String)>,
}

impl PendingSave {
    pub(super) fn new(shared: bool, now: Instant) -> Self {
        Self {
            dirty: RowDelta::default(),
            context_dirty: false,
            last_flush: now,
            interval: if shared {
                SHARED_SAVE_INTERVAL
            } else {
                Duration::ZERO
            },
            context_owner: None,
        }
    }

    pub(super) fn own_context(&mut self, provider: &str, account: &str) {
        self.context_owner = Some((provider.into(), account.into()));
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

    pub(super) fn flush(
        &mut self,
        store: &Database,
        session: i64,
        transcript: &impl TranscriptWindow,
        context: &monocode_core::context::Usage,
        now: Instant,
    ) -> Result<(), String> {
        if self.dirty.is_empty() && !self.context_dirty {
            return Ok(());
        }
        let mut store = locked(store)?;
        let usage = if self.context_dirty {
            let selected = if let Some((provider, account)) = &self.context_owner {
                store.context_owner_matches(session, provider, account)?
            } else {
                true
            };
            selected.then_some(context)
        } else {
            None
        };
        let patches = self.dirty.patches(transcript);
        if !patches.is_empty() {
            store.write_row_patches(session, &patches, None, usage)?;
        } else if let Some(usage) = usage {
            store.save_context_usage(session, usage)?;
        }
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
        locked(store)?.write_row_patches(session, &patches, Some(message), None)?;
        self.dirty.clear();
        self.last_flush = now;
        Ok(())
    }
}

pub(super) fn save_turn_receipt(
    store: &Database,
    session: i64,
    turn: usize,
    info: monocode_core::agent::TurnInfo,
) -> Result<(), String> {
    let store = locked(store)?;
    // The picker/composer may have changed during the run. Update only its
    // immutable turn receipts, using the latest settings revision.
    let mut settings = store.agent_settings(session)?.unwrap_or_default();
    settings.turns.insert(turn, info);
    store.save_agent_settings(session, &settings)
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
}
