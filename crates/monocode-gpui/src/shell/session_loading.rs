//! Keep the history index independent of the much larger interactive chat state.
use super::*;
use crate::workspace::{ComposerDraft, ComposerDrafts};
use monocode_core::store::{ReadPool, Store};
use std::sync::{TryLockError, Weak};

/// Each open store's read-only connections, so that finding them does not
/// itself wait for the store.
static READERS: Mutex<Vec<(Weak<Mutex<Store>>, Arc<ReadPool>)>> = Mutex::new(Vec::new());

/// Make `store` readable while something else is using it. Called once, when
/// a window takes the store over.
pub(super) fn share_readers(store: &Database) {
    let Some(pool) = locked(store).ok().and_then(|store| store.read_pool()) else {
        return;
    };
    let mut readers = READERS.lock().unwrap_or_else(|e| e.into_inner());
    readers.retain(|(store, _)| store.strong_count() > 0);
    readers.push((Arc::downgrade(store), pool));
}
pub(crate) fn readers(store: &Database) -> Option<Arc<ReadPool>> {
    READERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(shared, _)| std::ptr::eq(shared.as_ptr(), Arc::as_ptr(store)))
        .map(|(_, pool)| pool.clone())
}
/// A small read on the UI thread. It uses the store when that is free, and
/// otherwise sees the last commit instead of waiting for a save or search.
pub(crate) fn read_now<T>(
    store: &Database,
    read: impl Fn(&Store) -> Result<T, String>,
) -> Result<T, String> {
    if let Some(value) = if_free(store, |store| read(store)) {
        return value;
    }
    read_apart(store, read)
}
/// Use the store on the UI thread, unless that would mean waiting for it.
pub(crate) fn if_free<T>(
    store: &Database,
    work: impl FnOnce(&Store) -> Result<T, String>,
) -> Option<Result<T, String>> {
    let guard = match store.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => return None,
        Err(TryLockError::Poisoned(poisoned)) => {
            // `locked` takes the same lock to recover the connection.
            drop(poisoned);
            match locked(store) {
                Ok(guard) => guard,
                Err(error) => return Some(Err(error)),
            }
        }
    };
    Some(work(&guard))
}
/// A long read off the UI thread, which must not hold the store meanwhile.
pub(crate) fn read_apart<T>(
    store: &Database,
    read: impl Fn(&Store) -> Result<T, String>,
) -> Result<T, String> {
    if let Some(value) = readers(store).and_then(|pool| pool.read(&read).ok()) {
        return Ok(value);
    }
    read(&*locked(store)?)
}

/// How long typing may go unsaved.
const DRAFT_SAVE_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// Unsent messages kept across restarts.
#[derive(Default)]
pub(super) struct Drafts {
    files: Option<Arc<ComposerDrafts>>,
    /// What the files hold, or soon will.
    saved: HashMap<i64, ComposerDraft>,
    loading: bool,
    /// Read from disk for conversations not opened yet.
    waiting: HashMap<i64, ComposerDraft>,
    changed: HashSet<i64>,
    restoring: HashSet<i64>,
    forgotten: HashSet<i64>,
    monos: HashMap<i64, (gpui::WeakEntity<Conversation>, [gpui::Subscription; 2])>,
    save: Option<gpui::Task<()>>,
}

pub(super) struct Metadata<'a> {
    pub summary: &'a Session,
    pub busy: bool,
    live: Option<&'a Conversation>,
    draft: bool,
    remote_waiting: bool,
}
impl Metadata<'_> {
    pub(super) fn display_title(&self) -> String {
        crate::i18n::display_title(&self.summary.title, &self.summary.provider).replace('\n', " ")
    }
    pub(super) fn needs_approval(&self) -> bool {
        self.live.is_some_and(Conversation::needs_approval) || self.remote_waiting
    }
    pub(super) fn responding(&self) -> bool {
        self.live.is_some_and(Conversation::responding)
    }
    pub(super) fn has_saved_draft(&self) -> bool {
        self.live.map_or(self.draft, Conversation::has_saved_draft)
    }
}

impl Shell {
    pub(super) fn init_composer_drafts(&mut self, cx: &mut Context<Self>) {
        let dir = read_now(&self.store, |store| {
            Ok(store.data_dir().map(|dir| dir.join("composer-drafts")))
        });
        if let Ok(Some(dir)) = dir {
            self.use_composer_drafts(Arc::new(ComposerDrafts::new(dir)), cx);
        }
    }
    fn use_composer_drafts(&mut self, files: Arc<ComposerDrafts>, cx: &mut Context<Self>) {
        self.composer_drafts.files = Some(files.clone());
        self.composer_drafts.loading = true;
        // Fallback for system shutdown. Normal exit awaits the full flush.
        cx.on_app_quit(|this, cx| {
            this.note_composer_drafts(cx);
            let files = this.composer_drafts.files.clone();
            cx.background_executor().spawn(async move {
                if let Some(files) = files
                    && let Err(error) = files.flush()
                {
                    log::warn!("unsent messages were not saved: {error}");
                }
            })
        })
        .detach();
        let work = cx.background_executor().spawn(async move { files.load() });
        cx.spawn(async move |this, cx| {
            let found = work.await;
            let _ = this.update(cx, |this, cx| {
                this.composer_drafts.loading = false;
                for (id, draft) in found {
                    // One typed while the files were read is newer.
                    if this.composer_drafts.saved.contains_key(&id)
                        || this.composer_drafts.forgotten.contains(&id)
                    {
                        continue;
                    }
                    this.composer_drafts.saved.insert(id, draft.clone());
                    this.composer_drafts.waiting.insert(id, draft);
                }
                let open: Vec<i64> = this
                    .sessions
                    .keys()
                    .chain(this.composer_drafts.monos.keys())
                    .copied()
                    .collect();
                for id in open {
                    this.restore_composer(id, cx);
                }
            });
        })
        .detach();
    }
    pub(crate) fn watch_mono_composer(
        &mut self,
        view: Entity<Conversation>,
        cx: &mut Context<Self>,
    ) {
        let id = view.read(cx).summary.id;
        if id == 0 || self.composer_drafts.files.is_none() {
            return;
        }
        let input = view.read(cx).input.clone();
        let watches = [
            cx.observe(&view, move |this, _, cx| this.composer_changed(id, cx)),
            cx.observe(&input, move |this, _, cx| this.composer_changed(id, cx)),
        ];
        self.composer_drafts
            .monos
            .insert(id, (view.downgrade(), watches));
        self.restore_composer(id, cx);
    }

    fn draft_view(&self, id: i64) -> Option<Entity<Conversation>> {
        self.sessions
            .get(&id)
            .cloned()
            .or_else(|| self.composer_drafts.monos.get(&id)?.0.upgrade())
    }

    pub(super) fn draft_work_pending(&self, cx: &App) -> bool {
        !self.composer_drafts.restoring.is_empty()
            || self
                .sessions
                .values()
                .any(|v| v.read(cx).loading_attachments())
            || self.composer_drafts.monos.values().any(|(v, _)| {
                v.upgrade()
                    .is_some_and(|v| v.read(cx).loading_attachments())
            })
    }

    /// Put a saved draft back into a conversation that has just been opened,
    /// unless something is being written there already.
    pub(super) fn restore_composer(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(view) = self.draft_view(id) else {
            return;
        };
        view.update(cx, |chat, _| {
            chat.restoring_composer =
                self.composer_drafts.loading || self.composer_drafts.restoring.contains(&id);
        });
        let Some(draft) = self.composer_drafts.waiting.remove(&id) else {
            return;
        };
        let input = view.read(cx).input.clone();
        if !input.read(cx).content.is_empty()
            || !view.read(cx).composer_attachments().is_empty()
            || view.read(cx).loading_attachments()
        {
            self.composer_changed(id, cx);
            return;
        }
        input.update(cx, |input, cx| input.set_text(draft.text, cx));
        if draft.attachments.is_empty() {
            return;
        }
        self.composer_drafts.restoring.insert(id);
        view.update(cx, |chat, cx| {
            chat.restoring_composer = true;
            chat.restore_attachment_list(draft.attachments.clone(), cx);
        });
        let work = cx.background_executor().spawn(async move {
            let (found, mut missing) = draft
                .attachments
                .into_iter()
                .partition::<Vec<_>, _>(|path| path.is_file() && std::fs::File::open(path).is_ok());
            if monocode_core::composer::validate_attachments(&found).is_err() {
                missing.extend(found);
            }
            missing
        });
        cx.spawn(async move |this, cx| {
            let missing = work.await;
            let _ = this.update(cx, |this, cx| {
                this.composer_drafts.restoring.remove(&id);
                if this.draft_view(id).as_ref() != Some(&view) {
                    return;
                }
                view.update(cx, |chat, cx| {
                    chat.restoring_composer = false;
                    chat.finish_restored_files(missing.clone(), cx);
                });
                this.composer_changed(id, cx);
                if !missing.is_empty() {
                    let names: Vec<_> = missing
                        .iter()
                        .map(|path| match path.file_name() {
                            Some(name) => name.to_string_lossy().into_owned(),
                            None => path.to_string_lossy().into_owned(),
                        })
                        .collect();
                    this.error = Some(format!(
                        "未发送消息已恢复，但这些附件不可用：{}",
                        names.join("、")
                    ));
                    cx.notify();
                }
            });
        })
        .detach();
    }
    /// A composer may have changed. Saved a moment later, so that typing
    /// writes once a second at most; a sent message is taken back at once.
    pub(super) fn composer_changed(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.composer_drafts.files.is_none() {
            return;
        }
        self.composer_drafts.changed.insert(id);
        let emptied = self.composer_drafts.saved.contains_key(&id)
            && self.draft_view(id).is_some_and(|view| {
                let chat = view.read(cx);
                chat.input.read(cx).committed_content().is_empty()
                    && chat.composer_attachments().is_empty()
            });
        if emptied {
            self.save_composer_drafts(cx);
        } else if self.composer_drafts.save.is_none() {
            self.composer_drafts.save = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(DRAFT_SAVE_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    this.composer_drafts.save = None;
                    this.save_composer_drafts(cx);
                });
            }));
        }
    }
    /// Hand changed composers to the files. Returns whether any need writing.
    pub(super) fn note_composer_drafts(&mut self, cx: &App) -> bool {
        let drafts = &mut self.composer_drafts;
        let Some(files) = &drafts.files else {
            return false;
        };
        let mut noted = false;
        for id in std::mem::take(&mut drafts.changed) {
            // Its saved draft has not been put back yet.
            if drafts.waiting.contains_key(&id) {
                continue;
            }
            let Some(view) = self
                .sessions
                .get(&id)
                .cloned()
                .or_else(|| drafts.monos.get(&id)?.0.upgrade())
            else {
                continue;
            };
            let chat = view.read(cx);
            if drafts.restoring.contains(&id) || chat.loading_attachments() {
                drafts.changed.insert(id);
                continue;
            }
            let text = chat.input.read(cx).committed_content();
            let attachments = chat.composer_attachments().to_vec();
            let same = match drafts.saved.get(&id) {
                Some(saved) => saved.text[..] == text[..] && saved.attachments == attachments,
                None => text.trim().is_empty() && attachments.is_empty(),
            };
            if same {
                continue;
            }
            let draft = ComposerDraft {
                text: text.to_string(),
                attachments,
            };
            if draft.is_empty() {
                drafts.saved.remove(&id);
            } else {
                drafts.saved.insert(id, draft.clone());
            }
            files.put(id, draft);
            noted = true;
        }
        noted
    }
    pub(super) fn drafts_for_exit(&mut self, cx: &App) -> Option<Arc<ComposerDrafts>> {
        self.composer_drafts.save = None;
        self.note_composer_drafts(cx);
        self.composer_drafts.files.clone()
    }

    fn save_composer_drafts(&mut self, cx: &mut Context<Self>) {
        if self.note_composer_drafts(cx) {
            self.write_composer_drafts(cx);
        }
    }
    fn write_composer_drafts(&self, cx: &mut Context<Self>) {
        let Some(files) = self.composer_drafts.files.clone() else {
            return;
        };
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = files.flush() {
                    log::warn!("unsent messages were not saved: {error}");
                }
            })
            .detach();
    }
    /// A deleted conversation takes its unsent message with it.
    pub(crate) fn forget_composer(&mut self, id: i64, cx: &mut Context<Self>) {
        self.reading_positions.remove(&id);
        let drafts = &mut self.composer_drafts;
        drafts.waiting.remove(&id);
        drafts.monos.remove(&id);
        drafts.forgotten.insert(id);
        drafts.restoring.remove(&id);
        drafts.changed.remove(&id);
        drafts.saved.remove(&id);
        if let Some(files) = &drafts.files {
            files.put(id, ComposerDraft::default());
            self.write_composer_drafts(cx);
        }
    }

    pub(super) fn session_metadata<'a>(&'a self, id: i64, cx: &'a App) -> Metadata<'a> {
        let live = self.sessions.get(&id).map(|view| view.read(cx));
        Metadata {
            summary: live.map_or_else(|| &self.session_summaries[&id], |v| &v.summary),
            busy: live.is_some_and(|v| v.busy)
                || self.remote_marks.get(&id).is_some_and(|state| state.0),
            live,
            draft: self.draft_sessions.contains(&id),
            remote_waiting: self.remote_marks.get(&id).is_some_and(|state| state.1),
        }
    }
    /// Opening and explicit previews materialize chats; enumerating or scrolling
    /// history only reads summaries. Restored background tabs stay metadata-only.
    pub(super) fn ensure_session(
        &mut self,
        id: i64,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Conversation>> {
        if let Some(view) = self.sessions.get(&id) {
            return Some(view.clone());
        }
        let summary = self.session_summaries.get(&id)?.clone();
        self.add_loaded(summary, cx);
        self.sessions.get(&id).cloned()
    }
    pub(super) fn trim_session_histories(&mut self, shown: &HashSet<i64>, cx: &mut Context<Self>) {
        const INACTIVE_COUNT: usize = 8;
        const INACTIVE_BYTES: usize = 32 * 1024 * 1024;
        let preview = self.session_preview.as_ref().map(|p| p.id);
        let mut inactive: Vec<_> = self
            .sessions
            .values()
            .filter_map(|view| {
                let chat = view.read(cx);
                let id = chat.summary.id;
                (!shown.contains(&id) && preview != Some(id) && !chat.busy && chat.history_loaded())
                    .then(|| {
                        (
                            id,
                            self.history_recency.get(&id).copied().unwrap_or(0),
                            chat.history_weight(cx),
                        )
                    })
            })
            .collect();
        inactive.sort_unstable_by_key(|&(id, recency, _)| (recency, id));
        let mut count = inactive.len();
        let mut bytes = inactive.iter().map(|(_, _, weight)| *weight).sum::<usize>();
        for (id, _, weight) in inactive {
            if count <= INACTIVE_COUNT && bytes <= INACTIVE_BYTES {
                break;
            }
            let view = self.sessions.get(&id).cloned();
            if view.is_some_and(|view| view.update(cx, |chat, cx| chat.unload_history(cx))) {
                count -= 1;
                bytes = bytes.saturating_sub(weight);
            }
        }
    }
}

/// How long a closed conversation stays ready to be reopened as it was. It is
/// checked twice a minute, so letting go takes up to another half minute.
pub(super) const RETIRE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// What a hidden conversation has to reread about its checkout.
#[derive(Clone, Copy, Default)]
pub(super) struct StaleGit {
    /// Whether to offer committing or pushing.
    actions: bool,
    /// The files its turns changed.
    changes: bool,
}

impl Shell {
    /// Conversations that something besides their own content holds open: a
    /// pane, a run, or an action that is about to use them.
    fn held_sessions(&self, cx: &App) -> HashSet<i64> {
        let mut held: HashSet<i64> = self
            .workspace
            .open_sessions()
            .into_iter()
            .chain(self.workspace.active)
            .chain(self.pending_composer_focus)
            .map(|pane| self.workspace.session_for_pane(pane))
            .collect();
        held.extend(&self.shown_sessions);
        held.extend(self.session_preview.as_ref().map(|p| p.id));
        held.extend(self.pending_folder.as_ref().map(|(id, _)| *id));
        held.extend(self.pending_review.as_ref().map(|(id, _)| *id));
        held.extend(self.archiving.iter().chain(&self.deleting));
        held.extend(self.automation_state.running.keys());
        held.extend(&self.automation_state.reserved);
        held.extend(self.mobile_watched());
        if !self.orchestrations.is_empty() {
            held.extend(self.orchestrations.keys());
            let workers = self.sessions.keys().copied();
            held.extend(workers.filter(|id| self.orchestration_worker(*id)));
        }
        if let Some(monos) = &self.monos {
            let monos = monos.read(cx);
            held.extend(monos.routed_session());
            // Its Mono still waits to hear how this one went.
            held.extend(
                monos
                    .roster
                    .monos
                    .iter()
                    .flat_map(|mono| &mono.launches)
                    .filter(|launch| !launch.completed && !launch.dismissed)
                    .map(|launch| launch.session_id),
            );
        }
        held
    }
    /// Closing a tab keeps its conversation for a while, so that reopening it
    /// is instant. After that only its summary stays, as after a restart.
    pub(super) fn retire_closed_sessions(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let held = self.held_sessions(cx);
        let sessions = &self.sessions;
        self.session_events
            .retain(|id, _| sessions.contains_key(id));
        self.closed_since
            .retain(|id, _| sessions.contains_key(id) && !held.contains(id));
        let closed: Vec<i64> = sessions
            .keys()
            .copied()
            .filter(|id| !held.contains(id))
            .collect();
        for id in closed {
            let since = *self.closed_since.entry(id).or_insert(now);
            if now.saturating_duration_since(since) >= RETIRE_AFTER && self.retire_session(id, cx) {
                self.closed_since.remove(&id);
            }
        }
    }
    /// False if the conversation has something the store does not: a draft, a
    /// run, a question, an unsaved file.
    fn retire_session(&mut self, id: i64, cx: &mut Context<Self>) -> bool {
        let Some(view) = self.sessions.get(&id).cloned() else {
            return false;
        };
        let panes: Vec<i64> = self
            .reviews
            .keys()
            .copied()
            .filter(|pane| self.workspace.session_for_pane(*pane) == id)
            .collect();
        if panes
            .iter()
            .any(|pane| self.reviews[pane].read(cx).unsaved_files(cx))
        {
            return false;
        }
        if self.composer_drafts.restoring.contains(&id) || super::exit::in_progress(cx) {
            return false;
        }
        let settled = view.update(cx, |chat, cx| {
            // Remote conversations are kept in step by their own connection.
            !chat.summary.cwd.starts_with("remote://")
                && chat.can_release_session(cx)
                && (!chat.history_loaded() || chat.unload_history(cx))
                && !chat.external_submission_pending()
                && chat.available_for_managed_run(cx)
                && !chat.has_saved_draft()
                && !chat.needs_approval()
                && chat.settings.usage_limit.is_none()
                && chat.settings.mono.is_none()
        });
        if !settled {
            return false;
        }
        let chat = view.read(cx);
        if let Some(position) = chat.transcript.read(cx).suspended_position() {
            self.reading_positions.insert(id, position);
        }
        self.session_summaries.insert(id, chat.summary.clone());
        self.session_worktrees
            .insert(id, chat.settings.worktree_cwd.clone());
        self.draft_sessions.remove(&id);
        for pane in panes {
            // `workspace.reviews` reopens its tabs.
            if let Some(review) = self.reviews.remove(&pane) {
                self.review_events.remove(&review.entity_id());
            }
            if self.review_slide.as_ref().is_some_and(|s| s.0 == pane) {
                self.review_slide = None;
            }
        }
        // Snapshot a pending composer clear before dropping its last handle.
        self.save_composer_drafts(cx);
        self.sessions.remove(&id);
        self.session_events.remove(&id);
        self.forget_session_notices(id);
        self.stale_git.remove(&id);
        self.history_recency.remove(&id);
        // The sidebar still shows that it finished unseen.
        if !self.unseen_finished.contains(&id) {
            self.session_marks.remove(&id);
            self.tab_marks.remove(&id);
        }
        true
    }
    /// Conversations on screen reread their checkout at once. The others only
    /// remember to: with many in one folder, each would run Git again.
    pub(super) fn checkout_changed(&mut self, cwd: &str, changes: bool, cx: &mut Context<Self>) {
        let preview = self.session_preview.as_ref().map(|preview| preview.id);
        for (&id, view) in &self.sessions {
            if view.read(cx).review.read(cx).session().1 != cwd {
                continue;
            }
            let stale = self.stale_git.entry(id).or_default();
            if changes {
                stale.changes = true;
            } else {
                stale.actions = true;
            }
            if preview == Some(id) {
                self.shown_sessions.insert(id);
            }
        }
        self.refresh_stale_git(cx);
    }
    pub(super) fn refresh_stale_git(&mut self, cx: &mut Context<Self>) {
        for id in &self.shown_sessions {
            let Some(view) = self.sessions.get(id) else {
                continue;
            };
            let Some(stale) = self.stale_git.remove(id) else {
                continue;
            };
            view.update(cx, |view, cx| {
                if stale.actions {
                    view.refresh_git_actions(cx);
                }
                if stale.changes {
                    view.review.update(cx, |review, cx| review.refresh(cx));
                }
            });
        }
    }
    /// Every conversation that is not on screen gives up its history, which
    /// comes back from the store when it is shown.
    pub(crate) fn release_hidden_histories(&mut self, cx: &mut Context<Self>) {
        let preview = self.session_preview.as_ref().map(|preview| preview.id);
        for (&id, view) in &self.sessions {
            if !self.shown_sessions.contains(&id) && preview != Some(id) {
                view.update(cx, |chat, cx| chat.unload_history(cx));
            }
        }
    }
    /// The conversations in memory, Monos' included, with no turn under way.
    pub(super) fn settled_sessions(&self, cx: &App) -> Vec<i64> {
        let monos = self
            .monos
            .as_ref()
            .map(|monos| monos.read(cx).all_notification_chats(cx))
            .unwrap_or_default();
        self.sessions
            .values()
            .chain(&monos)
            .map(|view| view.read(cx))
            .filter(|chat| !chat.external_submission_pending() && chat.can_release_session(cx))
            .map(|chat| chat.summary.id)
            // A Mono that has not talked yet has no history.
            .filter(|id| *id != 0)
            .collect()
    }
    /// Store work that can wait for a quiet moment, off the UI thread and in
    /// short steps, so that a save never waits long for it.
    pub(crate) fn tidy_store(&self, cx: &mut Context<Self>) {
        const PAGES: u32 = 256;
        const STEPS: usize = 16;
        if super::exit::in_progress(cx) {
            return;
        }
        let idle = self.settled_sessions(cx);
        let store = self.store.clone();
        cx.background_executor()
            .spawn(async move {
                for id in idle {
                    let settled = locked(&store)
                        .and_then(|mut store| super::exit::export_session(&mut store, id));
                    // Nothing is lost: both are tried again later.
                    if let Err(error) = settled {
                        log::warn!("could not settle session {id} while idle: {error}");
                    }
                }
                if let Some(pool) = readers(&store) {
                    pool.trim();
                }
                for _ in 0..STEPS {
                    let freed = locked(&store).and_then(|store| store.incremental_vacuum(PAGES));
                    if !matches!(freed, Ok(pages) if pages > 0) {
                        break;
                    }
                }
            })
            .detach();
    }
}

/// Preserve remembered source controls when they refer to the selected model.
/// A deliberate native model override starts with fresh model-specific controls.
pub(super) fn new_session_settings(
    source: Option<monocode_core::agent::Settings>,
    model: Option<String>,
) -> monocode_core::agent::Settings {
    let mut settings = source.unwrap_or_default();
    if let Some(model) = model {
        if settings
            .model
            .as_ref()
            .is_some_and(|source| source != &model)
        {
            settings.effort = None;
            settings.fast = false;
            settings.thinking = None;
            settings.service_tier = None;
            settings.model_settings.clear();
        }
        settings.model = Some(model);
    }
    settings
}

/// The user's defaults for a new session: provider, model, access, effort and
/// account. Read on the UI thread, applied with the store in the background,
/// so every way of starting a session (new tab, split) begins the same way.
pub(super) struct NewSessionDefaults {
    kind: Kind,
    model: Option<String>,
    account: monocode_core::accounts::Profile,
    access: monocode_core::agent::AccessMode,
    effort: Option<String>,
}

impl NewSessionDefaults {
    pub(super) fn read(choice: super::new_chat_choice::NewChatChoice, cwd: &str, cx: &App) -> Self {
        let super::new_chat_choice::NewChatChoice { kind, model } = choice;
        Self {
            kind,
            model,
            account: crate::accounts::get(cx)
                .map(|center| center.read(cx).selected(kind, cwd))
                .unwrap_or_default(),
            access: crate::conversation::default_access(cx),
            effort: crate::conversation::preferred_effort(kind.id(), cx),
        }
    }

    /// Create the session and save its starting settings.
    pub(super) fn create(
        self,
        store: &monocode_core::store::Store,
        cwd: &str,
        worktree_cwd: Option<String>,
    ) -> Result<(Session, monocode_core::agent::Settings), String> {
        let Self {
            kind,
            model,
            account,
            access,
            effort,
        } = self;
        let summary = store.create(kind.id(), cwd)?;
        let mut settings = new_session_settings(
            store
                .desktop_preferences()
                .and_then(|preferences| preferences.session_defaults(kind.id(), cwd)),
            model,
        );
        settings.access = access;
        if let Some(effort) = effort {
            settings.model_settings.retain(|key, _| {
                !matches!(
                    key.as_str(),
                    "effort" | "reasoning" | "reasoningEffort" | "reasoning_effort"
                )
            });
            settings.effort = Some(effort);
        }
        settings.account = account;
        settings.worktree_cwd = worktree_cwd;
        if settings.model.is_some()
            || settings.effort.is_some()
            || !settings.model_settings.is_empty()
            || settings.worktree_cwd.is_some()
            || settings.account.id != monocode_core::accounts::DEFAULT
            || access != Default::default()
        {
            store.save_agent_settings(summary.id, &settings)?;
        }
        Ok((summary, settings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use monocode_core::{agent::Settings, store::Store};

    #[gpui::test]
    fn an_unsent_message_returns_after_a_restart_and_goes_once_it_is_sent(cx: &mut TestAppContext) {
        let dir = tempfile_dir("composer-drafts");
        let files = || Arc::new(ComposerDrafts::new(dir.join("drafts")));
        let (window, a, b) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| shell.use_composer_drafts(files(), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                for (id, text) in [(a, "还没发出去\n第二行"), (b, "another")] {
                    let input = shell.sessions[&id].read(cx).input.clone();
                    input.update(cx, |input, cx| input.set_text(text.into(), cx));
                }
            })
            .unwrap();
        cx.run_until_parked();
        assert!(files().load().is_empty(), "typing does not write each time");
        cx.executor().advance_clock(DRAFT_SAVE_DELAY);
        cx.run_until_parked();
        assert_eq!(files().load()[&a].text, "还没发出去\n第二行");
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        // An attachment that has gone is named, and the text still returns.
        let saved = files();
        saved.put(
            b,
            ComposerDraft {
                text: "another".into(),
                attachments: vec![dir.join("gone.png")],
            },
        );
        saved.flush().unwrap();
        let (window, again, _) = crate::shell::tests::window(cx);
        assert_eq!(again, a);
        window
            .update(cx, |shell, _, cx| shell.use_composer_drafts(files(), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let text = |id: i64| shell.sessions[&id].read(cx).input.read(cx).content.clone();
                assert_eq!(text(a), "还没发出去\n第二行");
                assert_eq!(text(b), "another");
                assert!(shell.error.as_ref().unwrap().contains("gone.png"));
                let input = shell.sessions[&a].read(cx).input.clone();
                input.update(cx, |input, cx| input.set_text(String::new(), cx));
            })
            .unwrap();
        // Without waiting: a sent message must not come back.
        cx.run_until_parked();
        assert!(!files().load().contains_key(&a));
        window
            .update(cx, |shell, _, cx| shell.forget_composer(b, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(files().load().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn draft_timer_and_exit_keep_the_selection_under_ime_until_commit(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;
        let dir = tempfile_dir("ime-draft");
        let files = Arc::new(ComposerDrafts::new(dir.join("drafts")));
        let (window, id, _) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.use_composer_drafts(files.clone(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                let input = shell.sessions[&id].read(cx).input.clone();
                input.update(cx, |i, cx| {
                    i.set_text("保留原文".into(), cx);
                    i.replace_and_mark_text_in_range(Some(2..4), "zh", None, w, cx);
                    i.replace_and_mark_text_in_range(None, "zhong", None, w, cx);
                    assert_eq!(i.content, "保留zhong");
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(DRAFT_SAVE_DELAY);
        cx.run_until_parked();
        assert_eq!(files.load()[&id].text, "保留原文");
        window
            .update(cx, |shell, w, cx| {
                shell.drafts_for_exit(cx).unwrap().flush().unwrap();
                assert_eq!(files.load()[&id].text, "保留原文");
                let input = shell.sessions[&id].read(cx).input.clone();
                input.update(cx, |i, cx| {
                    i.replace_and_mark_text_in_range(None, "中", None, w, cx);
                    i.unmark_text(w, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(DRAFT_SAVE_DELAY);
        cx.run_until_parked();
        assert_eq!(files.load()[&id].text, "保留中");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn typing_while_files_are_checked_preserves_the_restored_manifest(cx: &mut TestAppContext) {
        let dir = tempfile_dir("restore-edit");
        let file = dir.join("notes.txt");
        std::fs::write(&file, "synthetic").unwrap();
        let files = Arc::new(ComposerDrafts::new(dir.join("drafts")));
        let (window, id, _) = crate::shell::tests::window(cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                shell.composer_drafts.files = Some(files.clone());
                let draft = ComposerDraft {
                    text: "before".into(),
                    attachments: vec![file.clone()],
                };
                shell.composer_drafts.saved.insert(id, draft.clone());
                shell.composer_drafts.waiting.insert(id, draft);
                shell.restore_composer(id, cx);
                let chat = shell.sessions[&id].read(cx);
                assert!(chat.loading_attachments());
                assert_eq!(chat.composer_attachments(), std::slice::from_ref(&file));
                chat.input
                    .clone()
                    .update(cx, |i, cx| i.set_text("edited".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(DRAFT_SAVE_DELAY);
        cx.run_until_parked();
        let saved = files.load();
        assert_eq!(saved[&id].text, "edited");
        assert_eq!(saved[&id].attachments, [file]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn attachment_only_and_mono_drafts_survive_validation_and_removal(cx: &mut TestAppContext) {
        let dir = tempfile_dir("draft-attachments");
        let file = dir.join("notes.txt");
        std::fs::write(&file, "notes").unwrap();
        let files = Arc::new(ComposerDrafts::new(dir.join("drafts")));
        let (window, id, _) = crate::shell::tests::window(cx);
        let (mono, mid) = window
            .update(cx, |shell, _, cx| {
                shell.use_composer_drafts(files.clone(), cx);
                let summary = locked(&shell.store)
                    .unwrap()
                    .create("codex", "/mono")
                    .unwrap();
                let mid = summary.id;
                let mono = cx.new(|cx| Conversation::new(summary, shell.store.clone(), cx));
                shell.watch_mono_composer(mono.clone(), cx);
                (mono, mid)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&id]
                    .update(cx, |chat, cx| chat.quick_attach(vec![file.clone()], cx));
                let input = mono.read(cx).input.clone();
                input.update(cx, |input, cx| input.set_text("unsent".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(DRAFT_SAVE_DELAY);
        cx.run_until_parked();
        let saved = files.load();
        assert_eq!(saved[&id].attachments, vec![file.clone()]);
        assert_eq!(saved[&mid].text, "unsent");
        let (second, restored, _) = crate::shell::tests::window(cx);
        second
            .update(cx, |shell, _, cx| {
                shell.use_composer_drafts(files.clone(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        second
            .update(cx, |shell, _, cx| {
                assert_eq!(
                    shell.sessions[&restored].read(cx).composer_attachments(),
                    &[file]
                );
            })
            .unwrap();
        window
            .update(cx, |shell, _, cx| shell.forget_composer(mid, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!files.load().contains_key(&mid));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_read_on_the_ui_thread_does_not_wait_for_the_store() {
        let dir = tempfile_dir("read-now");
        let store: Database = Arc::new(Mutex::new(
            Store::open_monocode(&dir.join("monocode.db")).unwrap(),
        ));
        let id = locked(&store).unwrap().create("codex", "/work").unwrap().id;
        share_readers(&store);
        let read = || read_now(&store, |db| db.persisted_session_id(id));
        let free = read().unwrap();
        // Waiting for the store would never return, because this test holds it.
        let busy = store.lock().unwrap();
        assert_eq!(read().unwrap(), free);
        assert!(if_free(&store, |db| db.groups("/work")).is_none());
        assert!(read_apart(&store, |db| db.groups("/work")).is_ok());
        let pooled = || crate::runtime::read_store(&store, |db| db.session(id));
        assert_eq!(pooled().unwrap().unwrap().id, id);
        busy.title(id, "new title").unwrap();
        assert_eq!(pooled().unwrap().unwrap().title, "new title");
        drop(busy);
        assert!(if_free(&store, |db| db.groups("/work")).unwrap().is_ok());
        std::fs::remove_dir_all(dir).ok();
    }

    pub(super) fn tempfile_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("shell-{name}-{}", monocode_core::mono::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[gpui::test]
    fn whole_project_sidebar_keeps_seven_today_sessions_across_worktrees_lazy(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open_monocode(std::path::Path::new(":memory:")).unwrap();
        let mut summaries = Vec::new();
        let mut main = HashSet::new();
        let mut feature = HashSet::new();
        for i in 0..7 {
            let mut summary = store.create("codex", "/work/project").unwrap();
            summary.has_messages = true;
            summary.updated_at = monocode_core::time::now_ms();
            if i < 3 {
                main.insert(summary.id);
            } else {
                feature.insert(summary.id);
                store
                    .save_agent_settings(
                        summary.id,
                        &Settings {
                            worktree_cwd: Some("/work/feature".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            summaries.push(summary);
        }
        let archived = store.create("codex", "/work/project").unwrap();
        let mut archived = archived;
        archived.has_messages = true;
        archived.archived = true;
        summaries.push(archived);
        let mut other = store
            .create("codex", "/work/unlisted-other-project")
            .unwrap();
        other.has_messages = true;
        summaries.push(other);
        let database = Arc::new(Mutex::new(store));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Shell::new(database, summaries, "/work/project".into(), None, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |shell, _, cx| {
                let entities = shell.sessions.len();
                assert_eq!(shell.sidebar_session_ids(cx).len(), 7);
                shell.worktree_focus.insert(
                    "/work/project".into(),
                    crate::worktree_switcher::WorktreeFocus {
                        path: "/work/feature".into(),
                        branch: Some("feature".into()),
                    },
                );
                assert_eq!(
                    shell
                        .sidebar_session_ids(cx)
                        .into_iter()
                        .collect::<HashSet<_>>(),
                    feature
                );
                shell.worktree_focus.insert(
                    "/work/project".into(),
                    crate::worktree_switcher::WorktreeFocus {
                        path: "/work/project".into(),
                        branch: None,
                    },
                );
                assert_eq!(
                    shell
                        .sidebar_session_ids(cx)
                        .into_iter()
                        .collect::<HashSet<_>>(),
                    main
                );
                shell.worktree_focus.clear();
                assert_eq!(shell.sidebar_session_ids(cx).len(), 7);
                assert_eq!(
                    shell.sessions.len(),
                    entities,
                    "counting and narrowing history stays metadata-only"
                );
                assert!(
                    !shell
                        .workspace
                        .projects
                        .contains(&"/work/unlisted-other-project".into()),
                    "a session cwd must not invent a project rail entry"
                );
            })
            .unwrap();
    }

    #[test]
    fn remembered_controls_survive_the_mapped_native_model_default() {
        let remembered = Settings {
            model: Some("model-a".into()),
            effort: Some("high".into()),
            model_settings: [("reasoningEffort".into(), "high".into())].into(),
            ..Default::default()
        };
        let selected = new_session_settings(Some(remembered.clone()), Some("model-a".into()));
        assert_eq!(selected.effort.as_deref(), Some("high"));
        assert_eq!(
            selected
                .model_settings
                .get("reasoningEffort")
                .map(String::as_str),
            Some("high")
        );
        let changed = new_session_settings(Some(remembered), Some("model-b".into()));
        assert_eq!(changed.model.as_deref(), Some("model-b"));
        assert!(changed.effort.is_none());
        assert!(changed.model_settings.is_empty());
    }

    #[gpui::test]
    fn restoring_large_history_materializes_only_visible_chats(cx: &mut TestAppContext) {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut summaries = Vec::new();
        for i in 0..1200 {
            let cwd = if i < 1000 {
                "/work/history"
            } else {
                "/work/other"
            };
            let mut session = store.create("codex", cwd).unwrap();
            session.title = format!("Saved conversation {i}");
            session.has_messages = true;
            summaries.push(session);
        }
        let first = summaries[0].id;
        let oldest = summaries[999].id;
        let mut workspace = Workspace::default();
        workspace.open(oldest);
        workspace.open(first);
        let saved = serde_json::to_string(&workspace).unwrap();
        let database = Arc::new(Mutex::new(store));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Shell::new(database, summaries, "/work/history".into(), Some(saved), cx)
                })
            })
            .unwrap()
        });
        window
            .update(cx, |shell, window, cx| {
                assert_eq!(shell.session_summaries.len(), 1200);
                assert_eq!(shell.sessions.len(), 1);
                assert_eq!(shell.session_marks.len(), 1);
                assert_eq!(shell.tab_marks.len(), 1);
                assert_eq!(shell.sidebar_session_ids(cx).len(), 1000);
                assert_eq!(shell.visible_tabs(cx).len(), 2);
                assert_eq!(
                    shell.tab_copy(oldest, cx).headline,
                    "Saved conversation 999"
                );
                shell.query = "saved conversation 999".into();
                assert_eq!(shell.sidebar_session_ids(cx), [oldest]);
                assert_eq!(
                    shell.sessions.len(),
                    1,
                    "filtering old history must remain metadata-only"
                );
                shell.query.clear();
                shell.run_session_menu(oldest, "pin", window, cx);
                assert!(shell.session_metadata(oldest, cx).summary.pinned);
                assert_eq!(
                    shell.sessions.len(),
                    1,
                    "metadata actions must not construct chats"
                );
                shell.open(oldest, window, cx);
                assert_eq!(shell.workspace.active, Some(oldest));
                assert_eq!(shell.sessions.len(), 2);
            })
            .unwrap();
    }
    #[gpui::test]
    fn inactive_history_cache_has_a_count_bound_and_reopens_evicted_history(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = super::super::tests::window(cx);
        let ids = window
            .update(cx, |shell, _, cx| {
                let mut summaries = Vec::new();
                {
                    let mut store = locked(&shell.store).unwrap();
                    for i in 0..12 {
                        let summary = store.create("codex", "/work/cache").unwrap();
                        store
                            .write_rows(
                                summary.id,
                                0,
                                &[monocode_core::transcript::Row {
                                    role: "assistant".into(),
                                    text: format!("Saved answer {i}"),
                                    first: true,
                                    sent_at: None,
                                }],
                            )
                            .unwrap();
                        summaries.push(summary);
                    }
                }
                let ids = summaries.iter().map(|s| s.id).collect::<Vec<_>>();
                for summary in summaries {
                    let id = summary.id;
                    shell.add(summary, cx);
                    shell.history_clock += 1;
                    shell.history_recency.insert(id, shell.history_clock);
                    shell.sessions[&id].update(cx, |view, cx| view.load(cx));
                }
                ids
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                shell.update_chat_visibility(cx);
                assert_eq!(shell.workspace.active, Some(active));
                let retained = ids
                    .iter()
                    .filter(|&&id| shell.sessions[&id].read(cx).history_loaded())
                    .count();
                assert!(
                    retained <= 8,
                    "inactive cache must stay bounded: {retained}"
                );
                assert!(!shell.sessions[&ids[0]].read(cx).history_loaded());
                shell.open(ids[0], window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let chat = shell.sessions[&ids[0]].read(cx);
                assert!(chat.history_loaded());
                assert_eq!(
                    chat.transcript.read(cx).source_rows()[0].text,
                    "Saved answer 0"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_quiet_moment_folds_what_settled_chats_streamed_into_their_histories(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = crate::shell::tests::window(cx);
        let dir = std::env::temp_dir().join(format!(
            "monocode-tidy-store-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ids = window
            .update(cx, |shell, _, cx| {
                let mut store = Store::open_monocode(&dir.join("monocode.db")).unwrap();
                let mut ids = Vec::new();
                for _ in 0..2 {
                    let summary = store.create("codex", "/work").unwrap();
                    let id = summary.id;
                    let mut saved = store.load(id).unwrap();
                    let at = saved.begin("user");
                    saved.append("Question");
                    store.write_rows(id, at, &saved.rows[at..]).unwrap();
                    let at = saved.begin("assistant");
                    store.write_rows(id, at, &saved.rows[at..]).unwrap();
                    saved.append("Streamed answer");
                    store
                        .append_stream_journal(id, &[(at, &saved.rows[at..])], None)
                        .unwrap();
                    ids.push(id);
                    shell.add_loaded(summary, cx);
                }
                *locked(&shell.store).unwrap() = store;
                shell.sessions[&ids[1]].update(cx, |chat, _| chat.busy = true);
                let settled = shell.settled_sessions(cx);
                assert!(settled.contains(&active) && settled.contains(&ids[0]));
                assert!(!settled.contains(&ids[1]));
                shell.tidy_store(cx);
                ids
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                let mut store = locked(&shell.store).unwrap();
                // Nothing is left to fold, and nothing was lost.
                assert!(!store.settle_stream_journal(ids[0]).unwrap());
                // A running turn folds its own when it ends.
                assert!(store.settle_stream_journal(ids[1]).unwrap());
                for id in &ids {
                    let rows = store.load(*id).unwrap().rows;
                    assert_eq!(rows.last().unwrap().text, "Streamed answer");
                }
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `count` saved conversations in one folder, loaded but without a tab.
    fn add_closed(
        window: gpui::WindowHandle<Shell>,
        count: usize,
        cx: &mut TestAppContext,
    ) -> Vec<i64> {
        let ids = window
            .update(cx, |shell, _, cx| {
                let mut ids = Vec::new();
                for i in 0..count {
                    let mut summary = {
                        let mut store = locked(&shell.store).unwrap();
                        let summary = store.create("codex", "/work/many").unwrap();
                        let row = monocode_core::transcript::Row {
                            role: "assistant".into(),
                            text: format!("Saved answer {i}"),
                            first: true,
                            sent_at: None,
                        };
                        store.write_rows(summary.id, 0, &[row]).unwrap();
                        summary
                    };
                    summary.has_messages = true;
                    ids.push(summary.id);
                    shell.add_loaded(summary, cx);
                    shell.sessions[ids.last().unwrap()].update(cx, |view, cx| view.load(cx));
                }
                ids
            })
            .unwrap();
        cx.run_until_parked();
        ids
    }

    #[gpui::test]
    fn closed_session_hands_position_to_its_next_entity_after_grace(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let id = add_closed(window, 1, cx)[0];
        window
            .update(cx, |shell, _, cx| {
                let transcript = shell.sessions[&id].read(cx).transcript.clone();
                transcript.update(cx, |v, cx| v.reveal_search(0, "Saved", cx));
                shell.retire_closed_sessions(cx);
            })
            .unwrap();
        cx.executor().advance_clock(RETIRE_AFTER);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                shell.retire_closed_sessions(cx);
                assert!(!shell.sessions.contains_key(&id));
                let saved = shell.reading_positions[&id];
                assert!(!saved.following);
                let chat = shell.ensure_session(id, cx).unwrap();
                let seeded = chat
                    .read(cx)
                    .transcript
                    .read(cx)
                    .suspended_position()
                    .unwrap();
                assert_eq!(seeded.key, saved.key);
                assert!(!seeded.following);
                assert!(!shell.reading_positions.contains_key(&id));
            })
            .unwrap();
    }

    #[gpui::test]
    fn closed_conversations_are_let_go_after_their_grace_and_reopen_from_the_store(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = crate::shell::tests::window(cx);
        let ids = add_closed(window, 50, cx);
        let drafting = ids[7];
        let (observations, entities) = window
            .update(cx, |shell, _, cx| {
                shell.sessions[&drafting].update(cx, |chat, cx| {
                    chat.input
                        .update(cx, |input, cx| input.set_text("not sent yet".into(), cx));
                });
                shell.retire_closed_sessions(cx);
                assert!(ids.iter().all(|id| shell.sessions.contains_key(id)));
                let entities: Vec<_> = ids
                    .iter()
                    .filter(|id| **id != drafting)
                    .map(|id| shell.sessions[id].downgrade())
                    .collect();
                (shell.observations.len(), entities)
            })
            .unwrap();
        cx.executor().advance_clock(RETIRE_AFTER);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| shell.retire_closed_sessions(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(entities.iter().all(|view| view.upgrade().is_none()));
        window
            .update(cx, |shell, window, cx| {
                for id in &ids {
                    assert_eq!(shell.sessions.contains_key(id), *id == drafting);
                    assert_eq!(shell.session_events.contains_key(id), *id == drafting);
                    assert!(shell.session_summaries.contains_key(id));
                }
                assert!(shell.sessions.contains_key(&active));
                // A conversation's subscriptions never joined the window's own.
                assert!(shell.observations.len() <= observations);
                shell.open(ids[3], window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let chat = shell.sessions[&ids[3]].read(cx);
                assert_eq!(
                    chat.transcript.read(cx).source_rows()[0].text,
                    "Saved answer 3"
                );
                let draft = shell.sessions[&drafting].read(cx).input.read(cx);
                assert_eq!(draft.content.as_ref(), "not sent yet");
            })
            .unwrap();
    }

    #[gpui::test]
    fn hidden_histories_go_when_the_app_is_idle_and_come_back(cx: &mut TestAppContext) {
        let (window, _, active) = crate::shell::tests::window(cx);
        // Few enough that the usual limits would keep them all.
        let ids = add_closed(window, 4, cx);
        window
            .update(cx, |shell, window, cx| {
                shell.update_chat_visibility(cx);
                assert!(
                    ids.iter()
                        .all(|id| shell.sessions[id].read(cx).history_loaded())
                );
                shell.release_hidden_histories(cx);
                for id in &ids {
                    assert!(!shell.sessions[id].read(cx).history_loaded());
                }
                assert!(shell.sessions[&active].read(cx).history_loaded());
                shell.open(ids[2], window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let chat = shell.sessions[&ids[2]].read(cx);
                assert!(chat.history_loaded());
                assert_eq!(
                    chat.transcript.read(cx).source_rows()[0].text,
                    "Saved answer 2"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_checkout_change_reaches_hidden_conversations_only_once_they_are_shown(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let ids = add_closed(window, 20, cx);
        window
            .update(cx, |shell, window, cx| shell.open(ids[0], window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                shell.stale_git.clear();
                shell.checkout_changed("/work/many", false, cx);
                shell.checkout_changed("/work/many", true, cx);
                // Only the one on screen was told to read anything.
                assert!(!shell.stale_git.contains_key(&ids[0]));
                assert_eq!(shell.stale_git.len(), 19);
                assert!(shell.stale_git[&ids[1]].actions && shell.stale_git[&ids[1]].changes);
                shell.checkout_changed("/work/elsewhere", true, cx);
                assert_eq!(shell.stale_git.len(), 19);
                shell.open(ids[1], window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(!shell.stale_git.contains_key(&ids[1]));
                assert!(shell.stale_git.contains_key(&ids[2]));
            })
            .unwrap();
    }
}
