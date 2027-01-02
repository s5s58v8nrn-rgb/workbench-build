//! Release inactive transcript payloads while the composer and provider live on.
use super::*;

pub(super) type HistoryAction = Box<dyn FnOnce(&mut Conversation, &mut Context<Conversation>)>;

impl Conversation {
    /// Subscribe once per conversation. The transcript itself has no store
    /// handle and must never guess which session owns its row indices.
    pub(crate) fn watch_patch_gaps(cx: &mut gpui::App) {
        cx.observe_new::<Self>(|chat, _, cx| {
            cx.subscribe(
                &chat.transcript,
                |chat, view, gap: &crate::transcript::PatchGap, cx| {
                    let id = chat.summary.id;
                    let epoch = gap.0;
                    log::warn!("reloading transcript after patch gap in session {id}");
                    if chat.is_remote() {
                        // Remote history belongs to the host. Its live turn loop
                        // already syncs while busy; otherwise refresh immediately.
                        view.update(cx, |v, cx| v.finish_gap_reload(epoch, Ok(Vec::new()), cx));
                        chat.refresh_remote_snapshot(cx);
                        return;
                    }
                    let store = chat.store.clone();
                    let writes = chat.writes.clone();
                    let work = cx.background_executor().spawn(async move {
                        writes.settle(&store);
                        read_history(&store, id, |_, _| Ok(())).map(|(history, ())| history.rows)
                    });
                    cx.spawn(async move |this, cx| {
                        let result = work.await;
                        let _ = this.update(cx, |chat, cx| {
                            if chat.summary.id == id && chat.transcript == view {
                                view.update(cx, |v, cx| v.finish_gap_reload(epoch, result, cx));
                                chat.sync_review(cx);
                            }
                        });
                    })
                    .detach();
                },
            )
            .detach();
        })
        .detach();
    }

    pub(super) fn history_load_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.auto_resume.pending_restore = false;
        self.status = error;
        self.usage_clock = None;
        self.history_failures = self.history_failures.saturating_add(1);
        if self.history_failures < accounts::MAX_AUTO_RESUME_ATTEMPTS {
            let delay = accounts::AutoResumeState::backoff_ms(self.history_failures);
            self.history_retry = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(delay as u64))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.history_retry = None;
                    if !crate::shell::exit::in_progress(cx) {
                        this.start_history_load(cx);
                    }
                });
            }));
        }
        cx.notify();
    }

    pub(super) fn retry_history_load(&mut self, cx: &mut Context<Self>) {
        self.history_retry = None;
        self.history_failures = 0;
        self.load(cx);
    }

    pub(super) fn history_load_succeeded(&mut self, cx: &mut Context<Self>) {
        self.history_retry = None;
        self.history_failures = 0;
        self.auto_resume.pending_restore = false;
        self.sync_usage_clock(cx);
    }

    pub(super) fn history_ready(&self) -> bool {
        self.loaded && !self.history_unloaded && !self.loading
    }
    pub(crate) fn needs_history_restore(&self) -> bool {
        self.history_unloaded
            || self.loading
            || self.history_failures != 0
            || (!self.loaded && self.summary.has_messages)
    }
    pub(crate) fn defer_history_action(
        &mut self,
        action: impl FnOnce(&mut Conversation, &mut Context<Conversation>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.history_actions.push_back(Box::new(action));
        self.load(cx);
    }
    pub(super) fn run_history_actions(&mut self, cx: &mut Context<Self>) {
        while self.history_ready() && !self.stopping && !self.editing_last_turn.pending() {
            let Some(action) = self.history_actions.pop_front() else {
                break;
            };
            action(self, cx);
        }
    }

    pub(super) fn preserve_new_composer(&self, cx: &gpui::App) -> bool {
        self.settings.mono.is_none()
            && (!self.input.read(cx).content.is_empty() || !self.attachments.is_empty())
    }
    pub(super) fn enqueue_restored_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        // The accepted prompt predates this composer draft. Queue it without
        // taking any files the user attached while history was restoring.
        let attachments = std::mem::take(&mut self.attachments);
        self.attachments = std::mem::take(&mut self.settings.attachments);
        let mode = if self.settings.orchestrator {
            Some("orchestrator")
        } else if self.settings.plan {
            Some("plan")
        } else if self.settings.operator {
            Some("operator")
        } else {
            None
        };
        self.enqueue_follow_up(prompt, mode.map(str::to_owned), cx);
        self.attachments = attachments;
    }
    pub(crate) fn history_loaded(&self) -> bool {
        self.loaded && !self.history_unloaded
    }
    pub(crate) fn history_weight(&self, cx: &gpui::App) -> usize {
        self.transcript.read(cx).history_weight()
    }
    /// Only a settled, saved conversation can lose its reconstructible payload.
    /// Keep drafts, queued messages and their edits in the live entity, and pin
    /// their history so row positions remain valid during background saves.
    pub(crate) fn unload_history(&mut self, cx: &mut Context<Self>) -> bool {
        // Suspending rows preserves the owning conversation and its queue.
        // Reload drains that queue before reading. Only retiring or reusing
        // the session itself requires can_release_session.
        if !self.history_loaded()
            || self.loading
            || self.busy
            || self.stopping
            || self.editing_last_turn.pending()
            || self
                .btw
                .as_ref()
                .is_some_and(|sheet| sheet.read(cx).is_open() || sheet.read(cx).is_running())
            || !self.settled_status()
            || self.settings.mono.is_some()
            || self.account_switching
            || self.preparing_worktree
            || self.planning_orchestration
            || self.orchestration_plan.is_some()
            || self.orchestration_progress.is_some()
            || self.settings.usage_limit.is_some()
            || !self.history_actions.is_empty()
            || self.mono_ui.external.is_some()
            || self.controls.is_some()
            || self.needs_approval()
            || self.attaching
            || !self.attachments.is_empty()
            || !self.input.read(cx).content.is_empty()
            || self.input.read(cx).is_composing()
            || self.follow_ups.state.revision != self.follow_ups.persisted
            || !self.follow_ups.state.messages.is_empty()
            || self.follow_ups.state.draft.is_some()
            || self.follow_ups.edit.is_some()
            || self.follow_ups.sending.is_some()
            || self.follow_ups.requested.is_some()
            || self.pending_search.is_some()
            || self.response_request.is_some()
            || self.response_menu.is_some()
        {
            return false;
        }
        let suspended = self
            .transcript
            .update(cx, |view, cx| view.suspend_history(cx));
        self.history_unloaded = suspended;
        if suspended && self.is_remote() {
            self.release_remote_snapshot();
        }
        if suspended {
            self.completion
                .update(cx, |completion, _| completion.release_files());
        }
        suspended
    }
    /// Ready, or the saved failure of the last turn (an error or interrupted
    /// turn whose rows are in storage). Anything else, such as a failed save,
    /// pins the history in memory.
    pub(super) fn settled_status(&self) -> bool {
        self.status == "Ready" || self.settled_failure.as_deref() == Some(self.status.as_str())
    }
    /// Restore only the payload. A history cache miss must not replace live
    /// settings, queued state, composer text, attachments or provider controls.
    pub(super) fn reload_history(&mut self, cx: &mut Context<Self>) {
        if self.is_remote() {
            self.refresh_remote_snapshot(cx);
            return;
        }
        if self.loading || !self.history_unloaded {
            return;
        }
        self.loading = true;
        let id = self.summary.id;
        let store = self.store.clone();
        let mono = self.settings.mono.is_some();
        let work = cx.background_executor().spawn(async move {
            let (history, (turns, before)) = read_history(&store, id, |store, _| {
                Ok((
                    store.agent_settings(id)?.unwrap_or_default().turns,
                    store.history_before(id)?,
                ))
            })?;
            Ok::<_, String>((
                crate::transcript::PreparedHistory::new(history.rows, mono),
                turns,
                before,
            ))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok((history, turns, before)) => {
                        this.settings.turns = turns.clone();
                        let pager = this.history_pager();
                        this.transcript.update(cx, |view, cx| {
                            view.set_turns(turns);
                            view.restore_prepared_history(history, cx);
                            view.set_history_pager(before, Some(pager));
                        });
                        this.history_unloaded = false;
                        this.history_load_succeeded(cx);
                        this.sync_review(cx);
                        // Keep a settled failure (and its retry notice).
                        if !this.settled_status() {
                            this.status = "Ready".into();
                        }
                        if let Some((row, query)) = this.pending_search.take() {
                            this.reveal_search(row, query, cx);
                        }
                        this.run_history_actions(cx);
                        this.pump_follow_ups(cx);
                        this.mono_flush_external(cx);
                    }
                    Err(error) => {
                        this.history_load_failed(error, cx);
                        return;
                    }
                }
                cx.emit(SessionChanged);
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use monocode_core::{store::Store, transcript::Row};
    use std::sync::Mutex;

    #[gpui::test]
    fn failed_visible_loads_stop_at_the_cap_and_allow_explicit_retry(cx: &mut TestAppContext) {
        let root = std::env::temp_dir().join(monocode_core::mono::new_id());
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("load.db");
        let store = Store::open(&path).unwrap();
        let summary = store.create("codex", "/fixture").unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        let view = cx.new(|cx| Conversation::new(summary, Arc::new(Mutex::new(store)), cx));
        let events = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let count = events.clone();
            cx.subscribe(&view, move |_, _: &SessionChanged, _| {
                count.set(count.get() + 1)
            })
            .detach();
        });
        for suspended in [false, true] {
            db.execute_batch("ALTER TABLE native_rows RENAME TO unavailable")
                .unwrap();
            let before = events.get();
            view.update(cx, |v, cx| {
                if suspended {
                    v.transcript.update(cx, |t, cx| t.visible(false, cx));
                    assert!(v.unload_history(cx));
                }
                v.load(cx);
            });
            for attempt in 1..=accounts::MAX_AUTO_RESUME_ATTEMPTS {
                cx.run_until_parked();
                view.update(cx, |v, cx| {
                    for _ in 0..10 {
                        v.load(cx);
                    }
                    assert!(!v.loading);
                    assert_eq!(v.history_failures, attempt);
                    assert_eq!(
                        v.history_retry.is_some(),
                        attempt < accounts::MAX_AUTO_RESUME_ATTEMPTS
                    );
                });
                assert_eq!(events.get(), before);
                cx.executor()
                    .advance_clock(std::time::Duration::from_millis(
                        accounts::AutoResumeState::backoff_ms(attempt) as u64,
                    ));
            }
            db.execute_batch("ALTER TABLE unavailable RENAME TO native_rows")
                .unwrap();
            view.update(cx, |v, cx| v.retry_history_load(cx));
            cx.run_until_parked();
            view.update(cx, |v, _| {
                assert!(v.history_ready());
                assert_eq!(v.history_failures, 0);
            });
        }
        drop(db);
        drop(view);
        let _ = std::fs::remove_dir_all(root);
    }

    #[gpui::test]
    fn patch_gap_reloads_only_its_session_and_keeps_newer_stream_rows(cx: &mut TestAppContext) {
        cx.update(Conversation::watch_patch_gaps);
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let row = |text: &str| Row {
            role: "assistant".into(),
            text: text.into(),
            first: true,
            sent_at: None,
        };
        store
            .write_rows(session.id, 0, &[row("old"), row("missing")])
            .unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Arc::new(Mutex::new(store)), cx));
        let view = cx.update(|cx| chat.read(cx).transcript.clone());
        view.update(cx, |view, cx| {
            view.patch(usize::MAX, vec![row("invalid")], cx);
            view.patch(2, vec![row("draft")], cx);
            view.patch(2, vec![row("final")], cx);
            view.patch(0, vec![row("live")], cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let rows = view.read(cx).source_rows();
            assert_eq!(
                rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
                ["live", "missing", "final"]
            );
        });
    }

    #[gpui::test]
    fn patch_gap_drains_a_deferred_write_before_reading_history(cx: &mut TestAppContext) {
        cx.update(Conversation::watch_patch_gaps);
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let id = session.id;
        let chat = cx.new(|cx| Conversation::new(session, Arc::new(Mutex::new(store)), cx));
        let view = chat.update(cx, |chat, _| {
            let (done, _) = async_channel::bounded(1);
            chat.writes.queue().push_back((
                Box::new(move |db| {
                    db.write_rows(
                        id,
                        0,
                        &[Row {
                            role: "assistant".into(),
                            text: "queued before gap".into(),
                            first: true,
                            sent_at: None,
                        }],
                    )
                }),
                done,
            ));
            chat.transcript.clone()
        });
        view.update(cx, |view, cx| {
            view.patch(
                2,
                vec![Row {
                    role: "assistant".into(),
                    text: "later".into(),
                    first: true,
                    sent_at: None,
                }],
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(chat.read(cx).writes.is_idle());
            assert_eq!(view.read(cx).source_rows()[0].text, "queued before gap");
        });
    }

    #[gpui::test]
    fn patch_gap_does_not_resurrect_replaced_history(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        let row = |text: &str| Row {
            role: "user".into(),
            text: text.into(),
            first: true,
            sent_at: None,
        };
        view.update(cx, |view, cx| {
            view.patch(2, vec![row("stale")], cx);
            view.replace_history(vec![row("replacement")], cx);
            view.finish_gap_reload(0, Ok(vec![row("old"), row("missing")]), cx);
            assert_eq!(view.source_rows(), &[row("replacement")]);
        });
    }

    #[gpui::test]
    fn history_eviction_keeps_live_state_and_pins_drafts_running_and_failed_saves(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Arc::new(Mutex::new(store)), cx));
        chat.update(cx, |chat, cx| {
            chat.loaded = true;
            chat.status = "Ready".into();
            chat.settings.revision = 7;
            chat.settings.model = Some("chosen-model".into());
            chat.transcript.update(cx, |view, cx| {
                view.visible(false, cx);
                view.patch(
                    0,
                    vec![Row {
                        role: "assistant".into(),
                        text: "Saved answer".into(),
                        first: true,
                        sent_at: None,
                    }],
                    cx,
                );
            });
            chat.busy = true;
            assert!(!chat.unload_history(cx));
            chat.busy = false;
            chat.status = "Could not save history".into();
            assert!(!chat.unload_history(cx));
            chat.status = "Ready".into();
            chat.attachments.push("/tmp/unsent-image.png".into());
            assert!(!chat.unload_history(cx));
            chat.attachments.clear();
            chat.input
                .update(cx, |input, cx| input.set_text("Unsent draft".into(), cx));
            assert!(!chat.unload_history(cx));
            assert_eq!(chat.input.read(cx).content, "Unsent draft");
            chat.input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            chat.follow_ups.state.revision = 2;
            chat.follow_ups.persisted = 1;
            assert!(!chat.unload_history(cx));
            chat.follow_ups.persisted = 2;
            assert!(chat.unload_history(cx));
            assert!(!chat.history_loaded());
            assert!(chat.loaded, "composer/settings lifecycle remains loaded");
            assert_eq!(chat.settings.revision, 7);
            assert_eq!(chat.settings.model.as_deref(), Some("chosen-model"));
            assert_eq!(chat.follow_ups.state.revision, 2);
            assert_eq!(chat.history_weight(cx), 0);
        });
    }

    #[gpui::test]
    fn a_saved_failed_or_interrupted_turn_releases_history_and_keeps_its_retry(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Arc::new(Mutex::new(store)), cx));
        let fill = |chat: &mut Conversation, cx: &mut Context<Conversation>| {
            chat.loaded = true;
            chat.history_unloaded = false;
            chat.transcript.update(cx, |view, cx| {
                view.visible(false, cx);
                view.patch(
                    0,
                    vec![Row {
                        role: "user".into(),
                        text: "Do the thing".into(),
                        first: true,
                        sent_at: None,
                    }],
                    cx,
                );
            });
        };
        chat.update(cx, |chat, cx| {
            fill(chat, cx);
            // A failed save is not settled: its rows exist only in memory.
            chat.status = "Could not save history".into();
            chat.settled_failure = None;
            assert!(!chat.unload_history(cx));
            // A different status than the settled one stays pinned too.
            chat.settled_failure = Some(crate::runtime::EARLY_EXIT.into());
            assert!(!chat.unload_history(cx));
            // The interrupted turn's rows were saved: release them, but keep
            // the status and the retry payload on the live entity.
            chat.status = crate::runtime::EARLY_EXIT.into();
            chat.turn_recovery.retry = Some(("Do the thing".into(), Vec::new()));
            assert!(chat.unload_history(cx));
            assert!(!chat.history_loaded());
            assert_eq!(chat.history_weight(cx), 0);
            assert_eq!(chat.status, crate::runtime::EARLY_EXIT);
            assert!(chat.turn_recovery.retry.is_some());
            assert!(chat.recovery_failure_notice().is_some());
        });
        // Reloading restores the rows without resetting the failure to Ready,
        // so the retry notice is still offered.
        chat.update(cx, |chat, cx| chat.reload_history(cx));
        cx.run_until_parked();
        chat.update(cx, |chat, cx| {
            assert!(chat.history_loaded());
            assert_eq!(chat.status, crate::runtime::EARLY_EXIT);
            assert!(chat.recovery_failure_notice().is_some());
            // A provider error whose error row was saved is released as well.
            chat.status = "Codex: model overloaded".into();
            chat.settled_failure = Some("Codex: model overloaded".into());
            assert!(chat.unload_history(cx));
        });
        chat.update(cx, |chat, cx| chat.reload_history(cx));
        cx.run_until_parked();
        chat.update(cx, |chat, _| {
            assert!(chat.history_loaded());
            assert_eq!(chat.status, "Codex: model overloaded");
        });
    }

    #[gpui::test]
    fn hidden_mutations_wait_for_history_without_changing_settings_or_receipts(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Arc::new(Mutex::new(store)), cx));
        chat.update(cx, |chat, cx| {
            chat.loaded = true;
            chat.history_unloaded = true;
            // Keep the test's restore under its own control; no provider runs.
            chat.loading = true;
            chat.settings.revision = 17;
            chat.settings.mono_message_id = Some("delivery-receipt".into());
            chat.model = Some("original-model".into());
            chat.input
                .update(cx, |input, cx| input.set_text("Unsent draft".into(), cx));
            let transfer = Settings {
                revision: 99,
                model: Some("new-model".into()),
                ..Default::default()
            };
            chat.quick_submit("Queued API prompt".into(), transfer, cx);
            assert!(!chat.busy);
            assert_eq!(chat.settings.revision, 17);
            assert_eq!(chat.model.as_deref(), Some("original-model"));
            assert_eq!(
                chat.settings.mono_message_id.as_deref(),
                Some("delivery-receipt")
            );
            assert_eq!(chat.input.read(cx).content, "Unsent draft");
            assert_eq!(chat.history_actions.len(), 1);
            assert!(!chat.ready_for_external(cx));
            assert!(chat.mono_post("assistant", "Report".into(), cx).is_err());
            assert!(chat.transcript.read(cx).source_rows().is_empty());
            // Replace the launch intent with observable, provider-free work to
            // verify FIFO actions cannot run against the empty suspended view.
            chat.history_actions.clear();
            chat.defer_history_action(
                |chat, cx| {
                    assert_eq!(
                        chat.transcript.read(cx).source_rows()[0].text,
                        "Restored history"
                    );
                    chat.settings.revision += 1;
                },
                cx,
            );
            chat.defer_history_action(
                |chat, _| {
                    assert_eq!(chat.settings.revision, 18);
                    chat.settings.revision += 1;
                },
                cx,
            );
            chat.run_history_actions(cx);
            assert_eq!(chat.settings.revision, 17);
            assert_eq!(chat.history_actions.len(), 2);
            chat.transcript.update(cx, |view, cx| {
                view.restore_history(
                    vec![Row {
                        role: "user".into(),
                        text: "Restored history".into(),
                        first: true,
                        sent_at: None,
                    }],
                    cx,
                )
            });
            chat.history_unloaded = false;
            chat.loading = false;
            chat.run_history_actions(cx);
            assert_eq!(chat.settings.revision, 19);
            assert!(chat.history_actions.is_empty());
            assert_eq!(
                chat.settings.mono_message_id.as_deref(),
                Some("delivery-receipt")
            );
            chat.follow_ups.state.paused = true;
            chat.attachments.push("/tmp/new-composer-image.png".into());
            assert!(chat.preserve_new_composer(cx));
            chat.enqueue_restored_prompt("Accepted before restore".into(), cx);
            assert_eq!(chat.input.read(cx).content, "Unsent draft");
            assert_eq!(
                chat.attachments,
                vec![std::path::PathBuf::from("/tmp/new-composer-image.png")]
            );
            assert_eq!(
                chat.follow_ups.state.messages[0].text,
                "Accepted before restore"
            );
            assert!(chat.follow_ups.state.messages[0].attachments.is_empty());
        });
    }

    #[gpui::test]
    fn restored_external_prompt_keeps_its_files_separate_from_new_composer_files(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Arc::new(Mutex::new(store)), cx));
        chat.update(cx, |chat, cx| {
            chat.loaded = true;
            chat.follow_ups.state.paused = true;
            chat.input
                .update(cx, |input, cx| input.set_text("New draft".into(), cx));
            chat.attachments.push("/tmp/new-draft.png".into());
            chat.settings
                .attachments
                .push("/tmp/accepted-prompt.png".into());
            chat.enqueue_restored_prompt("Accepted prompt".into(), cx);
            assert_eq!(chat.input.read(cx).content, "New draft");
            assert_eq!(
                chat.attachments,
                vec![std::path::PathBuf::from("/tmp/new-draft.png")]
            );
            assert!(chat.settings.attachments.is_empty());
            let queued = &chat.follow_ups.state.messages[0];
            assert_eq!(queued.text, "Accepted prompt");
            assert_eq!(
                queued.attachments,
                vec![std::path::PathBuf::from("/tmp/accepted-prompt.png")]
            );
            assert!(!chat.busy);
        });
    }
}
