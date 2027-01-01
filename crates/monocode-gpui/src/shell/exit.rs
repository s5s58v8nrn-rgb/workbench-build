//! The one way out of the app. The menu, ⌘Q, the window's close button, the
//! menu bar item, the Dock, logging out, Reload and a finished update all
//! arrive here, and go through the same steps: ask about unsaved files and
//! running agents, save notes and turns, wait out an update's file swap, stop
//! child processes, then leave. Any step can call the whole thing off.
use super::*;
use crate::{
    i18n::{t, tf},
    notifications::updater,
};
use gpui::{AsyncApp, WindowHandle};
use std::time::Duration;

/// How long stopped turns may take to save before the user is asked.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(15);
/// An update swaps files and may wait for an administrator password.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(50);

pub(crate) enum Exit {
    Quit,
    Restart,
    /// Quit so an installed update at this path can start.
    Relaunch(std::path::PathBuf),
}

#[derive(Default)]
struct State {
    pending: Option<Exit>,
    approved: bool,
    // A cancelled prompt must not silently clear an outstanding turn error.
    stopped: Vec<Entity<Conversation>>,
}
impl gpui::Global for State {}

/// An exit is being decided or carried out, so no new work should start.
pub(crate) fn in_progress(cx: &App) -> bool {
    cx.try_global::<State>()
        .is_some_and(|state| state.pending.is_some())
}

/// The answer to a quit the system asks for. `false` holds it until the same
/// steps as any other exit have finished.
pub(crate) fn system_may_quit(cx: &mut App) -> bool {
    if cx.default_global::<State>().approved {
        return true;
    }
    request(Exit::Quit, cx);
    false
}

pub(crate) fn request(exit: Exit, cx: &mut App) {
    let state = cx.default_global::<State>();
    let running = state.pending.is_some();
    // An update that finishes while a quit waits for it should still relaunch.
    if !running || matches!(exit, Exit::Relaunch(_)) {
        state.pending = Some(exit);
    }
    if running {
        // Asked again: bring the question already on screen to the front.
        cx.defer(|cx| {
            if let Some(window) = shell_window(cx) {
                let _ = window.update(cx, |_, window, cx| {
                    window.activate_window();
                    cx.activate(true);
                });
            }
        });
        return;
    }
    cx.spawn(async move |cx| {
        if !confirm(cx).await || !save(cx).await || !wait_for_update(cx).await {
            cx.update(stay);
            return;
        }
        // Do not terminate providers if staging the relaunch itself fails.
        let relaunch = cx.update(|cx| match &cx.default_global::<State>().pending {
            Some(Exit::Relaunch(path)) => Some(path.clone()),
            _ => None,
        });
        if let Some(path) = relaunch
            && let Err(error) = monocode_core::app_update::schedule_relaunch(&path)
        {
            cx.update(|cx| {
                updater::relaunch_failed(&error, cx);
                stay(cx);
            });
            return;
        }
        // Tests must not stop other tests' registered children.
        #[cfg(not(test))]
        cx.background_executor()
            .spawn(async { monocode_core::process::shutdown_all() })
            .await;
        cx.update(leave);
    })
    .detach();
}

fn leave(cx: &mut App) {
    let state = cx.default_global::<State>();
    let restart = matches!(state.pending, Some(Exit::Restart));
    state.approved = true;
    if restart {
        cx.restart();
    } else {
        cx.quit();
    }
}

fn stay(cx: &mut App) {
    cx.default_global::<State>().pending = None;
    updater::resume(cx);
    cx.cancel_quit();
    cx.defer(|cx| {
        if let Some(window) = shell_window(cx) {
            let _ = window.update(cx, |shell, _, cx| shell.wake_usage_resumes(cx));
        }
    });
}

fn shell_window(cx: &App) -> Option<WindowHandle<Shell>> {
    cx.windows()
        .into_iter()
        .find_map(|window| window.downcast::<Shell>())
}

fn with_shell<R>(
    cx: &AsyncApp,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) -> R,
) -> Option<R> {
    cx.update(|cx| shell_window(cx)?.update(cx, f).ok())
}

/// Shows a question over the workspace, unhiding it first. Losing the
/// question, like having no window, selects the cancellation index.
async fn ask(
    cx: &AsyncApp,
    title: &str,
    detail: &str,
    answers: &[&'static str],
    unattended: usize,
) -> usize {
    let shown = with_shell(cx, |_, window, cx| {
        window.activate_window();
        cx.activate(true);
        window.prompt(gpui::PromptLevel::Warning, title, Some(detail), answers, cx)
    });
    match shown {
        Some(answer) => answer.await.unwrap_or(unattended),
        None => unattended,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Risk {
    unsaved_files: bool,
    running: usize,
}

/// The first question's title, detail and confirmation, if one is needed.
fn confirmation(restart: bool, risk: Risk) -> Option<(&'static str, String, &'static str)> {
    let count = risk.running.to_string();
    if restart {
        let detail = if risk.unsaved_files {
            t("shell.reload.detail_unsaved")
        } else {
            t("shell.reload.detail")
        };
        return Some((
            t("shell.reload.title"),
            detail.into(),
            t("shell.reload.confirm"),
        ));
    }
    match (risk.unsaved_files, risk.running) {
        (false, 0) => None,
        (true, 0) => Some((
            t("shell.quit_unsaved.title"),
            t("shell.quit_unsaved.detail").into(),
            t("shell.quit_unsaved.confirm"),
        )),
        (true, _) => Some((
            t("shell.quit_unsaved.title"),
            tf("shell.quit_unsaved.detail_running", &[("count", &count)]),
            t("shell.quit_unsaved.confirm"),
        )),
        (false, _) => Some((
            t("shell.quit_running.title"),
            tf("shell.quit_running.detail", &[("count", &count)]),
            t("shell.quit_running.confirm"),
        )),
    }
}

async fn confirm(cx: &AsyncApp) -> bool {
    let restart =
        cx.update(|cx| matches!(cx.default_global::<State>().pending, Some(Exit::Restart)));
    let Some(risk) = with_shell(cx, |shell, _, cx| shell.exit_risk(cx)) else {
        return true;
    };
    let Some((title, detail, go)) = confirmation(restart, risk) else {
        return true;
    };
    ask(cx, title, &detail, &[go, t("common.cancel")], 1).await == 0
}

enum Problem {
    Failed(String),
    Turn(String),
    TimedOut,
}

/// Saves notes and turns, retrying as often as the user asks.
async fn save(cx: &AsyncApp) -> bool {
    let mut stopped = cx.update(|cx| cx.default_global::<State>().stopped.clone());
    loop {
        let result = settle(&mut stopped, cx).await;
        cx.update(|cx| cx.default_global::<State>().stopped = stopped.clone());
        let (title, detail, again) = match result {
            Ok(()) => return true,
            Err(Problem::Turn(error)) => {
                // A finished runtime cannot replay its last write. Never
                // pretend that retrying the note flush could repair it.
                let answers = [t("common.cancel"), t("shell.quit_save.force")];
                return ask(cx, t("shell.quit_save.failed"), &error, &answers, 0).await == 1;
            }
            Err(Problem::Failed(error)) => (
                t("shell.quit_save.failed"),
                error,
                t("shell.quit_save.retry"),
            ),
            Err(Problem::TimedOut) => (
                t("shell.quit_save.slow"),
                tf(
                    "shell.quit_save.slow_detail",
                    &[("seconds", &SETTLE_TIMEOUT.as_secs().to_string())],
                ),
                t("shell.quit_save.wait"),
            ),
        };
        let answers = [again, t("shell.quit_save.force"), t("common.cancel")];
        match ask(cx, title, &detail, &answers, 2).await {
            0 => continue,
            1 => return true,
            _ => return false,
        }
    }
}

async fn settle(stopped: &mut Vec<Entity<Conversation>>, cx: &AsyncApp) -> Result<(), Problem> {
    let Some(begun) = with_shell(cx, |shell, _, cx| shell.save_for_exit(cx)) else {
        return Ok(());
    };
    for view in begun.map_err(Problem::Failed)? {
        if !stopped.contains(&view) {
            stopped.push(view);
        }
    }
    let mut waited = Duration::ZERO;
    while cx.update(|cx| {
        stopped.iter().any(|view| view.read(cx).holds_exit())
            || shell_window(cx)
                .and_then(|window| window.read(cx).ok())
                .is_some_and(|shell| shell.saving_for_exit(cx))
    }) {
        if waited >= SETTLE_TIMEOUT {
            return Err(Problem::TimedOut);
        }
        cx.background_executor().timer(POLL).await;
        waited += POLL;
    }
    // A turn whose last rows never reached the store says so in its status.
    let failure = cx.update(|cx| {
        stopped
            .iter()
            .find_map(|view| view.read(cx).unsaved_stop().map(str::to_owned))
    });
    failure.map_or(Ok(()), |error| {
        Err(Problem::Turn(crate::i18n::message_label(&error).to_owned()))
    })
}

/// Leaving mid-swap would break the installed app, so this can only be waited
/// out or cancelled.
async fn wait_for_update(cx: &AsyncApp) -> bool {
    let mut waited = Duration::ZERO;
    while cx.update(|cx| updater::defer_quit(cx)) {
        if waited >= UPDATE_TIMEOUT {
            waited = Duration::ZERO;
            let answers = [t("shell.quit_save.wait"), t("common.cancel")];
            let title = t("shell.quit_update.title");
            if ask(cx, title, t("shell.quit_update.detail"), &answers, 1).await != 0 {
                return false;
            }
        }
        cx.background_executor().timer(POLL).await;
        waited += POLL;
    }
    true
}

impl Shell {
    /// Every conversation that may run a turn on this machine.
    fn local_turns(&self, cx: &App) -> Vec<Entity<Conversation>> {
        let mut views: Vec<_> = self.sessions.values().cloned().collect();
        if let Some(monos) = &self.monos {
            views.extend(monos.read(cx).conversations());
        }
        views.retain(|view| view.read(cx).holds_exit());
        views
    }

    fn exit_risk(&self, cx: &App) -> Risk {
        Risk {
            unsaved_files: self.unsaved_files(cx),
            running: self
                .local_turns(cx)
                .iter()
                .filter(|view| view.read(cx).busy)
                .count(),
        }
    }

    /// Saves the open note and stops running turns; the turns save themselves
    /// as they settle. Notes come first, so a failure leaves agents running.
    fn save_for_exit(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Vec<Entity<Conversation>>, String> {
        if let Some(notes) = self.notes.clone() {
            notes.update(cx, |notes, cx| notes.save_now(cx))?;
        }
        let turns = self.local_turns(cx);
        for view in &turns {
            view.update(cx, |view, cx| {
                view.stop_if_busy(cx);
                // The first stop may only have ended an edit of the last turn.
                view.stop_if_busy(cx);
            });
        }
        Ok(turns)
    }

    fn saving_for_exit(&self, cx: &App) -> bool {
        self.group_writes
            .as_ref()
            .is_some_and(|task| !task.is_ready())
            || self.automation_state.saving()
            || self
                .monos
                .as_ref()
                .is_some_and(|monos| monos.read(cx).saving())
            || !self.local_turns(cx).is_empty()
    }
}

#[cfg(test)]
pub(crate) fn approved(cx: &App) -> bool {
    cx.try_global::<State>().is_some_and(|state| state.approved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn settle_for(cx: &mut TestAppContext, duration: Duration) {
        let mut elapsed = Duration::ZERO;
        while elapsed < duration {
            cx.executor().advance_clock(POLL);
            cx.run_until_parked();
            elapsed += POLL;
        }
    }

    #[test]
    fn the_first_question_names_what_would_be_lost() {
        let risk = |unsaved_files, running| Risk {
            unsaved_files,
            running,
        };
        assert!(confirmation(false, risk(false, 0)).is_none());
        let (title, detail, _) = confirmation(false, risk(false, 2)).unwrap();
        assert_eq!(title, t("shell.quit_running.title"));
        assert!(detail.contains('2'));
        let (title, detail, _) = confirmation(false, risk(true, 3)).unwrap();
        assert_eq!(title, t("shell.quit_unsaved.title"));
        assert!(detail.contains('3'));
        // Reload always asks: it also ends terminals.
        assert!(confirmation(true, risk(false, 0)).is_some());
    }

    #[gpui::test]
    fn a_dock_quit_asks_about_unsaved_files_and_can_be_cancelled(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;
        cx.update(|cx| cx.set_reduce_motion(true));
        let dir = std::env::temp_dir();
        let path = dir.join(format!("monocode-quit-{}.rs", std::process::id()));
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let (window, _, id) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(id, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::File {
                        cwd: dir.to_string_lossy().into_owned(),
                        path: path.to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                let editor = shell.reviews[&id].read(cx).active_editor().unwrap();
                let input = editor.read(cx).input.clone();
                input.update(cx, |i, cx| i.replace_text_in_range(None, " edited", w, cx));
            })
            .unwrap();
        cx.run_until_parked();

        // The system is told to wait, not that quitting is fine.
        assert!(!cx.update(system_may_quit));
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        // A second request does not stack another question.
        assert!(!cx.update(system_may_quit));
        cx.run_until_parked();
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(!cx.update(|cx| in_progress(cx) || approved(cx)));

        assert!(!cx.update(system_may_quit));
        cx.run_until_parked();
        cx.simulate_prompt_answer(t("shell.quit_unsaved.confirm"));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
        assert!(cx.update(system_may_quit));
        std::fs::remove_file(path).unwrap();
    }

    #[gpui::test]
    fn reload_can_be_cancelled_before_saving_or_restarting(cx: &mut TestAppContext) {
        let (_window, _, _) = crate::shell::tests::window(cx);
        cx.update(|cx| request(Exit::Restart, cx));
        cx.run_until_parked();
        assert_eq!(cx.pending_prompt().unwrap().0, t("shell.reload.title"));
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        assert!(!cx.update(|cx| in_progress(cx) || approved(cx)));
    }

    #[gpui::test]
    fn quitting_saves_a_note_still_waiting_for_its_debounce(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let store = window
            .update(cx, |shell, w, cx| {
                locked(&shell.store).unwrap().create_note(None).unwrap();
                shell.open_notes(w, cx);
                shell.store.clone()
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let notes = shell.notes.clone().unwrap();
                notes.update(cx, |notes, cx| notes.type_for_test("typed just now", cx));
            })
            .unwrap();
        // No time passes, so the note's own 400 ms timer never fires.
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
        let notes = locked(&store).unwrap().list_notes().unwrap();
        assert_eq!(notes[0].body, "typed just now");
    }

    #[gpui::test]
    fn a_failed_save_blocks_the_exit_until_the_user_decides(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let store = window
            .update(cx, |shell, w, cx| {
                locked(&shell.store).unwrap().create_note(None).unwrap();
                shell.open_notes(w, cx);
                shell.store.clone()
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let notes = shell.notes.clone().unwrap();
                notes.update(cx, |notes, cx| notes.type_for_test("keep me", cx));
            })
            .unwrap();
        // A store whose lock was poisoned refuses every write.
        let poisoned = store.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the store");
        })
        .join();
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        let (title, _) = cx.pending_prompt().expect("the failure is shown");
        assert_eq!(title, t("shell.quit_save.failed"));
        assert!(!cx.update(|cx| approved(cx)));

        store.clear_poison();
        cx.simulate_prompt_answer(t("shell.quit_save.retry"));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
        let notes = locked(&store).unwrap().list_notes().unwrap();
        assert_eq!(notes[0].body, "keep me");
    }

    #[gpui::test]
    fn quitting_stops_a_running_turn_and_waits_for_its_last_save(cx: &mut TestAppContext) {
        let (window, _, id) = crate::shell::tests::window(cx);
        let chat = window
            .update(cx, |shell, w, cx| {
                shell.open(id, w, cx);
                shell.sessions[&id].clone()
            })
            .unwrap();
        cx.run_until_parked();
        chat.update(cx, |chat, _| chat.busy = true);
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer(t("shell.quit_running.confirm"));
        cx.run_until_parked();
        assert!(chat.read_with(cx, |chat, _| chat.mono_stopping()));
        assert!(!cx.update(|cx| approved(cx)), "the turn is still saving");

        // It never settles: the user is told instead of being left waiting.
        settle_for(cx, SETTLE_TIMEOUT + Duration::from_secs(1));
        let (title, _) = cx.pending_prompt().expect("the delay is explained");
        assert_eq!(title, t("shell.quit_save.slow"));
        cx.simulate_prompt_answer(t("shell.quit_save.wait"));
        cx.run_until_parked();
        assert!(!cx.update(|cx| approved(cx)));

        chat.update(cx, |chat, _| chat.mono_finish_for_test("Ready"));
        settle_for(cx, Duration::from_secs(1));
        assert!(cx.update(|cx| approved(cx)));
    }

    #[gpui::test]
    fn a_turn_that_could_not_be_saved_is_reported(cx: &mut TestAppContext) {
        let (window, _, id) = crate::shell::tests::window(cx);
        let chat = window
            .update(cx, |shell, w, cx| {
                shell.open(id, w, cx);
                shell.sessions[&id].clone()
            })
            .unwrap();
        cx.run_until_parked();
        chat.update(cx, |chat, _| chat.busy = true);
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer(t("shell.quit_running.confirm"));
        cx.run_until_parked();
        chat.update(cx, |chat, _| chat.mono_finish_for_test("disk full"));
        settle_for(cx, Duration::from_secs(1));
        let (title, detail) = cx.pending_prompt().expect("the failure is shown");
        assert_eq!(title, t("shell.quit_save.failed"));
        assert!(detail.contains("disk full"));
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        assert!(!cx.update(|cx| in_progress(cx) || approved(cx)));
        // The same failure still guards an update-initiated quit.
        cx.update(|cx| request(Exit::Relaunch("missing-update".into()), cx));
        cx.run_until_parked();
        assert_eq!(cx.pending_prompt().unwrap().0, t("shell.quit_save.failed"));
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        assert!(!cx.update(|cx| in_progress(cx) || approved(cx)));
    }

    #[gpui::test]
    fn auto_resume_does_not_start_turns_during_exit_or_relaunch(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let now = monocode_core::usage::now_ms();
        let open_session = store.create("codex", "/work/monocode").unwrap();
        let unopened_session = store.create("codex", "/work/monocode").unwrap();
        let future_limit = monocode_core::usage::Limit {
            resets_at: Some(now + 600_000),
            resume_at_reset: true,
        };
        let mut future_settings = monocode_core::agent::Settings::default();
        future_settings.usage_limit = Some(future_limit.clone());
        store
            .save_agent_settings(open_session.id, &future_settings)
            .unwrap();
        store
            .save_agent_settings(unopened_session.id, &future_settings)
            .unwrap();

        let mut state = Workspace::default();
        state.add_project("/work/monocode");
        state.open(open_session.id);
        let saved = serde_json::to_string(&state).unwrap();
        let store = Arc::new(Mutex::new(store));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Shell::new(
                        store.clone(),
                        vec![open_session.clone(), unopened_session.clone()],
                        "/work/monocode".into(),
                        Some(saved),
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.run_until_parked();

        // Start a reload flow so `exit::in_progress` is active at the prompt.
        cx.update(|cx| request(Exit::Restart, cx));
        cx.run_until_parked();
        assert!(cx.update(|cx| in_progress(cx)));

        // Both armed sessions become past-due while exit is in progress.
        let due_limit = monocode_core::usage::Limit {
            resets_at: Some(now - 10_000),
            resume_at_reset: true,
        };
        let mut due_settings = monocode_core::agent::Settings::default();
        due_settings.usage_limit = Some(due_limit.clone());
        window
            .update(cx, |shell, _, cx| {
                locked(&shell.store)
                    .unwrap()
                    .save_agent_settings(unopened_session.id, &due_settings)
                    .unwrap();
                shell
                    .pending_usage_resumes
                    .insert(unopened_session.id, due_limit.clone());
                let chat = shell.sessions[&open_session.id].clone();
                chat.update(cx, |chat, _| {
                    chat.settings.usage_limit = Some(due_limit.clone());
                });
            })
            .unwrap();
        // Let the already-scheduled usage_clock timer fire tick_usage while exiting.
        cx.executor().advance_clock(Duration::from_secs(61));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let chat = shell.sessions[&open_session.id].clone();
                chat.update(cx, |chat, cx| chat.wake_usage_resume(cx));
                shell.wake_usage_resumes(cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Neither session resumed or started a turn while exiting.
        window
            .update(cx, |shell, _, cx| {
                let chat = shell.sessions[&open_session.id].read(cx);
                assert!(!chat.busy);
                assert!(
                    chat.settings
                        .usage_limit
                        .as_ref()
                        .is_some_and(|l| l.resume_at_reset)
                );
                assert!(!shell.sessions.contains_key(&unopened_session.id));
                assert!(shell.pending_usage_resumes.contains_key(&unopened_session.id));
            })
            .unwrap();

        // Cancelling the exit lets both due armed sessions resume normally.
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        assert!(!cx.update(|cx| in_progress(cx)));
        window
            .update(cx, |shell, _, cx| {
                assert!(
                    shell.sessions[&open_session.id]
                        .read(cx)
                        .settings
                        .usage_limit
                        .is_none()
                );
                assert!(shell.sessions.contains_key(&unopened_session.id));
                assert!(
                    shell.sessions[&unopened_session.id]
                        .read(cx)
                        .settings
                        .usage_limit
                        .is_none()
                );
            })
            .unwrap();
    }
}
