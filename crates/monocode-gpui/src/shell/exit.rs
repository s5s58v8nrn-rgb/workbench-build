//! The one way out of the app. The menu, ⌘Q, the window's close button, the
//! menu bar item, the Dock, logging out, Reload and a finished update all
//! arrive here, and go through the same steps: ask about unsaved files and
//! running agents, save notes and turns, wait out an update's file swap, stop
//! child processes, then leave. Any step can call the whole thing off.
use super::*;
use crate::{
    file_editor::{DocxExit, FileEditor},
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
    frozen: bool,
    /// The user chose to leave although a save failed or never finished.
    forced: bool,
    discarded: Vec<gpui::WeakEntity<FileEditor>>,
    // A cancelled prompt must not silently clear an outstanding turn error.
    stopped: Vec<Entity<Conversation>>,
}
impl gpui::Global for State {}

/// An exit is being decided or carried out, so no new work should start.
pub(crate) fn in_progress(cx: &App) -> bool {
    cx.try_global::<State>()
        .is_some_and(|state| state.pending.is_some())
}

pub(crate) fn editing_frozen(cx: &App) -> bool {
    cx.try_global::<State>().is_some_and(|state| state.frozen)
}

// One UI transaction: there must be no editable interval between sampling
// the final revisions and starting asynchronous child/storage shutdown.
fn freeze_editors(frozen: bool, cx: &mut App) -> bool {
    cx.default_global::<State>().frozen = frozen;
    for editor in FileEditor::open_docx_editors(cx) {
        editor.update(cx, |editor, cx| editor.freeze_docx(frozen, cx));
        if frozen && editor.read(cx).docx_exit_state(cx) != DocxExit::Ready {
            return false;
        }
    }
    for window in cx.windows() {
        let Some(notes) = window
            .downcast::<Shell>()
            .and_then(|w| w.read(cx).ok()?.notes.clone())
        else {
            continue;
        };
        if !notes.update(cx, |notes, cx| notes.freeze_for_exit(frozen, cx))
            && !cx.default_global::<State>().forced
        {
            return false;
        }
    }
    true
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
        if !confirm(cx).await
            || !save(cx).await
            || !wait_for_update(cx).await
            // A new edit during turn settlement/update staging was never
            // covered by the user's earlier confirmation. Keep it open.
            || !cx.update(|cx| freeze_editors(true, cx))
        {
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

/// Race the actual task against the GPUI clock. A timed-out file write
/// continues owning its snapshot. Cancelling quit never discards it.
async fn bounded<T: Unpin + 'static>(
    mut task: gpui::Task<T>,
    limit: Duration,
    cx: &AsyncApp,
) -> Option<T> {
    use std::{
        future::Future,
        pin::{Pin, pin},
        task::Poll,
    };
    let mut timer = pin!(cx.background_executor().timer(limit));
    let outcome = std::future::poll_fn(|cx| {
        if let Poll::Ready(value) = Pin::new(&mut task).poll(cx) {
            Poll::Ready(Some(value))
        } else if timer.as_mut().poll(cx).is_ready() {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    })
    .await;
    if outcome.is_none() {
        task.detach();
    }
    outcome
}

// Export while the user can still retry or cancel. A failed journal, draft
// or side thread must not prevent either of the other two from being tried.
pub(super) fn export_session(db: &mut monocode_core::store::Store, id: i64) -> Result<(), String> {
    let history = db.settle_stream_journal(id);
    let queue = db.export_follow_ups(id);
    let threads = db.export_side_threads(id);
    history.and(queue).and(threads)
}

async fn finish_storage(cx: &AsyncApp) -> Result<(), Problem> {
    use std::sync::atomic::AtomicBool;
    let Some((store, ids)) = with_shell(cx, |shell, _, cx| {
        let mut ids = shell.settled_sessions(cx);
        // A draft can belong to a view retained by an open side sheet or
        // a pending history restore. These are not candidates for eviction.
        for view in shell.exit_chats(cx) {
            let chat = view.read(cx);
            if chat.summary.id != 0 && chat.has_saved_draft() && !chat.holds_exit() {
                ids.push(chat.summary.id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        (shell.store.clone(), ids)
    }) else {
        return Ok(());
    };
    let stop = Arc::new(AtomicBool::new(false));
    let cancelled = stop.clone();
    let work = cx.background_executor().spawn(async move {
        let mut outcome = Ok(());
        for id in ids {
            if cancelled.load(Ordering::Acquire) {
                break;
            }
            let mut db = locked(&store)?;
            if cancelled.load(Ordering::Acquire) {
                break;
            }
            outcome = outcome.and(export_session(&mut db, id));
        }
        if let Some(pool) = session_loading::readers(&store) {
            pool.trim();
        }
        if !cancelled.load(Ordering::Acquire)
            && let Ok(db) = store.try_lock()
        {
            let _ = db.incremental_vacuum(256);
        }
        outcome
    });
    match bounded(work, SETTLE_TIMEOUT, cx).await {
        Some(result) => result.map_err(Problem::Failed),
        None => {
            stop.store(true, Ordering::Release);
            Err(Problem::TimedOut)
        }
    }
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
    let state = cx.default_global::<State>();
    state.pending = None;
    state.forced = false;
    if editing_frozen(cx) {
        freeze_editors(false, cx);
    }
    for weak in std::mem::take(&mut cx.default_global::<State>().discarded) {
        if let Some(editor) = weak.upgrade() {
            editor.update(cx, |editor, _| editor.cancel_exit_discard());
        }
    }
    for editor in FileEditor::open_docx_editors(cx) {
        editor.update(cx, |editor, cx| editor.resume_docx_autosave(cx));
    }
    updater::resume(cx);
    cx.cancel_quit();
    cx.defer(|cx| {
        if let Some(window) = shell_window(cx) {
            let _ = window.update(cx, |shell, _, cx| {
                shell.wake_usage_resumes(cx);
                for view in shell.exit_chats(cx) {
                    view.update(cx, |chat, cx| chat.pump_follow_ups(cx));
                }
            });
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

// Flush *before* asking whether to discard unsaved changes, never after.
// A revision gets at most one automatic attempt. A refused write, conflict,
// uncommitted IME or disabled autosave stays in the normal unsaved prompt.
async fn flush_documents(cx: &AsyncApp) -> Option<Vec<(Entity<FileEditor>, u64)>> {
    let mut attempted = std::collections::HashMap::new();
    let mut waited = Duration::ZERO;
    let mut editors = cx.update(|cx| FileEditor::open_docx_editors(cx));
    loop {
        let mut unresolved = Vec::new();
        let busy = cx.update(|cx| {
            let mut busy = false;
            for editor in &editors {
                match editor.read(cx).docx_exit_state(cx) {
                    DocxExit::Ready => {}
                    DocxExit::Busy => busy = true,
                    DocxExit::Unsaved {
                        revision,
                        automatic,
                    } => {
                        if automatic
                            && attempted.insert(editor.entity_id(), revision) != Some(revision)
                        {
                            editor.update(cx, |editor, cx| editor.flush_docx_autosave(cx));
                            busy = true;
                        } else {
                            unresolved.push((editor.clone(), revision));
                        }
                    }
                }
            }
            busy
        });
        if !busy {
            return Some(unresolved);
        }
        if waited >= SETTLE_TIMEOUT {
            // A write already inside the atomic replace cannot be discarded.
            // Give control back rather than wait forever or race it on exit.
            let detail = tf(
                "shell.quit_save.slow_detail",
                &[("seconds", &SETTLE_TIMEOUT.as_secs().to_string())],
            );
            let answers = [t("shell.quit_save.wait"), t("common.cancel")];
            if ask(cx, t("shell.quit_save.slow"), &detail, &answers, 1).await != 0 {
                return None;
            }
            waited = Duration::ZERO;
        }
        cx.background_executor().timer(POLL).await;
        waited += POLL;
        // Keep strong handles across the await, including a read/merge retry.
        editors = cx.update(|cx| FileEditor::open_docx_editors(cx));
    }
}

async fn confirm(cx: &AsyncApp) -> bool {
    let Some(documents) = flush_documents(cx).await else {
        return false;
    };
    let restart =
        cx.update(|cx| matches!(cx.default_global::<State>().pending, Some(Exit::Restart)));
    let Some(mut risk) = with_shell(cx, |shell, _, cx| shell.exit_risk(cx)) else {
        return documents.is_empty();
    };
    risk.unsaved_files |= !documents.is_empty();
    let Some((title, detail, go)) = confirmation(restart, risk) else {
        return true;
    };
    if ask(cx, title, &detail, &[go, t("common.cancel")], 1).await != 0 {
        return false;
    }
    cx.update(|cx| {
        // A prompt is permission to discard only the revisions it described.
        if documents.iter().any(|(editor, expected)| {
            !matches!(editor.read(cx).docx_exit_state(cx), DocxExit::Unsaved { revision, .. } if revision == *expected)
        }) {
            return false;
        }
        for (editor, _) in documents {
            if !editor.update(cx, |editor, _| editor.discard_docx_autosave()) {
                return false;
            }
            cx.default_global::<State>().discarded.push(editor.downgrade());
        }
        true
    })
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
        // A disk that stays full or a write that never returns must not trap
        // the user, an update or a logout in the app.
        let answers = [again, t("common.cancel"), t("shell.quit_save.force")];
        match ask(cx, title, &detail, &answers, 1).await {
            0 => {}
            2 => {
                cx.update(|cx| cx.default_global::<State>().forced = true);
                return true;
            }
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
        crate::conversation::writes_pending(cx)
            || stopped.iter().any(|view| view.read(cx).holds_exit())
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
    // No UI lock crosses an await. A side-sheet save error keeps its
    // entity alive for a retry, including when its tab is closed.
    let drafts = with_shell(cx, |shell, _, cx| {
        for view in shell.exit_chats(cx) {
            view.read(cx).pending_saves_settled(cx)?;
        }
        Ok::<_, String>(shell.drafts_for_exit(cx))
    })
    .transpose()
    .map_err(Problem::Failed)?
    .flatten();
    if let Some(files) = drafts {
        let work = cx.background_executor().spawn(async move { files.flush() });
        bounded(work, SETTLE_TIMEOUT, cx)
            .await
            .ok_or(Problem::TimedOut)?
            .map_err(Problem::Failed)?;
    }
    with_shell(cx, |shell, _, cx| {
        if let Some(notes) = shell.notes.clone() {
            notes.update(cx, |notes, cx| notes.save_now(cx))?;
        }
        Ok::<_, String>(())
    })
    .transpose()
    .map_err(Problem::Failed)?;
    finish_storage(cx).await?;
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
    fn exit_chats(&self, cx: &App) -> Vec<Entity<Conversation>> {
        let mut views: Vec<_> = self.sessions.values().cloned().collect();
        if let Some(monos) = &self.monos {
            views.extend(monos.read(cx).conversations());
        }
        views
    }

    fn local_turns(&self, cx: &App) -> Vec<Entity<Conversation>> {
        self.exit_chats(cx)
            .into_iter()
            .filter(|view| view.read(cx).holds_exit())
            .collect()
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

    /// Stop producers before draining their queues. A poisoned database
    /// must be recovered before a destructive exit can proceed.
    fn save_for_exit(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Vec<Entity<Conversation>>, String> {
        if self.store.is_poisoned() {
            // Report the interrupted write even if SQLite can recover. Retry
            // will then save the still-live edits on the recovered connection.
            if let Some(Err(error)) = if_free(&self.store, |_| Ok(())) {
                return Err(error);
            }
            return Err(crate::i18n::t("shell.quit_save.failed").into());
        }
        for view in self.exit_chats(cx) {
            view.update(cx, |chat, cx| chat.flush_pending_saves(cx));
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
            || self.draft_work_pending(cx)
            || self.exit_chats(cx).iter().any(|view| {
                let chat = view.read(cx);
                chat.holds_exit() || chat.pending_saves_settled(cx) == Ok(false)
            })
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

    fn edited_docx(
        name: &str,
        autosave: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<FileEditor>, std::path::PathBuf) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let dir = std::env::temp_dir().join(format!("docx-exit-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("draft.docx");
        std::fs::write(
            &path,
            crate::file_editor::parity_tests::synthetic_sop_docx_bytes(),
        )
        .unwrap();
        let (window, _, id) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.preferences.autosave = autosave;
                shell.apply_preferences(cx);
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
        let editor = window
            .update(cx, |shell, _, cx| {
                let editor = shell.reviews[&id].read(cx).active_editor().unwrap();
                let title = editor.read(cx).docx_first_input_for_test(cx);
                title.update(cx, |input, cx| input.set_text("手元の下書き".into(), cx));
                editor
            })
            .unwrap();
        cx.run_until_parked();
        editor.read_with(cx, |e, _| assert!(e.dirty));
        (editor, path)
    }

    #[gpui::test]
    fn quit_flushes_pending_docx_before_confirming_exit(cx: &mut TestAppContext) {
        let (editor, path) = edited_docx("pending", true, cx);
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        assert!(!cx.update(|cx| approved(cx)));
        settle_for(cx, POLL * 2);
        assert!(!cx.has_pending_prompt());
        assert!(cx.update(|cx| approved(cx)));
        editor.read_with(cx, |e, _| assert!(!e.dirty && !e.saving));
        let saved = monocode_core::files::docx::parse_docx(std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.original_slot_texts()[0], "手元の下書き");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[gpui::test]
    fn final_exit_gate_blocks_docx_input_and_stay_restores_it(cx: &mut TestAppContext) {
        let (editor, path) = edited_docx("frozen", true, cx);
        editor.update(cx, |e, cx| e.flush_docx_autosave(cx));
        cx.run_until_parked();
        let field = editor.read_with(cx, |e, cx| e.docx_first_input_for_test(cx));
        cx.update(|cx| {
            cx.default_global::<State>().pending = Some(Exit::Quit);
            assert!(freeze_editors(true, cx));
        });
        field.update(cx, |i, cx| i.insert_text("late", cx));
        field.read_with(cx, |i, _| assert!(!i.content.contains("late")));
        cx.update(stay);
        field.update(cx, |i, cx| i.insert_text("late", cx));
        field.read_with(cx, |i, _| assert!(i.content.contains("late")));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[gpui::test]
    fn quit_docx_conflict_can_cancel_then_discard_without_overwriting(cx: &mut TestAppContext) {
        let (editor, path) = edited_docx("conflict", true, cx);
        let original =
            monocode_core::files::docx::parse_docx(std::fs::read(&path).unwrap()).unwrap();
        let mut texts = original.original_slot_texts();
        texts[0] = "別の端末からの変更".into();
        let external = original.encode_with_edits(&texts).unwrap();
        std::fs::write(&path, &external).unwrap();
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        settle_for(cx, POLL * 2);
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            t("shell.quit_unsaved.title")
        );
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        assert!(!cx.update(|cx| approved(cx) || in_progress(cx)));
        editor.read_with(cx, |e, cx| {
            assert!(e.dirty);
            assert_eq!(e.docx_texts_for_test(cx)[0], "手元の下書き");
        });
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer(t("shell.quit_unsaved.confirm"));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
        assert_eq!(std::fs::read(&path).unwrap(), external);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[gpui::test]
    fn cancelling_after_discard_restores_docx_close_protection(cx: &mut TestAppContext) {
        let (editor, path) = edited_docx("cancel-discard", false, cx);
        let before = std::fs::read(&path).unwrap();
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        let store = cx.update(|cx| shell_window(cx).unwrap().read(cx).unwrap().store.clone());
        let poisoned = store.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("simulate interrupted note save");
        })
        .join();
        cx.simulate_prompt_answer(t("shell.quit_unsaved.confirm"));
        cx.run_until_parked();
        assert_eq!(cx.pending_prompt().unwrap().0, t("shell.quit_save.failed"));
        editor.read_with(cx, |e, cx| {
            assert_eq!(e.docx_exit_state(cx), DocxExit::Ready)
        });
        store.clear_poison();
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        editor.read_with(cx, |e, cx| {
            assert!(e.needs_close_confirmation(cx));
            assert_eq!(e.docx_texts_for_test(cx)[0], "手元の下書き");
        });
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[gpui::test]
    fn failed_docx_exit_discard_cancels_deferred_write_after_rename_gap(cx: &mut TestAppContext) {
        let (editor, path) = edited_docx("rename", true, cx);
        let backup = path.with_extension("bak");
        let before = std::fs::read(&path).unwrap();
        std::fs::rename(&path, &backup).unwrap();
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        settle_for(cx, POLL * 2);
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            t("shell.quit_unsaved.title")
        );
        editor.read_with(cx, |e, _| assert!(e.dirty && e.error.is_some()));
        std::fs::rename(backup, &path).unwrap();
        // The normal retry timer fires while the discard prompt is open.
        settle_for(cx, Duration::from_secs(3));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        cx.simulate_prompt_answer(t("shell.quit_unsaved.confirm"));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
        editor.update(cx, |e, cx| e.flush_docx_autosave(cx));
        cx.run_until_parked();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[gpui::test]
    fn stalled_docx_save_times_out_and_quit_can_be_cancelled(cx: &mut TestAppContext) {
        let (editor, path) = edited_docx("timeout", false, cx);
        let before = std::fs::read(&path).unwrap();
        // Model a blocked filesystem after a manual save started.
        editor.update(cx, |e, _| e.saving = true);
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        settle_for(cx, SETTLE_TIMEOUT + POLL);
        assert_eq!(cx.pending_prompt().unwrap().0, t("shell.quit_save.slow"));
        cx.simulate_prompt_answer(t("common.cancel"));
        cx.run_until_parked();
        assert!(!cx.update(|cx| in_progress(cx) || approved(cx)));
        editor.update(cx, |e, _| e.saving = false);
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            t("shell.quit_unsaved.title")
        );
        cx.simulate_prompt_answer(t("shell.quit_unsaved.confirm"));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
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
    fn timing_out_does_not_cancel_an_outstanding_write(cx: &mut TestAppContext) {
        let (sent, received) = async_channel::bounded(2);
        cx.update(|cx| {
            cx.spawn(async move |cx| {
                let saved = sent.clone();
                let delay = cx.background_executor().timer(POLL * 4);
                let write = cx.background_executor().spawn(async move {
                    delay.await;
                    saved.try_send("saved").unwrap();
                });
                assert!(bounded(write, POLL, cx).await.is_none());
                sent.try_send("timeout").unwrap();
            })
            .detach();
        });
        cx.run_until_parked();
        settle_for(cx, POLL * 2);
        assert_eq!(received.try_recv().unwrap(), "timeout");
        settle_for(cx, POLL * 4);
        assert_eq!(received.try_recv().unwrap(), "saved");
    }

    #[test]
    fn exit_export_reports_a_refused_draft_and_retries_without_another_edit() {
        let dir = std::env::temp_dir().join(monocode_core::mono::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.db");
        let mut store = monocode_core::store::Store::open_monocode(&path).unwrap();
        let id = store.create("codex", dir.to_str().unwrap()).unwrap().id;
        store.load(id).unwrap();
        let mut queue = store.follow_ups(id).unwrap();
        queue.revision += 1;
        queue.draft = Some(monocode_core::follow_up::Message {
            id: "draft".into(),
            text: "saved on retry".into(),
            ..Default::default()
        });
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER full_disk BEFORE UPDATE OF blocks_json ON sessions
             BEGIN SELECT RAISE(ABORT,'disk full'); END;",
        )
        .unwrap();
        store.save_follow_ups(id, &queue).unwrap();
        assert!(export_session(&mut store, id).is_err());
        db.execute_batch("DROP TRIGGER full_disk").unwrap();
        export_session(&mut store, id).unwrap();
        let raw: String = db
            .query_row("SELECT blocks_json FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert!(raw.contains("saved on retry"));
        std::fs::remove_dir_all(dir).unwrap();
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
    fn final_gate_flushes_notes_edited_while_waiting_for_update(cx: &mut TestAppContext) {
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
                shell.notes.as_ref().unwrap().update(cx, |notes, cx| {
                    notes.save_now(cx).unwrap();
                    notes.type_for_test("last edit", cx);
                });
            })
            .unwrap();
        assert!(cx.update(|cx| freeze_editors(true, cx)));
        assert_eq!(
            locked(&store).unwrap().list_notes().unwrap()[0].body,
            "last edit"
        );
        cx.update(stay);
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
    fn a_failed_save_can_be_left_behind(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let store = window
            .update(cx, |shell, _, _| shell.store.clone())
            .unwrap();
        let _ = std::thread::spawn(move || {
            let _guard = store.lock().unwrap();
            panic!("poison the store");
        })
        .join();
        cx.update(|cx| request(Exit::Quit, cx));
        cx.run_until_parked();
        assert_eq!(cx.pending_prompt().unwrap().0, t("shell.quit_save.failed"));
        cx.simulate_prompt_answer(t("shell.quit_save.force"));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
    }

    #[gpui::test]
    fn only_a_forced_exit_passes_a_note_that_cannot_be_saved(cx: &mut TestAppContext) {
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
                notes.update(cx, |notes, cx| notes.type_for_test("not saved", cx));
            })
            .unwrap();
        let busy = store.lock().unwrap();
        assert!(!cx.update(|cx| freeze_editors(true, cx)));
        cx.update(|cx| cx.default_global::<State>().forced = true);
        assert!(cx.update(|cx| freeze_editors(true, cx)));
        drop(busy);
        cx.update(stay);
        assert!(!cx.update(|cx| cx.default_global::<State>().forced));
    }

    #[gpui::test]
    fn a_turn_that_never_settles_can_be_left(cx: &mut TestAppContext) {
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
        settle_for(cx, SETTLE_TIMEOUT + Duration::from_secs(1));
        assert_eq!(cx.pending_prompt().unwrap().0, t("shell.quit_save.slow"));
        assert!(!cx.update(|cx| approved(cx)));
        cx.simulate_prompt_answer(t("shell.quit_save.force"));
        cx.run_until_parked();
        assert!(cx.update(|cx| approved(cx)));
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
                assert!(
                    shell
                        .pending_usage_resumes
                        .contains_key(&unopened_session.id)
                );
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
