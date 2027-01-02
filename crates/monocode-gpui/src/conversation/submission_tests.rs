use super::*;
use gpui::{TestAppContext, WindowHandle};
use monocode_core::{store::Store, transcript::attachments};
use std::sync::Mutex;

fn conversation(cx: &mut TestAppContext) -> WindowHandle<Conversation> {
    let store = Store::open(Path::new(":memory:")).unwrap();
    // Fail after saving the turn, without ever launching a real provider.
    let mut summary = store
        .create("codex", "/missing/optimistic-send-project")
        .unwrap();
    summary.provider = "fixture".into();
    cx.update(|cx| {
        input::bind(cx);
        cx.open_window(Default::default(), |_, cx| {
            cx.new(|cx| {
                let mut view = Conversation::new(summary, Arc::new(Mutex::new(store)), cx);
                view.loaded = true;
                view
            })
        })
        .unwrap()
    })
}

#[gpui::test]
fn productive_local_resume_starts_a_new_retry_budget_at_the_next_quota(cx: &mut TestAppContext) {
    use monocode_core::usage::{Limit, now_ms};
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.settings.usage_limit = Some(Limit {
                resets_at: Some(now_ms() + 600_000),
                resume_at_reset: false,
            });
            view.set_usage_resume_at_reset(true, cx);
            view.settings.usage_limit.as_mut().unwrap().resets_at = Some(now_ms() - 10_000);
            view.tick_usage(cx);
            assert!(view.busy && view.auto_resume.in_flight);
            view.transcript.update(cx, |t, cx| {
                let next = t.source_rows().len();
                t.patch(
                    next,
                    vec![monocode_core::transcript::Row {
                        role: "assistant".into(),
                        text: "Finished the first part".into(),
                        first: true,
                        sent_at: None,
                    }],
                    cx,
                );
            });
            view.busy = false;
            view.auto_resume.started_at = Some(now_ms() - 4 * 3_600_000);
            view.auto_resume.attempts = accounts::MAX_AUTO_RESUME_ATTEMPTS;
            view.settings.usage_limit = Some(Limit {
                resets_at: Some(now_ms() + 600_000),
                resume_at_reset: false,
            });
            view.detect_usage_limit(cx);
            assert!(view.settings.usage_limit.as_ref().unwrap().resume_at_reset);
            assert_eq!(view.auto_resume.attempts, 0);
            assert!(view.auto_resume.retry_after.is_none());
            view.settings.usage_limit.as_mut().unwrap().resets_at = Some(now_ms() - 10_000);
            view.tick_usage(cx);
            assert!(view.busy && view.auto_resume.in_flight);
            assert_eq!(view.auto_resume.attempts, 1);
        })
        .unwrap();
}

#[gpui::test]
fn send_during_restore_never_replays_a_later_draft(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.history_unloaded = true;
            view.loading = true;
            view.input.update(cx, |i, cx| i.set_text("A".into(), cx));
            view.send(cx);
            assert!(view.attachment_error.as_ref().unwrap().contains("未发送"));
            assert!(view.history_actions.is_empty());
            view.input
                .update(cx, |i, cx| i.set_text("private B".into(), cx));
            view.attachments.push("/fixture/private".into());
            view.loading = false;
            view.history_unloaded = false;
            view.run_history_actions(cx);
            assert!(!view.busy);
            assert_eq!(view.input.read(cx).content, "private B");
            assert_eq!(view.attachments.len(), 1);
            assert!(view.transcript.read(cx).source_rows().is_empty());
        })
        .unwrap();
}

#[gpui::test]
fn quick_image_launch_acknowledges_only_a_started_submission(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(monocode_core::mono::new_id());
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("paste.png");
    std::fs::write(&file, b"fixture").unwrap();
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.loaded = false;
            view.attaching = true;
            let submit = |view: &mut Conversation, cx: &mut Context<Conversation>| {
                view.submit_prepared_quick(
                    "describe".into(),
                    Settings::default(),
                    vec![file.clone()],
                    cx,
                )
            };
            assert!(submit(view, cx).is_err());
            assert!(!view.busy);
            view.attaching = false;
            submit(view, cx).unwrap();
            assert!(view.busy);
            assert!(!view.loading_attachments());
            assert!(view.attachments.is_empty());
            let rows = view.transcript.read(cx).source_rows();
            let manifest = rows.iter().find(|r| r.role == attachments::ROLE).unwrap();
            assert_eq!(
                attachments::paths(manifest).unwrap(),
                std::slice::from_ref(&file)
            );
        })
        .unwrap();
    cx.run_until_parked();
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn due_resume_and_retry_never_take_the_next_drafts_files(cx: &mut TestAppContext) {
    for retry in [false, true] {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                let draft = std::path::PathBuf::from("/fixture/private.png");
                view.settings.usage_limit = Some(monocode_core::usage::Limit {
                    resets_at: Some(monocode_core::usage::now_ms() - 10_000),
                    resume_at_reset: true,
                });
                view.restoring_composer = true;
                view.tick_usage(cx);
                assert!(!view.busy);
                view.restoring_composer = false;
                view.attachments.push(draft.clone());
                view.tick_usage(cx);
                assert!(!view.busy);
                view.input
                    .update(cx, |input, cx| input.set_text("private".into(), cx));
                view.tick_usage(cx);
                assert!(view.settings.usage_limit.is_some());
                if retry {
                    view.launch_separate_prompt(
                        "retry".into(),
                        vec!["/fixture/original.png".into()],
                        true,
                        cx,
                    );
                } else {
                    view.resume_usage(cx);
                }
                assert!(view.busy);
                let (_, sent) = view.codex_auto_switch.active_turn_prompt.as_ref().unwrap();
                if retry {
                    assert_eq!(sent, &[std::path::PathBuf::from("/fixture/original.png")]);
                } else {
                    assert!(sent.is_empty());
                }
                assert_eq!(view.attachments, [draft]);
                assert_eq!(view.input.read(cx).content.as_ref(), "private");
            })
            .unwrap();
    }
}

#[gpui::test]
fn mono_dispatch_waits_for_every_provider_even_with_a_live_control_channel(
    cx: &mut TestAppContext,
) {
    let window = conversation(cx);
    let (send, receive) = std::sync::mpsc::channel();
    window
        .update(cx, |view, _, cx| {
            view.configure_mono(
                monocode_core::mono::Mono::default(),
                "/tmp".into(),
                Default::default(),
                cx,
            );
            view.busy = true;
            view.controls = Some(send);
            let message = monocode_core::mono::Message {
                id: "follow-up".into(),
                text: "is".into(),
                sent_at: Some(1234),
                internal: false,
                error: None,
                attachments: vec!["/tmp/image.png".into()],
            };
            for kind in Kind::ALL {
                view.summary.provider = kind.id().into();
                assert!(!view.mono_dispatch(&message, cx), "{kind:?}");
                assert!(view.busy && !view.stopping);
                assert!(receive.try_recv().is_err());
                assert!(view.mono_rows(cx).is_empty());
            }
            view.busy = false;
            view.stopping = true;
            assert!(!view.mono_dispatch(&message, cx));
            view.stopping = false;
            view.summary.provider = "fixture".into();
            view.mono_message_delivered(message.id.clone(), cx);
            assert!(
                !view.mono_dispatch(&message, cx),
                "an acknowledged message cannot be resent"
            );
            let second = monocode_core::mono::Message {
                id: "next".into(),
                ..message
            };
            assert!(view.mono_dispatch(&second, cx));
            assert!(view.busy);
            assert_eq!(view.settings.mono_sent_at, Some(1234));
            assert_eq!(
                view.settings.attachments,
                [std::path::PathBuf::from("/tmp/image.png")]
            );
            assert!(!view.mono_dispatch(&second, cx));
        })
        .unwrap();
}

#[gpui::test]
fn send_paints_before_storage_and_keeps_one_message_after_startup_failure(cx: &mut TestAppContext) {
    for text in [
        "First message".to_owned(),
        "🙂 café\n".repeat(400),
        String::new(),
    ] {
        let window = conversation(cx);
        let attachment = std::path::PathBuf::from("/missing/optimistic-attachment.png");
        let sent_at = window
            .update(cx, |view, _, cx| {
                view.attachments.push(attachment.clone());
                view.input
                    .update(cx, |input, cx| input.set_text(text.clone(), cx));
                view.send(cx);
                assert!(view.busy);
                assert!(view.summary.has_messages);
                assert!(view.input.read(cx).content.is_empty());
                assert!(view.attachments.is_empty());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    1
                );
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.is_prompt())
                        .map(|row| row.text.as_str())
                        .collect::<String>(),
                    text
                );
                assert_eq!(rows.last().unwrap().role, "assistant");
                let manifest = rows
                    .iter()
                    .find(|row| row.role == attachments::ROLE)
                    .unwrap();
                assert_eq!(
                    attachments::paths(manifest).unwrap(),
                    std::slice::from_ref(&attachment)
                );
                assert!(
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                        .is_empty(),
                    "the bubble must exist before the background save runs"
                );
                rows[0].sent_at
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(!view.busy);
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    1
                );
                assert_eq!(
                    rows[0].sent_at, sent_at,
                    "acceptance keeps the original send time"
                );
                assert_eq!(rows.last().unwrap().role, "error");
                assert_eq!(
                    rows,
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                );
                // A later send must append after the failed message, not replace it.
                view.input
                    .update(cx, |input, cx| input.set_text("Try again".into(), cx));
                view.send(cx);
                assert_eq!(
                    view.transcript
                        .read(cx)
                        .source_rows()
                        .iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    2
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    2
                );
                assert_eq!(
                    rows,
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                );
            })
            .unwrap();
    }
}

#[gpui::test]
fn worktree_setup_shows_the_prompt_immediately_and_preserves_it_on_failure(
    cx: &mut TestAppContext,
) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.settings.new_worktree = true;
            view.settings.plan = true;
            view.input.update(cx, |input, cx| {
                input.set_text("Start in a worktree".into(), cx)
            });
            view.send(cx);
            assert!(view.busy && view.preparing_worktree);
            assert_eq!(view.status, "Creating worktree…");
            assert!(view.input.read(cx).content.is_empty());
            assert!(!view.settings.plan);
            assert_eq!(
                view.transcript.read(cx).source_rows()[0].text,
                "Start in a worktree"
            );
            view.input
                .update(cx, |input, cx| input.set_text("Follow up".into(), cx));
            view.send(cx);
            assert_eq!(view.follow_ups.state.messages[0].text, "Follow up");
            assert_eq!(view.follow_ups.state.messages[0].mode, None);
            view.input
                .update(cx, |input, cx| input.set_text("Unsent draft".into(), cx));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |view, _, cx| {
            assert!(!view.busy && !view.preparing_worktree);
            assert_eq!(view.input.read(cx).content, "Unsent draft");
            assert!(view.follow_ups.state.paused);
            assert_eq!(view.follow_ups.state.messages[0].text, "Follow up");
            let rows = view.transcript.read(cx).source_rows();
            assert_eq!(rows[0].text, "Start in a worktree");
            assert_eq!(rows.last().unwrap().role, "error");
            assert_eq!(
                rows,
                locked(&view.store)
                    .unwrap()
                    .load(view.summary.id)
                    .unwrap()
                    .rows
            );
        })
        .unwrap();
}

#[gpui::test]
fn stopping_before_the_worker_runs_keeps_the_optimistic_message(cx: &mut TestAppContext) {
    for new_worktree in [false, true] {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.settings.new_worktree = new_worktree;
                view.input.update(cx, |input, cx| {
                    input.set_text("Keep this message".into(), cx)
                });
                view.send(cx);
                view.stop(cx);
                assert!(!view.busy);
                assert_eq!(
                    view.transcript.read(cx).source_rows()[0].text,
                    "Keep this message"
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(!view.stopping);
                assert!(!view.preparing_worktree);
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    1
                );
                assert_eq!(rows[0].text, "Keep this message");
                assert_eq!(
                    rows,
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                );
                let turns = locked(&view.store)
                    .unwrap()
                    .agent_settings(view.summary.id)
                    .unwrap()
                    .unwrap_or_default()
                    .turns;
                // Native stops leave no row; the closed receipt keeps the stop
                // for completion reports after a reload.
                assert_eq!(
                    monocode_core::response::turn_end(rows, &turns),
                    monocode_core::response::TurnEnd::Stopped
                );
            })
            .unwrap();
    }
}
