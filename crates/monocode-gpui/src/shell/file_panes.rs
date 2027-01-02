//! File panes share the session pane tree and title strip. Moving a pane
//! transfers its entity, preserving dirty documents, selection and scroll.
use super::*;

impl Shell {
    pub(super) fn independent_file_pane(&mut self, id: i64, cx: &mut Context<Self>) -> Option<i64> {
        let pane = self.take_review_pane(id, cx)?;
        self.workspace.open(pane);
        Some(pane)
    }

    /// On a committed chat drop, leave its file surface in the original
    /// layout slot and give the existing conversation its own movable pane.
    pub(super) fn separate_session_review(
        &mut self,
        id: i64,
        cx: &mut Context<Self>,
    ) -> Option<i64> {
        if self.workspace.reviews.get(&id)?.chat_hidden {
            return None;
        }
        let pane = self.take_review_pane(id, cx)?;
        self.workspace.swap_session(id, pane);
        self.workspace.open(id);
        Some(pane)
    }

    /// A chat can be dropped on its attached file, but never on itself.
    pub(super) fn session_review_hit(&self, id: i64, position: Point<Pixels>) -> Option<Edge> {
        let state = self.workspace.reviews.get(&id)?;
        if state.chat_hidden {
            return None;
        }
        let bounds = self.split_bounds.get(&id)?.get()?;
        let width = bounds.size.width.as_f32();
        let rect = Rect {
            x: width * (1. - state.ratio),
            y: 0.,
            w: width * state.ratio,
            h: bounds.size.height.as_f32(),
        };
        let x = (position.x - bounds.left()).as_f32();
        let y = (position.y - bounds.top()).as_f32();
        (bounds.contains(&position) && x >= rect.x)
            .then(|| crate::pane_layout::edge_from_point(x, y, rect))
    }

    fn take_review_pane(&mut self, id: i64, cx: &mut Context<Self>) -> Option<i64> {
        if self.workspace.review_owners.contains_key(&id)
            || self
                .workspace
                .reviews
                .get(&id)
                .is_some_and(|r| r.chat_hidden)
        {
            return Some(id);
        }
        let review = self.reviews.remove(&id)?;
        let pane = self.workspace.next_pane_id();
        self.workspace.review_owners.insert(pane, id);
        self.workspace.reviews.remove(&id);
        self.reviews.insert(pane, review.clone());
        self.review_slide = None;
        review.update(cx, |r, cx| {
            r.state.chat_hidden = true;
            r.set_deferred(false, cx);
            cx.emit(crate::review::ReviewEvent::Changed);
            cx.notify();
        });
        self.workspace
            .reviews
            .insert(pane, review.read(cx).state.clone());
        Some(pane)
    }

    pub(super) fn open_file_pane(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let owner = self.workspace.session_for_pane(id);
        if self.deleting.contains(&owner) {
            return;
        }
        let mono_owned = self.workspace.mono_panes.contains_key(&owner);
        if let Some(TitleTab::Mono { project, .. }) = self.workspace.mono_panes.get(&owner).cloned()
        {
            if !project.is_empty() {
                self.workspace.project = project;
            }
        } else {
            let Some(session) = self.ensure_session(owner, cx) else {
                return;
            };
            self.workspace.project = session.read(cx).summary.cwd.clone();
        }
        if let Some(monos) = &self.monos {
            monos.update(cx, |m, cx| m.close(cx));
        }
        self.navigation_revision += 1;
        self.leave_app_views(cx);
        self.close_preview(cx);
        self.workspace.open(id);
        if !mono_owned {
            self.workspace
                .project_focus
                .insert(self.workspace.project.clone(), id);
            self.record_worktree_session(id, cx);
        }
        self.history.record(id);
        self.review_focused = true;
        // A click inside the pane has already placed the caret. Focusing the
        // pane again would move it to the first paragraph of a document.
        if let Some(review) = self.review_for(id, cx)
            && !review.read(cx).contains_focused(window, cx)
        {
            review.update(cx, |r, cx| r.focus_active(window, cx));
        }
        if let Some(tab) = self.workspace.tab_of(id) {
            self.remember_title_tab(TitleTab::Session(tab));
        }
        self.reveal_active_tab(cx);
        self.persist(cx);
        cx.notify();
    }

    fn active_mono_pane_for_file(&mut self, cx: &mut Context<Self>) -> Option<i64> {
        if self.mono_active(cx) {
            let monos = self.monos.clone()?;
            let mono_id = monos.read(cx).active.clone()?;
            monos.update(cx, |m, cx| {
                m.pane_chat(&mono_id, cx);
                m.close(cx);
            });
            return Some(
                self.workspace
                    .mono_pane(&mono_id)
                    .unwrap_or_else(|| self.workspace.mono_tab_pane(self.mono_tab(mono_id))),
            );
        }
        let active = self.workspace.active?;
        if self.workspace.mono_panes.contains_key(&active) {
            return Some(active);
        }
        let owner = self.workspace.session_for_pane(active);
        self.workspace
            .mono_panes
            .contains_key(&owner)
            .then_some(owner)
    }

    /// Opens `tab` in a split file pane beside `mono_pane`, reusing any sibling
    /// file pane in that tab or any existing live editor for `tab` so the Mono
    /// chat and file stay side-by-side even when no regular session is active.
    pub(super) fn open_file_beside_mono(
        &mut self,
        mono_pane: i64,
        tab: crate::review::ReviewTab,
        edge: Edge,
        location: Option<(usize, usize)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let crate::review::ReviewTab::File { cwd, path } = &tab {
            let recent = self.workspace.recent_files.entry(cwd.clone()).or_default();
            recent.retain(|old| old != path);
            recent.insert(0, path.clone());
            recent.truncate(30);
        }
        if let Some(mono_id) = self.mono_pane_id(mono_pane).map(str::to_owned)
            && let Some(monos) = self.monos.clone()
        {
            monos.update(cx, |m, cx| {
                m.pane_chat(&mono_id, cx);
                m.close(cx);
            });
        }
        let sibling_file = self.workspace.tab_of(mono_pane).and_then(|tab_key| {
            self.workspace
                .layout(tab_key)
                .leaf_ids()
                .into_iter()
                .find(|leaf| self.workspace.review_owners.contains_key(leaf))
        });
        // Unsaved edits of this file elsewhere come here with their editor. A
        // second editor would show the old text and save over the first.
        let unsaved = |pane: &i64| {
            self.reviews
                .get(pane)
                .is_some_and(|review| review.read(cx).has_unsaved(&tab, cx))
        };
        let sibling_file = sibling_file.filter(|pane| {
            unsaved(pane)
                || !self
                    .reviews
                    .keys()
                    .any(|other| other != pane && unsaved(other))
        });
        let file_pane = if let Some(pane) = sibling_file {
            if let Some(review) = self.review_for(pane, cx) {
                review.update(cx, |r, cx| {
                    r.open(tab.clone(), cx);
                    r.set_visible(true, cx);
                });
            }
            pane
        } else {
            let live = |(&pane_id, review): (&i64, &Entity<crate::review::ReviewPane>)| {
                let ix = review
                    .read(cx)
                    .state
                    .tabs
                    .iter()
                    .position(|existing| existing.same_tab(&tab))?;
                Some((pane_id, ix))
            };
            let existing = self
                .reviews
                .iter()
                .filter(|(_, review)| review.read(cx).has_unsaved(&tab, cx))
                .find_map(live)
                .or_else(|| self.reviews.iter().find_map(live));
            let pane = if let Some((existing_id, ix)) = existing {
                if self.workspace.review_owners.contains_key(&existing_id) {
                    if let Some(review) = self.reviews.get(&existing_id).cloned() {
                        review.update(cx, |r, cx| {
                            r.open(tab.clone(), cx);
                            r.set_visible(true, cx);
                        });
                    }
                    existing_id
                } else if let Some(detached) = self.detach_review_tab_pane(existing_id, ix, cx) {
                    detached
                } else {
                    let pane = self.workspace.next_pane_id();
                    self.workspace.review_owners.insert(pane, mono_pane);
                    let state = crate::review::ReviewState {
                        tabs: vec![tab.clone()],
                        active: 0,
                        ratio: 0.5,
                        chat_hidden: true,
                    };
                    let review = self.make_review(pane, state.clone(), cx);
                    self.workspace.reviews.insert(pane, state);
                    review.update(cx, |r, cx| r.set_visible(true, cx));
                    pane
                }
            } else {
                let pane = self.workspace.next_pane_id();
                self.workspace.review_owners.insert(pane, mono_pane);
                let state = crate::review::ReviewState {
                    tabs: vec![tab.clone()],
                    active: 0,
                    ratio: 0.5,
                    chat_hidden: true,
                };
                let review = self.make_review(pane, state.clone(), cx);
                self.workspace.reviews.insert(pane, state);
                review.update(cx, |r, cx| r.set_visible(true, cx));
                pane
            };
            // An editor moved here from a session now answers to this Mono, so
            // "Add to chat" reaches the chat beside it and not a hidden one.
            self.workspace.review_owners.insert(pane, mono_pane);
            let before = self.active_leaves();
            self.workspace.place(pane, mono_pane, edge);
            self.begin_pane_motion(before, cx);
            pane
        };

        self.navigation_revision += 1;
        self.leave_app_views(cx);
        self.leave_app_search(cx);
        self.close_preview(cx);
        self.workspace.open(file_pane);
        self.history.record(file_pane);
        self.review_focused = true;
        if let Some(review) = self.review_for(file_pane, cx) {
            review.update(cx, |r, cx| {
                r.set_visible(true, cx);
                r.focus_active(window, cx);
                if let Some((line, column)) = location {
                    r.navigate_file(line, column, cx);
                }
            });
        }
        if let Some(tab_key) = self.workspace.tab_of(file_pane) {
            self.remember_title_tab(TitleTab::Session(tab_key));
        }
        self.reveal_active_tab(cx);
        self.fit_sidebar(cx);
        self.persist(cx);
        cx.notify();
    }

    /// Routes an editable local path or `file://` URL into the built-in editor.
    /// When a Mono is active (including when no regular session is active),
    /// splits the file beside the Mono chat so both remain side-by-side.
    pub(crate) fn open_path_in_app(
        &mut self,
        raw: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut cwd = self.git.read(cx).project().to_owned();
        if cwd.is_empty() {
            cwd = self.working_copy().to_owned();
        }
        let (path, location) = crate::file_editor::file_location(raw, &cwd);
        if crate::file_editor::prefers_default_app(std::path::Path::new(&path)) {
            crate::file_editor::open_path_with_default_app_or_search(&path, &cwd, cx);
            return;
        }
        self.click_opened_document = crate::file_editor::opens_only_in_app(&path);
        let tab = crate::review::ReviewTab::File {
            cwd,
            path: path.clone(),
        };
        if let Some(mono_pane) = self.active_mono_pane_for_file(cx) {
            self.open_file_beside_mono(mono_pane, tab, Edge::Right, location, window, cx);
            return;
        }
        if self.workspace.active.is_none() {
            self.ensure_project_session(window, cx);
        }
        self.open_review(tab, window, cx);
        if self.workspace.active.is_none() {
            if crate::file_editor::opens_only_in_app(&path) {
                self.pending_open_path = Some(raw.to_owned());
            } else {
                crate::file_editor::open_path_with_default_app(&path, "", cx);
            }
            return;
        }
        if let Some((line, column)) = location
            && let Some(pane) = self.active_review(cx)
        {
            pane.update(cx, |pane, cx| pane.navigate_file(line, column, cx));
        }
    }

    /// Routes an `OpenPath` click from a floating Mono panel directly into the
    /// workspace without depending on main-window keyboard focus.
    pub(crate) fn open_path_from_floating(
        &mut self,
        mono_id: &str,
        raw: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut cwd = self.git.read(cx).project().to_owned();
        if cwd.is_empty() {
            cwd = self.working_copy().to_owned();
        }
        let (path, location) = crate::file_editor::file_location(raw, &cwd);
        if crate::file_editor::prefers_default_app(std::path::Path::new(&path)) {
            crate::file_editor::open_path_with_default_app_or_search(&path, &cwd, cx);
            return;
        }
        self.click_opened_document = crate::file_editor::opens_only_in_app(&path);
        if let Some(monos) = self.monos.clone()
            && monos.read(cx).roster.get(mono_id).is_some()
        {
            monos.update(cx, |m, cx| {
                m.pane_chat(mono_id, cx);
                m.close(cx);
            });
            let mono_pane = self
                .workspace
                .mono_pane(mono_id)
                .unwrap_or_else(|| self.workspace.mono_tab_pane(self.mono_tab(mono_id.into())));
            self.open_file_beside_mono(
                mono_pane,
                crate::review::ReviewTab::File { cwd, path },
                Edge::Right,
                location,
                window,
                cx,
            );
            return;
        }
        self.open_path_in_app(raw, window, cx);
    }

    pub(crate) fn queue_mono_file_split(
        &mut self,
        mono_id: &str,
        paths: Vec<std::path::PathBuf>,
        edge: Edge,
        cx: &mut Context<Self>,
    ) {
        let target = if let Some(pane) = self.workspace.mono_pane(mono_id) {
            pane
        } else if self
            .monos
            .as_ref()
            .is_some_and(|m| m.read(cx).active.as_deref() == Some(mono_id))
        {
            super::mono_panes::MONO_VIEW
        } else {
            return;
        };
        self.drop_files_at_edge(target, paths, edge, cx);
    }

    pub(super) fn open_local_paths(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = self.working_copy().to_owned();
        for path in paths {
            if crate::file_editor::prefers_default_app(&path) {
                crate::file_editor::open_resolved_path_with_default_app(path, cx);
            } else {
                let tab = crate::review::ReviewTab::File {
                    cwd: cwd.clone(),
                    path: path.to_string_lossy().into_owned(),
                };
                if let Some(mono_pane) = self.active_mono_pane_for_file(cx) {
                    self.open_file_beside_mono(mono_pane, tab, Edge::Right, None, window, cx);
                } else {
                    if self.workspace.active.is_none() {
                        self.ensure_project_session(window, cx);
                    }
                    self.open_review(tab, window, cx);
                }
            }
        }
    }

    /// Native local file picker (`⌘⇧O` / File → Open File…). Opens editable
    /// local files (including `.docx`, `.md`, `.txt`) directly inside the
    /// active chat's split editor pane (including beside an active Mono)
    /// without creating extra top-level chat tabs.
    pub(super) fn open_local_file(&mut self, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(crate::i18n::t("docs.open_local_file").into()),
        });
        cx.spawn(async move |this, cx| match picker.await {
            Ok(Ok(Some(paths))) => {
                if paths.is_empty() {
                    return;
                }
                let _ = this.update_in(cx, |this, window, cx| {
                    this.open_local_paths(paths, window, cx);
                });
            }
            Ok(Ok(None)) => {}
            error => {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(crate::i18n::tf(
                        "error.open_file",
                        &[("error", &format!("{error:?}"))],
                    ));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Detaches tab `ix` from review pane `id` into a movable file pane while
    /// preserving any live dirty `FileEditor` entity. Does not push a new
    /// top-level title tab on its own; callers place it in a split or strip.
    pub(super) fn detach_review_tab_pane(
        &mut self,
        id: i64,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<i64> {
        let review = self.reviews.get(&id)?.clone();
        if review.read(cx).state.tabs.len() <= 1 {
            return self.take_review_pane(id, cx);
        }
        let detached = review.update(cx, |r, cx| r.take_tab(ix, cx))?;
        let owner = self.workspace.session_for_pane(id);
        let pane = self.workspace.next_pane_id();
        self.workspace.review_owners.insert(pane, owner);
        let git = self.git.clone();
        let new_review = cx.new(|cx| {
            let mut view = crate::review::ReviewPane::new_with_detached(git, detached, true, cx);
            view.pane_draggable = true;
            view
        });
        self.register_review(pane, new_review.clone(), cx);
        self.workspace
            .reviews
            .insert(pane, new_review.read(cx).state.clone());
        Some(pane)
    }

    /// Files dropped on a pane's edge. Telling them from folders reads the
    /// disk, which a network volume or an iCloud placeholder can hold up.
    pub(super) fn drop_files_at_edge(
        &mut self,
        target: i64,
        paths: Vec<std::path::PathBuf>,
        edge: Edge,
        cx: &mut Context<Self>,
    ) {
        let revision = self.navigation_revision;
        let project = self.workspace.project.clone();
        let cwd = self.working_copy().to_owned();
        let active = self.workspace.active;
        let tab = self.workspace.tab_of(target);
        let owner = self.workspace.session_for_pane(target);
        let mono = self.monos.as_ref().and_then(|m| m.read(cx).active.clone());
        let pane_mono = self.mono_pane_id(owner).map(str::to_owned);
        if target == super::mono_panes::MONO_VIEW {
            if mono.is_none() {
                return;
            }
        } else if tab.is_none() || tab != self.workspace.active_tab() || mono.is_some() {
            return;
        }
        let work = cx.background_executor().spawn(async move {
            let (files, _) = monocode_core::composer::split_folders(paths);
            files
        });
        cx.spawn(async move |this, cx| {
            let files = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // A slow probe must not reopen a closed pane or steal focus
                // from a newly selected project, worktree, tab or Mono.
                if this.navigation_revision != revision
                    || this.workspace.project != project
                    || this.working_copy() != cwd
                    || this.workspace.active != active
                    || this.workspace.tab_of(target) != tab
                    || this.workspace.session_for_pane(target) != owner
                    || this.mono_pane_id(owner) != pane_mono.as_deref()
                    || this.monos.as_ref().and_then(|m| m.read(cx).active.clone()) != mono
                    || this.app_view_open()
                    || this.settings.is_some()
                    || this.search_page()
                {
                    return;
                }
                this.open_files_split_at_edge(target, &files, edge, window, cx);
            });
        })
        .detach();
    }

    /// Opens local file(s) directly into a split pane on `edge` of `target`,
    /// reusing any already-open live editor (keeping dirty edits) and without
    /// creating extra persistent top-level chat tabs.
    pub(super) fn open_files_split_at_edge(
        &mut self,
        target: i64,
        paths: &[std::path::PathBuf],
        edge: Edge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let files: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if files.is_empty() {
            return;
        }
        let cwd = self.working_copy().to_owned();
        for path in &files {
            let recent = self.workspace.recent_files.entry(cwd.clone()).or_default();
            recent.retain(|old| old != path);
            recent.insert(0, path.clone());
            recent.truncate(30);
        }
        let target = if target == super::mono_panes::MONO_VIEW || self.mono_active(cx) {
            self.active_mono_pane_for_file(cx).unwrap_or(target)
        } else {
            target
        };
        if self.workspace.tab_of(target).is_none() {
            for path in files {
                self.open_path_in_app(&path, window, cx);
            }
            return;
        }

        let tabs: Vec<crate::review::ReviewTab> = files
            .iter()
            .map(|path| crate::review::ReviewTab::File {
                cwd: cwd.clone(),
                path: path.clone(),
            })
            .collect();

        // If the primary dropped file is already live in an existing pane, move
        // or focus that existing editor instead of creating a duplicate buffer.
        let existing = self.reviews.iter().find_map(|(&pane_id, review)| {
            let ix = review
                .read(cx)
                .state
                .tabs
                .iter()
                .position(|tab| tab.same_tab(&tabs[0]))?;
            Some((pane_id, ix))
        });

        let pane = if let Some((existing_id, ix)) = existing {
            if self.workspace.review_owners.contains_key(&existing_id) {
                if let Some(review) = self.reviews.get(&existing_id).cloned() {
                    review.update(cx, |r, cx| {
                        for tab in &tabs {
                            r.open(tab.clone(), cx);
                        }
                    });
                }
                existing_id
            } else {
                let Some(detached) = self.detach_review_tab_pane(existing_id, ix, cx) else {
                    return;
                };
                if let Some(review) = self.reviews.get(&detached).cloned() {
                    review.update(cx, |r, cx| {
                        for tab in tabs.iter().skip(1) {
                            r.open(tab.clone(), cx);
                        }
                    });
                }
                detached
            }
        } else {
            let pane = self.workspace.next_pane_id();
            let owner = self.workspace.session_for_pane(target);
            self.workspace.review_owners.insert(pane, owner);
            let state = crate::review::ReviewState {
                tabs,
                active: 0,
                ratio: 0.5,
                chat_hidden: true,
            };
            let review = self.make_review(pane, state.clone(), cx);
            self.workspace.reviews.insert(pane, state);
            review.update(cx, |r, cx| r.set_visible(true, cx));
            pane
        };

        // As for a clicked link: an editor docked beside a Mono answers to it.
        if self.workspace.mono_panes.contains_key(&target) {
            self.workspace.review_owners.insert(pane, target);
        }
        let before = self.active_leaves();
        self.workspace.place(pane, target, edge);
        self.begin_pane_motion(before, cx);
        self.review_focused = true;
        if let Some(review) = self.review_for(pane, cx) {
            review.update(cx, |r, cx| {
                r.set_visible(true, cx);
                r.focus_active(window, cx);
            });
        }
        if let Some(tab_key) = self.workspace.tab_of(pane) {
            self.remember_title_tab(TitleTab::Session(tab_key));
            self.reveal_active_tab(cx);
        }
        self.fit_sidebar(cx);
        self.persist(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{review::ReviewTab, shell::tests::window};
    use gpui::{EntityInputHandler, TestAppContext, VisualTestContext, WindowHandle, point};

    #[gpui::test]
    fn mono_file_link_opens_visible_editor_and_preserves_its_chat(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let folder =
            std::env::temp_dir().join(format!("monocode-mono-file-link-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("README.md").to_string_lossy().into_owned();
        std::fs::write(&path, "# Heading\nsecond line\nthird line\n").unwrap();
        window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let (mono, chat) = window
            .update(cx, |shell, _, cx| {
                assert!(shell.mono_active(cx));
                let mono = shell.active_title_tab(cx).unwrap();
                let chat = shell.mono_manager().read(cx).chat().unwrap();
                chat.read(cx).input.clone().update(cx, |input, cx| {
                    input.set_text("Keep my Mono draft".into(), cx)
                });
                (mono, chat)
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("mono-composer").is_some(),
            "the action starts in the visible Mono"
        );
        window
            .update(visual, |_, w, cx| {
                w.dispatch_action(
                    Box::new(crate::file_editor::OpenPath(format!("{path}:2:3"))),
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("review-tab-strip").is_some(),
            "the file pane is rendered"
        );
        let mono_rect = visual
            .debug_bounds("mono-composer")
            .expect("the Mono chat remains visible beside the file");
        let file_rect = visual.debug_bounds("review-tab-strip").unwrap();
        assert!(
            mono_rect.left() < file_rect.left(),
            "the Mono chat sits left of the split file pane"
        );
        let (mono_pane, pane, editor) = window
            .update(visual, |shell, w, cx| {
                assert!(!shell.mono_active(cx));
                let TitleTab::Mono { id: mono_id, .. } = &mono else {
                    panic!("expected a Mono tab");
                };
                let mono_pane = shell
                    .workspace
                    .mono_pane(mono_id)
                    .expect("the Mono joined the split beside the file");
                let pane = shell.workspace.active.unwrap();
                assert_ne!(pane, session);
                assert_eq!(shell.workspace.session_for_pane(pane), mono_pane);
                let tab = shell.workspace.tab_of(pane).unwrap();
                assert_eq!(shell.workspace.layout(tab).leaf_ids(), [mono_pane, pane]);
                assert!(shell.visible_tabs(cx).contains(&TitleTab::Session(tab)));
                assert!(shell.visible_tabs(cx).contains(&TitleTab::Session(session)));
                let review = shell.active_review(cx).unwrap();
                assert!(review.read(cx).state.chat_hidden);
                let editor = review
                    .read(cx)
                    .active_editor()
                    .expect("the file editor is mounted");
                assert_eq!(editor.read(cx).path, path);
                assert!(
                    editor.read(cx).focus_handle(cx).contains_focused(w, cx),
                    "focus is inside the visible editor"
                );
                assert_eq!(
                    editor.read(cx).input.read(cx).selection_range(),
                    12..12,
                    "line and column survive navigation"
                );
                editor.read(cx).input.clone().update(cx, |input, cx| {
                    input.replace_text_in_range(None, "unsaved", w, cx)
                });
                shell.open_mono_pane(mono_pane, w, cx);
                (mono_pane, pane, editor)
            })
            .unwrap();
        visual.run_until_parked();
        assert!(visual.debug_bounds("mono-composer").is_some());
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(shell.workspace.active, Some(mono_pane));
                let TitleTab::Mono { id: mono_id, .. } = &mono else {
                    panic!("expected a Mono tab");
                };
                let restored = shell.mono_manager().read(cx).open_chat(mono_id).unwrap();
                assert_eq!(
                    restored, chat,
                    "the original live Mono conversation is retained"
                );
                assert_eq!(
                    restored.read(cx).input.read(cx).content.as_ref(),
                    "Keep my Mono draft"
                );
                assert!(restored.read(cx).input.focus_handle(cx).is_focused(w));
                w.dispatch_action(Box::new(crate::file_editor::OpenPath(path.clone())), cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(shell.workspace.active, Some(pane));
                let reopened = shell
                    .active_review(cx)
                    .unwrap()
                    .read(cx)
                    .active_editor()
                    .unwrap();
                assert_eq!(
                    reopened, editor,
                    "reopening keeps the existing dirty editor"
                );
                assert!(reopened.read(cx).dirty);
                assert!(reopened.read(cx).focus_handle(cx).contains_focused(w, cx));
                shell.close_pane(pane, w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(shell.workspace.mono_panes.is_empty());
                assert!(shell.visible_tabs(cx).contains(&mono));
            })
            .unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[gpui::test]
    fn mono_docx_file_url_with_spaces_and_cjk_splits_beside_mono_without_active_session(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            crate::app_menu::bind(cx);
        });
        let (window, _, _) = window(cx);
        let root = std::env::temp_dir().join(format!(
            "monocode-mono-docx-no-session-{}",
            std::process::id()
        ));
        let nested = root.join("示例资料").join("测试目录（项目 分类）");
        std::fs::create_dir_all(&nested).unwrap();
        let docx_path = nested.join("样例文档.docx");
        std::fs::write(
            &docx_path,
            crate::file_editor::parity_tests::synthetic_sop_docx_bytes(),
        )
        .unwrap();
        let decoded_path = docx_path.to_string_lossy().into_owned();
        let file_url = format!("file://{}", decoded_path.replace(' ', "%20"));

        window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let mono = window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.dismiss_settings(w, cx));
                // Reproduce restore_scope_tab / select_project on a Mono tab:
                // Mono is active while workspace.active is None.
                shell.workspace.active = None;
                assert!(shell.mono_active(cx));
                shell.active_title_tab(cx).unwrap()
            })
            .unwrap();
        let TitleTab::Mono { id: mono_id, .. } = mono.clone() else {
            panic!("expected a Mono tab");
        };
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|opens| opens.borrow_mut().clear());
        window
            .update(visual, |_, w, cx| {
                w.dispatch_action(Box::new(crate::file_editor::OpenPath(file_url.clone())), cx);
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();

        let opens = crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|o| o.borrow().clone());
        assert!(
            opens.is_empty(),
            "clicking a local DOCX file:// link in Mono must not fall back to the default app: {opens:?}"
        );
        let mono_rect = visual
            .debug_bounds("mono-composer")
            .expect("Mono chat stays visible");
        let docx_rect = visual
            .debug_bounds("docx-editor")
            .expect("built-in DOCX editor renders beside Mono");
        assert!(mono_rect.left() < docx_rect.left());

        let file_pane = window
            .update(visual, |shell, _, cx| {
                let mono_pane = shell.workspace.mono_pane(&mono_id).unwrap();
                let pane = shell.workspace.active.unwrap();
                let tab = shell.workspace.tab_of(pane).unwrap();
                assert_eq!(shell.workspace.layout(tab).leaf_ids(), [mono_pane, pane]);
                let editor = shell
                    .active_review(cx)
                    .unwrap()
                    .read(cx)
                    .active_editor()
                    .unwrap();
                assert_eq!(editor.read(cx).path, decoded_path);
                pane
            })
            .unwrap();

        // Explicit OpenPathWithDefaultApp must still route to the system default app.
        window
            .update(visual, |_, w, cx| {
                w.dispatch_action(
                    Box::new(crate::file_editor::OpenPathWithDefaultApp(file_url.clone())),
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        let opens = crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|o| o.borrow().clone());
        assert_eq!(opens, vec![docx_path.clone()]);

        // Closing the split file pane restores the Mono back to its tab.
        window
            .update(visual, |shell, w, cx| shell.close_pane(file_pane, w, cx))
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(shell.workspace.mono_panes.is_empty());
                assert!(shell.mono_active(cx));
                assert!(shell.visible_tabs(cx).contains(&mono));
            })
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[gpui::test]
    fn a_file_outlives_its_mono_split_with_a_visible_tab_and_its_edits(cx: &mut TestAppContext) {
        file_outlives_its_mono_split(true, cx);
    }

    #[gpui::test]
    fn a_file_outlives_its_mono_split_in_a_project_without_chats(cx: &mut TestAppContext) {
        file_outlives_its_mono_split(false, cx);
    }

    fn file_outlives_its_mono_split(has_chat: bool, cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let root = std::env::temp_dir().join(format!(
            "monocode-mono-file-outlives-{has_chat}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("草稿 笔记.md").to_string_lossy().into_owned();
        std::fs::write(&path, "first line\n").unwrap();
        window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let open = |visual: &mut VisualTestContext| {
            window
                .update(visual, |shell, w, cx| shell.open_path_in_app(&path, w, cx))
                .unwrap();
            visual.run_until_parked();
        };
        let check = |visual: &mut VisualTestContext, owned_by_mono: bool| {
            window
                .update(visual, |shell, _, cx| {
                    let pane = shell.workspace.active.unwrap();
                    let owner = shell.workspace.session_for_pane(pane);
                    if owned_by_mono {
                        assert!(shell.workspace.mono_panes.contains_key(&owner));
                    } else {
                        assert!(shell.workspace.mono_panes.is_empty());
                        assert!(shell.session_summaries.contains_key(&owner));
                        assert_eq!(owner == session, has_chat);
                    }
                    let tab = shell.workspace.tab_of(pane).unwrap();
                    assert!(
                        shell.visible_tabs(cx).contains(&TitleTab::Session(tab)),
                        "the file keeps a tab to reach it by"
                    );
                    let editor = shell
                        .active_review(cx)
                        .unwrap()
                        .read(cx)
                        .active_editor()
                        .unwrap();
                    (pane, owner, editor)
                })
                .unwrap()
        };

        open(visual);
        let (pane, _, editor) = check(visual, true);
        window
            .update(visual, |_, w, cx| {
                editor.read(cx).input.clone().update(cx, |input, cx| {
                    input.replace_text_in_range(None, "未保存", w, cx)
                });
            })
            .unwrap();
        visual.run_until_parked();

        // Closing the file and opening it again moves the live editor beside a
        // new Mono pane, which has to become its owner.
        window
            .update(visual, |shell, w, cx| shell.close_pane(pane, w, cx))
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| assert!(shell.mono_active(cx)))
            .unwrap();
        open(visual);
        let (_, mono_pane, reopened) = check(visual, true);
        assert_eq!(reopened, editor);

        // Closing the chat side leaves the file alone in the tab.
        window
            .update(visual, |shell, w, cx| {
                if !has_chat {
                    shell.order.retain(|id| *id != session);
                }
                shell.close_pane(mono_pane, w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        visual.run_until_parked();
        let (_, _, survivor) = check(visual, false);
        assert_eq!(survivor, editor);
        survivor.read_with(visual, |editor, cx| {
            assert!(editor.dirty);
            assert!(editor.input.read(cx).content.contains("未保存"));
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[gpui::test]
    fn mono_open_local_paths_and_unfocused_open_path_open_docx_beside_mono(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            crate::app_menu::bind(cx);
        });
        let (window, _, _) = window(cx);
        let root = std::env::temp_dir().join(format!(
            "monocode-mono-local-unfocused-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let first_docx = root.join("样例一 提纲.docx");
        let second_docx = root.join("样例二 说明.docx");
        let pdf_file = root.join("参考资料.pdf");
        let bytes = crate::file_editor::parity_tests::synthetic_sop_docx_bytes();
        std::fs::write(&first_docx, &bytes).unwrap();
        std::fs::write(&second_docx, &bytes).unwrap();
        std::fs::write(&pdf_file, b"%PDF-1.4\n").unwrap();
        let first_url = format!(
            "file://{}",
            first_docx.to_string_lossy().replace(' ', "%20")
        );

        window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let mono_id = window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.dismiss_settings(w, cx));
                shell.workspace.active = None;
                let TitleTab::Mono { id, .. } = shell.active_title_tab(cx).unwrap() else {
                    panic!("expected Mono tab");
                };
                id
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        // 1) Unfocused window dispatches OpenPath -> app_menu global handler must
        //    route editable DOCX into Shell side-by-side instead of default app.
        crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|opens| opens.borrow_mut().clear());
        window
            .update(visual, |_, w, cx| {
                w.blur(cx);
                assert!(w.focused(cx).is_none());
                w.dispatch_action(Box::new(crate::file_editor::OpenPath(first_url)), cx);
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();

        assert!(
            crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|o| o.borrow().is_empty()),
            "unfocused editable OpenPath must route into Shell instead of the system app"
        );
        assert!(visual.debug_bounds("mono-composer").is_some());
        assert!(visual.debug_bounds("docx-editor").is_some());

        // 2) File -> Open File... / Cmd+Shift+O (`open_local_paths`) in Mono opens
        //    the second DOCX into the same right-hand split file pane beside Mono.
        window
            .update(visual, |shell, w, cx| {
                shell.open_local_paths(vec![second_docx.clone()], w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();

        window
            .update(visual, |shell, _, cx| {
                let mono_pane = shell.workspace.mono_pane(&mono_id).unwrap();
                let pane = shell.workspace.active.unwrap();
                let tab = shell.workspace.tab_of(pane).unwrap();
                assert_eq!(shell.workspace.layout(tab).leaf_ids(), [mono_pane, pane]);
                let review = shell.active_review(cx).unwrap();
                assert_eq!(review.read(cx).state.tabs.len(), 2);
                let editor = review.read(cx).active_editor().unwrap();
                assert_eq!(editor.read(cx).path, second_docx.to_string_lossy());
            })
            .unwrap();

        // 3) Non-editable formats (e.g. PDF) still route to the system default app.
        window
            .update(visual, |_, w, cx| {
                w.dispatch_action(
                    Box::new(crate::file_editor::OpenPath(
                        pdf_file.to_string_lossy().into_owned(),
                    )),
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|o| o.borrow().clone()),
            vec![pdf_file]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    const LINK: &str = "markdown-inline-link";
    const SAVE: &str = if cfg!(target_os = "macos") {
        "cmd-s"
    } else {
        "ctrl-s"
    };

    /// Lets clicks, loads and saves finish, then draws the frame they led to.
    fn settle(visual: &mut VisualTestContext) {
        for _ in 0..2 {
            visual.run_until_parked();
            visual.refresh().unwrap();
        }
    }
    fn at(visual: &mut VisualTestContext, selector: &'static str) -> Point<Pixels> {
        let bounds = visual.debug_bounds(selector).expect(selector);
        point(
            bounds.left() + px(20.).min(bounds.size.width / 2.),
            bounds.center().y,
        )
    }
    /// One press and release, as the platform reports click `click_count`.
    fn press(
        visual: &mut VisualTestContext,
        position: Point<Pixels>,
        button: MouseButton,
        click_count: usize,
    ) {
        visual.simulate_event(gpui::MouseDownEvent {
            position,
            button,
            click_count,
            first_mouse: false,
            modifiers: gpui::Modifiers::default(),
        });
        visual.simulate_event(gpui::MouseUpEvent {
            position,
            button,
            click_count,
            modifiers: gpui::Modifiers::default(),
        });
    }
    fn click_link(visual: &mut VisualTestContext) {
        let link = at(visual, LINK);
        press(visual, link, MouseButton::Left, 1);
        settle(visual);
    }
    fn double_click(visual: &mut VisualTestContext, position: Point<Pixels>) {
        press(visual, position, MouseButton::Left, 1);
        settle(visual);
        press(visual, position, MouseButton::Left, 2);
        settle(visual);
    }
    fn type_in_body(visual: &mut VisualTestContext, text: &str) {
        type_in(visual, "docx-slot-0", text);
    }
    fn type_in(visual: &mut VisualTestContext, slot: &'static str, text: &str) {
        let body = visual.debug_bounds(slot).expect(slot);
        press(visual, body.center(), MouseButton::Left, 1);
        visual.run_until_parked();
        visual.simulate_input(text);
        settle(visual);
    }
    fn default_app_opens() -> Vec<std::path::PathBuf> {
        crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|opens| opens.borrow().clone())
    }
    fn body_on_disk(path: &std::path::Path) -> String {
        let monocode_core::files::document::Document::Docx(doc) =
            monocode_core::files::document::read_document(path).unwrap()
        else {
            panic!("the file must stay a valid DOCX");
        };
        doc.original_slot_texts().join("\n")
    }
    fn editor_in(
        window: WindowHandle<Shell>,
        visual: &mut VisualTestContext,
    ) -> Entity<crate::file_editor::FileEditor> {
        window
            .update(visual, |shell, _, cx| {
                // The second click of a double-click can focus the chat beside it.
                let active = shell.workspace.active.unwrap();
                let tab = shell.workspace.tab_of(active).unwrap();
                std::iter::once(active)
                    .chain(shell.workspace.layout(tab).leaf_ids())
                    .find_map(|pane| shell.reviews.get(&pane)?.read(cx).active_editor())
                    .expect("an open file")
            })
            .unwrap()
    }

    struct MonoDocx {
        window: WindowHandle<Shell>,
        session: i64,
        mono: TitleTab,
        mono_id: String,
        chat: Entity<crate::conversation::Conversation>,
        root: std::path::PathBuf,
        path: std::path::PathBuf,
    }
    /// A Mono whose reply links a DOCX by an escaped `file://` URL, in a window
    /// with no active chat and no keyboard focus.
    fn mono_with_docx_link(tag: &str, cx: &mut TestAppContext) -> MonoDocx {
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            crate::input::bind(cx);
            crate::file_editor::bind(cx);
            crate::app_menu::bind(cx);
        });
        let (window, _, session) = window(cx);
        let root = std::env::temp_dir().join(format!("monocode-mono-{tag}-{}", std::process::id()));
        let nested = root.join("示例资料").join("テスト（項目 分類）");
        std::fs::create_dir_all(&nested).unwrap();
        let path = nested.join("サンプル 文書.docx");
        std::fs::write(
            &path,
            crate::file_editor::parity_tests::synthetic_sop_docx_bytes(),
        )
        .unwrap();
        let url = format!("file://{}", path.to_string_lossy().replace(' ', "%20"));
        window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let (mono, mono_id, chat) = window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.dismiss_settings(w, cx));
                let mono = shell.active_title_tab(cx).unwrap();
                let TitleTab::Mono { id: mono_id, .. } = mono.clone() else {
                    panic!("expected Mono tab");
                };
                let chat = shell.mono_manager().read(cx).chat().unwrap();
                chat.update(cx, |c, cx| {
                    c.summary.has_messages = true;
                    c.input
                        .update(cx, |input, cx| input.set_text("保留我的草稿".into(), cx));
                    c.transcript.update(cx, |t, cx| {
                        t.patch(
                            0,
                            vec![monocode_core::transcript::Row {
                                role: "assistant".into(),
                                text: format!("[サンプル 文書.docx]({url})"),
                                first: true,
                                sent_at: None,
                            }],
                            cx,
                        );
                    });
                });
                shell.workspace.active = None;
                w.blur(cx);
                (mono, mono_id, chat)
            })
            .unwrap();
        crate::file_editor::TEST_DEFAULT_APP_OPENS.with(|opens| opens.borrow_mut().clear());
        MonoDocx {
            window,
            session,
            mono,
            mono_id,
            chat,
            root,
            path,
        }
    }
    impl MonoDocx {
        /// The Mono and the DOCX share a tab, each drawn once, in this order.
        fn check_split(&self, visual: &mut VisualTestContext, file_first: bool) -> (i64, i64) {
            let mono = visual.debug_bounds("mono-composer").expect("Mono chat");
            let docx = visual.debug_bounds("docx-editor").expect("DOCX body");
            assert_eq!(docx.left() < mono.left(), file_first);
            assert!(docx.size.width > px(200.) && docx.size.height > px(200.));
            let panes = self
                .window
                .update(visual, |shell, _, cx| {
                    let mono_pane = shell.workspace.mono_pane(&self.mono_id).unwrap();
                    let tab = shell.workspace.tab_of(mono_pane).unwrap();
                    assert_eq!(
                        shell
                            .workspace
                            .active
                            .and_then(|id| shell.workspace.tab_of(id)),
                        Some(tab)
                    );
                    let mut panes = shell.workspace.layout(tab).leaf_ids();
                    if file_first {
                        panes.reverse();
                    }
                    let [first, file_pane] = panes[..] else {
                        panic!("expected two panes, got {panes:?}");
                    };
                    assert_eq!(first, mono_pane);
                    let review = shell.reviews[&file_pane].clone();
                    assert_eq!(review.read(cx).state.tabs.len(), 1);
                    let editor = review.read(cx).active_editor().unwrap();
                    assert_eq!(editor.read(cx).path, self.path.to_string_lossy());
                    (mono_pane, file_pane)
                })
                .unwrap();
            // The split has a plate of its own in the title strip.
            let plate = self.tab_bounds(visual, "title-tab");
            assert!(plate.size.width > px(40.));
            panes
        }
        fn tab_bounds(&self, visual: &mut VisualTestContext, part: &str) -> Bounds<Pixels> {
            let tab = self
                .window
                .update(visual, |shell, _, _| {
                    let pane = shell.workspace.mono_pane(&self.mono_id).unwrap();
                    shell.workspace.tab_of(pane).unwrap()
                })
                .unwrap();
            let name: &'static str = Box::leak(format!("{part}-{tab}").into_boxed_str());
            visual.debug_bounds(name).expect(name)
        }
    }

    #[gpui::test]
    fn external_docx_refresh_keeps_the_split_and_chat_focus(cx: &mut TestAppContext) {
        use gpui::Focusable;
        use monocode_core::files::document::{self, Document};
        let t = mono_with_docx_link("docx-chat-focus", cx);
        let visual = &mut VisualTestContext::from_window(t.window.into(), cx);
        settle(visual);
        click_link(visual);
        let panes = t.check_split(visual, false);
        let editor = editor_in(t.window, visual);
        let composer = t.chat.read_with(visual, |chat, _| chat.input.clone());
        visual.update(|w, cx| w.focus(&composer.focus_handle(cx), cx));
        settle(visual);
        let Document::Docx(original) = document::read_document(&t.path).unwrap() else {
            panic!()
        };
        let mut texts = original.original_slot_texts();
        texts[0] = "タイトルの外部変更".to_string();
        document::save_docx_document(&t.path, &original, &texts).unwrap();
        visual
            .executor()
            .advance_clock(std::time::Duration::from_secs(3));
        settle(visual);
        assert_eq!(t.check_split(visual, false), panes);
        assert_eq!(editor_in(t.window, visual), editor);
        visual.update(|w, cx| {
            assert!(composer.focus_handle(cx).is_focused(w));
            assert_eq!(composer.read(cx).content.as_ref(), "保留我的草稿");
            assert_eq!(editor.read(cx).docx_texts_for_test(cx), texts);
            assert!(!editor.read(cx).dirty && editor.read(cx).error.is_none());
        });
        // Editing and saving another slot must retain the new title.
        type_in(visual, "docx-slot-2", "追記");
        visual.simulate_keystrokes(SAVE);
        settle(visual);
        let body = body_on_disk(&t.path);
        assert!(body.contains("タイトルの外部変更") && body.contains("追記"));
        std::fs::remove_dir_all(t.root).unwrap();
    }

    #[gpui::test]
    fn mono_docx_link_click_edits_saves_and_reopens_beside_the_chat(cx: &mut TestAppContext) {
        let t = mono_with_docx_link("docx-click", cx);
        let window = t.window;
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        settle(visual);

        // A click on the rendered link opens the document right of the chat.
        click_link(visual);
        let (mono_pane, file_pane) = t.check_split(visual, false);

        // Typing, ⌘S, and typing more before the save has finished.
        type_in_body(visual, "修订");
        let editor = editor_in(window, visual);
        editor.read_with(visual, |e, _| assert!(e.dirty));
        visual.update(|w, cx| {
            w.dispatch_keystroke(gpui::Keystroke::parse(SAVE).unwrap(), cx);
            assert!(editor.read(cx).saving, "the shortcut starts a save");
            for key in ["追", "記"] {
                w.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
            }
        });
        settle(visual);
        assert!(body_on_disk(&t.path).contains("修订"));
        assert!(!body_on_disk(&t.path).contains("追記"));
        editor.read_with(visual, |e, _| {
            assert!(e.error.is_none());
            assert!(e.dirty, "text typed during the save is still unsaved");
        });
        visual.simulate_keystrokes(SAVE);
        settle(visual);
        assert!(body_on_disk(&t.path).contains("修订追記"));
        editor.read_with(visual, |e, _| assert!(!e.dirty && e.error.is_none()));

        // A click further down the document types there, not in its first line.
        type_in(visual, "docx-slot-2", "第三段");
        visual.simulate_keystrokes(SAVE);
        settle(visual);
        let body = body_on_disk(&t.path);
        let slots: Vec<_> = body.split('\n').collect();
        assert!(slots[2].contains("第三段"), "{slots:?}");
        assert!(slots[0].contains("修订追記") && !slots[0].contains("第三段"));

        // A second click finds the open document.
        click_link(visual);
        assert_eq!(t.check_split(visual, false), (mono_pane, file_pane));
        assert_eq!(editor_in(window, visual), editor);

        // Another tab and back keeps the draft and the split.
        window
            .update(visual, |shell, w, cx| {
                shell.open(t.session, w, cx);
                assert_eq!(shell.workspace.active, Some(t.session));
            })
            .unwrap();
        settle(visual);
        assert!(visual.debug_bounds("docx-editor").is_none());
        let plate = t.tab_bounds(visual, "title-tab").center();
        press(visual, plate, MouseButton::Left, 1);
        settle(visual);
        assert_eq!(t.check_split(visual, false), (mono_pane, file_pane));
        assert_eq!(editor_in(window, visual), editor);
        // The caret is back in the paragraph it left.
        visual.simulate_input("続き");
        visual.simulate_keystrokes(SAVE);
        settle(visual);
        let body = body_on_disk(&t.path);
        assert!(body.split('\n').nth(2).unwrap().contains("第三段続き"));
        t.chat.read_with(visual, |chat, cx| {
            assert_eq!(chat.input.read(cx).content.as_ref(), "保留我的草稿");
        });

        // Closing the document's own tab drops its editor. The next click reads
        // the saved file from disk.
        let review = window
            .update(visual, |shell, _, _| shell.reviews[&file_pane].clone())
            .unwrap();
        review.update(visual, |review, cx| review.close_active(cx));
        settle(visual);
        assert!(visual.debug_bounds("docx-editor").is_none());
        window
            .update(visual, |shell, _, cx| {
                assert!(shell.workspace.mono_panes.is_empty());
                assert!(shell.mono_active(cx));
                assert!(shell.visible_tabs(cx).contains(&t.mono));
            })
            .unwrap();
        click_link(visual);
        t.check_split(visual, false);
        let reopened = editor_in(window, visual);
        assert_ne!(reopened, editor);
        type_in_body(visual, "再");
        visual.simulate_keystrokes(SAVE);
        settle(visual);
        let body = body_on_disk(&t.path);
        assert!(body.contains('再') && body.replace('再', "").contains("修订追記"));

        assert!(default_app_opens().is_empty(), "{:?}", default_app_opens());
        std::fs::remove_dir_all(&t.root).unwrap();
    }

    #[gpui::test]
    fn mono_docx_link_double_click_stays_in_app_and_keeps_unsaved_edits(cx: &mut TestAppContext) {
        let t = mono_with_docx_link("docx-double-click", cx);
        let window = t.window;
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        settle(visual);

        // On a Mono that fills the tab: the first click splits it.
        let link = at(visual, LINK);
        double_click(visual, link);
        let panes = t.check_split(visual, false);
        assert!(default_app_opens().is_empty(), "{:?}", default_app_opens());

        // With unsaved edits already beside it.
        type_in_body(visual, "未保存");
        let editor = editor_in(window, visual);
        let link = at(visual, LINK);
        double_click(visual, link);
        assert_eq!(t.check_split(visual, false), panes);
        assert_eq!(editor_in(window, visual), editor);
        editor.read_with(visual, |e, _| assert!(e.dirty));
        assert!(!body_on_disk(&t.path).contains("未保存"));
        assert!(default_app_opens().is_empty(), "{:?}", default_app_opens());

        // The link menu is the one way out to the default app.
        let link = at(visual, LINK);
        press(visual, link, MouseButton::Right, 1);
        settle(visual);
        let item = at(visual, "menu-action-open-default");
        press(visual, item, MouseButton::Left, 1);
        settle(visual);
        assert_eq!(default_app_opens(), [t.path.clone()]);
        assert_eq!(t.check_split(visual, false), panes);

        // Closing the split from the title strip and clicking the link again
        // brings the same editor back.
        let close = t.tab_bounds(visual, "close-title-tab").center();
        press(visual, close, MouseButton::Left, 1);
        settle(visual);
        assert!(visual.debug_bounds("docx-editor").is_none());
        window
            .update(visual, |shell, w, cx| shell.open_title_tab(&t.mono, w, cx))
            .unwrap();
        settle(visual);
        click_link(visual);
        t.check_split(visual, false);
        assert_eq!(editor_in(window, visual), editor);

        // The edits are still there to save.
        type_in_body(visual, "済");
        visual.simulate_keystrokes(SAVE);
        settle(visual);
        let body = body_on_disk(&t.path);
        assert!(body.contains('済') && body.replace('済', "").contains("未保存"));
        std::fs::remove_dir_all(&t.root).unwrap();
    }

    #[gpui::test]
    fn a_docx_dropped_on_a_mono_edge_splits_there_and_outlives_the_chat(cx: &mut TestAppContext) {
        let t = mono_with_docx_link("docx-drop", cx);
        let window = t.window;
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        settle(visual);

        let chat = visual.debug_bounds("mono-chat").expect("Mono chat");
        let position = point(chat.left() + px(12.), chat.center().y);
        visual.simulate_event(gpui::FileDropEvent::Entered {
            position,
            paths: gpui::ExternalPaths(vec![t.path.clone()].into()),
        });
        visual.refresh().unwrap();
        visual.simulate_event(gpui::FileDropEvent::Pending { position });
        visual.simulate_event(gpui::FileDropEvent::Submit { position });
        settle(visual);
        let (mono_pane, file_pane) = t.check_split(visual, true);
        t.chat.read_with(visual, |chat, _| {
            assert!(chat.test_attachments().is_empty());
        });

        // Closing the Mono leaves the document and its unsaved edits in view.
        type_in_body(visual, "未保存");
        let editor = editor_in(window, visual);
        window
            .update(visual, |shell, w, cx| shell.close_pane(mono_pane, w, cx))
            .unwrap();
        settle(visual);
        assert!(visual.debug_bounds("mono-composer").is_none());
        assert!(visual.debug_bounds("docx-editor").is_some());
        assert_eq!(editor_in(window, visual), editor);
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.active, Some(file_pane));
                let tab = shell.workspace.tab_of(file_pane).unwrap();
                assert!(shell.visible_tabs(cx).contains(&TitleTab::Session(tab)));
            })
            .unwrap();
        visual.simulate_keystrokes(SAVE);
        settle(visual);
        assert!(body_on_disk(&t.path).contains("未保存"));
        assert!(default_app_opens().is_empty(), "{:?}", default_app_opens());
        std::fs::remove_dir_all(&t.root).unwrap();
    }

    #[gpui::test]
    fn a_pending_docx_attachment_opens_in_app_and_other_files_keep_their_double_click(
        cx: &mut TestAppContext,
    ) {
        let t = mono_with_docx_link("docx-attachment", cx);
        let window = t.window;
        let pdf = t.root.join("手册 示例.pdf");
        std::fs::write(&pdf, b"%PDF-1.4\n").unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        t.chat.update(visual, |chat, cx| {
            chat.quick_attach(vec![t.path.clone(), pdf.clone()], cx)
        });
        settle(visual);
        t.chat.read_with(visual, |chat, _| {
            assert_eq!(chat.test_attachments(), [t.path.clone(), pdf.clone()]);
        });

        // The first click splits the chat, which moves the PDF under the pointer
        // before the second one.
        let chip = at(visual, "composer-attachment-0");
        double_click(visual, chip);
        t.check_split(visual, false);
        assert!(default_app_opens().is_empty(), "{:?}", default_app_opens());

        let chip = at(visual, "composer-attachment-1");
        double_click(visual, chip);
        assert_eq!(default_app_opens(), [pdf]);
        t.check_split(visual, false);
        std::fs::remove_dir_all(&t.root).unwrap();
    }

    #[gpui::test]
    fn a_docx_with_unsaved_edits_elsewhere_moves_beside_the_mono_that_links_it(
        cx: &mut TestAppContext,
    ) {
        let t = mono_with_docx_link("docx-elsewhere", cx);
        let window = t.window;
        let notes = t.root.join("ノート.md").to_string_lossy().into_owned();
        std::fs::write(&notes, "first line\n").unwrap();
        let docx = t.path.to_string_lossy().into_owned();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        settle(visual);

        // Unsaved edits beside a regular chat, and another file beside the Mono.
        window
            .update(visual, |shell, w, cx| {
                shell.open(t.session, w, cx);
                shell.open_path_in_app(&docx, w, cx);
            })
            .unwrap();
        settle(visual);
        type_in_body(visual, "未保存");
        let editor = editor_in(window, visual);
        editor.read_with(visual, |e, _| assert!(e.dirty));
        window
            .update(visual, |shell, w, cx| {
                shell.open_title_tab(&t.mono, w, cx);
                shell.open_path_in_app(&notes, w, cx);
            })
            .unwrap();
        settle(visual);
        click_link(visual);
        assert_eq!(editor_in(window, visual), editor);
        editor.read_with(visual, |e, _| assert!(e.dirty));
        window
            .update(visual, |shell, _, cx| {
                let editors = shell
                    .reviews
                    .values()
                    .flat_map(|review| review.read(cx).state.tabs.clone())
                    .filter(|tab| matches!(tab, ReviewTab::File { path, .. } if *path == docx))
                    .count();
                assert_eq!(editors, 1, "one editor holds the document");
            })
            .unwrap();
        assert!(visual.debug_bounds("mono-composer").is_some());
        assert!(default_app_opens().is_empty(), "{:?}", default_app_opens());
        std::fs::remove_dir_all(&t.root).unwrap();
    }

    #[gpui::test]
    fn a_docx_opens_in_app_in_a_project_without_any_chat(cx: &mut TestAppContext) {
        let t = mono_with_docx_link("docx-no-chat", cx);
        let window = t.window;
        let docx = t.path.to_string_lossy().into_owned();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |shell, w, cx| {
                shell.order.clear();
                shell.mono_manager().update(cx, |monos, cx| monos.close(cx));
                assert!(!shell.mono_active(cx) && shell.workspace.active.is_none());
                shell.open_path_in_app(&docx, w, cx);
            })
            .unwrap();
        settle(visual);
        assert!(visual.debug_bounds("docx-editor").is_some());
        let editor = editor_in(window, visual);
        editor.read_with(visual, |e, _| assert_eq!(e.path, docx));
        assert!(default_app_opens().is_empty(), "{:?}", default_app_opens());
        std::fs::remove_dir_all(&t.root).unwrap();
    }

    #[gpui::test]
    fn file_word_wrap_is_shared_and_persisted_across_restart(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let folder =
            std::env::temp_dir().join(format!("monocode-wrap-prefs-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for file in ["one.txt", "two.txt"] {
            std::fs::write(folder.join(file), "a long line ".repeat(50)).unwrap();
        }
        window
            .update(cx, |shell, w, cx| {
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: folder.join("one.txt").to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |_, w, cx| {
                w.dispatch_action(Box::new(crate::file_editor::ToggleWordWrap), cx)
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert!(!shell.workspace.preferences.file_word_wrap);
                assert!(
                    !shell.reviews[&session]
                        .read(cx)
                        .active_editor()
                        .unwrap()
                        .read(cx)
                        .input
                        .read(cx)
                        .word_wrap()
                );
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: folder.join("two.txt").to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        let (store, summaries, saved, project) = window
            .update(visual, |shell, _, cx| {
                assert!(
                    !shell.reviews[&session]
                        .read(cx)
                        .active_editor()
                        .unwrap()
                        .read(cx)
                        .input
                        .read(cx)
                        .word_wrap(),
                    "new files inherit the setting"
                );
                let store = locked(&shell.store).unwrap();
                let saved = store.ui_state().unwrap();
                let persisted: Workspace = serde_json::from_str(saved.as_ref().unwrap()).unwrap();
                assert!(!persisted.preferences.file_word_wrap);
                (
                    shell.store.clone(),
                    store.sessions().unwrap(),
                    saved,
                    shell.workspace.project.clone(),
                )
            })
            .unwrap();
        let restored = visual.update(|_, cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Shell::new(store, summaries, project, saved, cx))
            })
            .unwrap()
        });
        visual.run_until_parked();
        visual.refresh().unwrap();
        restored
            .update(visual, |shell, _, cx| {
                assert!(!shell.workspace.preferences.file_word_wrap);
                let editor = shell.reviews[&session].read(cx).active_editor().unwrap();
                assert!(
                    !editor.read(cx).input.read(cx).word_wrap(),
                    "restart restores the setting"
                );
            })
            .unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[gpui::test]
    fn numbered_shortcuts_return_from_file_only_tabs_to_sessions(cx: &mut TestAppContext) {
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        // File-only tabs can retain a hidden chat or be detached from it.
        for detached in [false, true] {
            let (window, first, session) = window(cx);
            let file = window
                .update(cx, |shell, w, cx| {
                    shell.sessions[&first]
                        .update(cx, |s, _| s.summary.cwd = shell.workspace.project.clone());
                    // Both numbered destinations must survive switching, rather
                    // than sharing the project's single temporary session slot.
                    shell.workspace.keep_tab(session);
                    shell.open(first, w, cx);
                    shell.workspace.keep_tab(first);
                    shell.open_review(
                        ReviewTab::File {
                            cwd: shell.workspace.project.clone(),
                            path: "/missing/shortcut-test.txt".into(),
                        },
                        w,
                        cx,
                    );
                    shell.open_review(
                        ReviewTab::Changes {
                            cwd: shell.workspace.project.clone(),
                            path: None,
                            staged: None,
                        },
                        w,
                        cx,
                    );
                    let file = if detached {
                        let file = shell.independent_file_pane(first, cx).unwrap();
                        shell.workspace.close(first);
                        shell.reorder_title_tab(&TitleTab::Session(file), 0, cx);
                        file
                    } else {
                        shell.reviews[&first].update(cx, |r, cx| {
                            r.state.chat_hidden = true;
                            cx.emit(crate::review::ReviewEvent::Changed);
                        });
                        first
                    };
                    shell.open(session, w, cx);
                    assert_eq!(
                        shell.visible_tabs(cx),
                        [TitleTab::Session(file), TitleTab::Session(session)]
                    );
                    file
                })
                .unwrap();
            let visual = &mut VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            for (nested_tab, restored) in [(1, false), (0, false), (1, true)] {
                if restored {
                    window
                        .update(visual, |shell, _, _| {
                            // A restored tab has saved state before its pane is mounted.
                            shell.reviews.remove(&file);
                            shell.workspace.reviews.get_mut(&file).unwrap().active = nested_tab;
                        })
                        .unwrap();
                }
                visual.simulate_keystrokes(&format!("{modifier}-1"));
                visual.run_until_parked();
                window
                    .update(visual, |shell, _, _| {
                        assert_eq!(shell.workspace.active, Some(file));
                    })
                    .unwrap();
                if nested_tab == 0 {
                    let tab = visual.debug_bounds("file-tab-0").unwrap();
                    visual.simulate_click(tab.center(), Default::default());
                    visual.run_until_parked();
                }
                visual.simulate_keystrokes(&format!("{modifier}-2"));
                visual.run_until_parked();
                window
                    .update(visual, |shell, w, cx| {
                        assert_eq!(
                            shell.workspace.active,
                            Some(session),
                            "Cmd+2 returns from nested tab {nested_tab} (detached={detached}, restored={restored})"
                        );
                        assert!(
                            shell.sessions[&session]
                                .read(cx)
                                .input
                                .focus_handle(cx)
                                .is_focused(w)
                        );
                    })
                    .unwrap();
            }
        }
    }

    #[gpui::test]
    fn session_pane_grip_detaches_and_redocks_preserving_chat_and_dirty_files(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, _, session) = window(cx);
        let path = std::env::temp_dir().join(format!(
            "monocode-chat-pane-drag-{}.txt",
            std::process::id()
        ));
        std::fs::write(&path, "original\n").unwrap();
        let (chat, review) = window
            .update(cx, |shell, w, cx| {
                let chat = shell.sessions[&session].clone();
                chat.read(cx).input.clone().update(cx, |input, cx| {
                    input.set_text("Keep this draft".into(), cx);
                });
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: path.to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
                (chat, shell.reviews[&session].clone())
            })
            .unwrap();
        cx.run_until_parked();
        let editor = window
            .update(cx, |_, w, cx| {
                let editor = review.read(cx).active_editor().unwrap();
                editor.read(cx).input.clone().update(cx, |input, cx| {
                    input.replace_text_in_range(None, "unsaved ", w, cx);
                });
                editor
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let grip_selector = Box::leak(format!("drag-session-pane-{session}").into_boxed_str());
        let grip = visual.debug_bounds(grip_selector).unwrap().center();

        // Clicks, tiny moves, self drops, outside drops and Escape do not
        // split the attached file from its session.
        for end in [
            grip,
            grip + point(px(2.), px(0.)),
            grip + point(px(30.), px(0.)),
            point(px(6.), px(100.)),
        ] {
            visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
            visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
            visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        }
        let strip = visual
            .debug_bounds(Box::leak(format!("title-tab-{session}").into_boxed_str()))
            .unwrap();
        let before = point(strip.left() + px(8.), strip.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(before, MouseButton::Left, Default::default());
        visual.simulate_keystrokes("escape");
        visual.simulate_mouse_up(before, MouseButton::Left, Default::default());
        window
            .update(visual, |shell, _, _| {
                assert!(shell.workspace.review_owners.is_empty());
                assert_eq!(shell.reviews[&session], review);
                assert!(shell.pane_drag.is_none());
            })
            .unwrap();

        // Pulling the chat onto the title strip leaves the file in its tab.
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(before, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(before, MouseButton::Left, Default::default());
        visual.run_until_parked();
        let file = window
            .update(visual, |shell, w, cx| {
                let file = *shell.workspace.review_owners.keys().next().unwrap();
                assert_eq!(
                    shell.visible_tabs(cx),
                    [TitleTab::Session(session), TitleTab::Session(file)]
                );
                assert_eq!(shell.workspace.active, Some(session));
                assert!(!shell.reviews.contains_key(&session));
                assert_eq!(shell.reviews[&file], review);
                shell.open(file, w, cx);
                file
            })
            .unwrap();
        visual.run_until_parked();

        // Redock the session next to the file, then reorder it with its grip.
        let tab = visual
            .debug_bounds(Box::leak(format!("title-tab-{session}").into_boxed_str()))
            .unwrap()
            .center();
        let bounds = window
            .update(visual, |shell, _, _| shell.pane_bounds.get().unwrap())
            .unwrap();
        let right = point(bounds.right() - px(12.), bounds.center().y);
        visual.simulate_mouse_down(tab, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(right, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(right, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.workspace.layout(file).leaf_ids(), [file, session]);
            })
            .unwrap();
        let grip = visual.debug_bounds(grip_selector).unwrap().center();
        let left = point(bounds.left() + px(12.), bounds.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(left, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(left, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.layout(file).leaf_ids(), [session, file]);
                assert_eq!(shell.workspace.active, Some(session));
                assert_eq!(shell.sessions[&session], chat);
                assert_eq!(
                    chat.read(cx).input.read(cx).content.as_ref(),
                    "Keep this draft"
                );
                assert_eq!(shell.reviews[&file], review);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let sessions: Vec<_> = shell
                    .sessions
                    .iter()
                    .map(|(id, s)| (*id, s.read(cx).summary.cwd.clone()))
                    .collect();
                let restored =
                    Workspace::restore(Some(&saved), &sessions, &shell.workspace.project);
                assert_eq!(restored.layout(file), shell.workspace.layout(file));
                assert_eq!(restored.active, Some(session));
                assert_eq!(restored.review_owners, shell.workspace.review_owners);
            })
            .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[gpui::test]
    fn session_pane_grip_places_chat_on_each_edge_of_its_attached_file(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let (window, _, session) = window(cx);
            window
                .update(cx, |shell, w, cx| {
                    shell.open_review(
                        ReviewTab::File {
                            cwd: shell.workspace.project.clone(),
                            path: "/tmp/chat-pane-edge.rs".into(),
                        },
                        w,
                        cx,
                    );
                })
                .unwrap();
            let visual = &mut VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            let grip = visual
                .debug_bounds(Box::leak(
                    format!("drag-session-pane-{session}").into_boxed_str(),
                ))
                .unwrap()
                .center();
            let file_bounds = visual.debug_bounds("review-frame").unwrap();
            let end = match edge {
                Edge::Left => point(file_bounds.left() + px(12.), file_bounds.center().y),
                Edge::Right => point(file_bounds.right() - px(12.), file_bounds.center().y),
                Edge::Top => point(file_bounds.center().x, file_bounds.top() + px(12.)),
                Edge::Bottom => point(file_bounds.center().x, file_bounds.bottom() - px(12.)),
            };
            visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
            visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
            window
                .update(visual, |shell, _, _| {
                    assert_eq!(
                        shell.pane_drag.as_ref().unwrap().over,
                        Some((session, edge))
                    );
                })
                .unwrap();
            visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
            visual.run_until_parked();
            window
                .update(visual, |shell, _, _| {
                    let file = *shell.workspace.review_owners.keys().next().unwrap();
                    let tab = shell.workspace.tab_of(session).unwrap();
                    let leaves = shell.workspace.layout(tab).leaves();
                    let chat_rect = leaves.iter().find(|l| l.id == session).unwrap().rect;
                    let file_rect = leaves.iter().find(|l| l.id == file).unwrap().rect;
                    assert_eq!(shell.workspace.active, Some(session));
                    assert!(match edge {
                        Edge::Left => chat_rect.x < file_rect.x,
                        Edge::Right => chat_rect.x > file_rect.x,
                        Edge::Top => chat_rect.y < file_rect.y,
                        Edge::Bottom => chat_rect.y > file_rect.y,
                    });
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn file_pane_grip_detaches_and_redocks_without_recreating_dirty_editors(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let path =
            std::env::temp_dir().join(format!("monocode-pane-drag-{}.txt", std::process::id()));
        std::fs::write(&path, "original\n").unwrap();
        let file = path.to_string_lossy().into_owned();
        let review = window
            .update(cx, |shell, w, cx| {
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: file.clone(),
                    },
                    w,
                    cx,
                );
                shell.reviews[&session].clone()
            })
            .unwrap();
        cx.run_until_parked();
        let editor = window
            .update(cx, |_, w, cx| {
                let editor = review.read(cx).active_editor().unwrap();
                let input = editor.read(cx).input.clone();
                input.update(cx, |i, cx| i.replace_text_in_range(None, "unsaved ", w, cx));
                editor
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let grip = visual.debug_bounds("drag-file-pane").unwrap().center();
        // A click and a drop outside the workspace leave the pane attached.
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        let outside = point(px(6.), px(100.));
        visual.simulate_mouse_move(outside, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(outside, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.workspace.review_owners.is_empty());
                assert_eq!(shell.reviews[&session], review);
            })
            .unwrap();
        let tab = visual
            .debug_bounds(Box::leak(format!("title-tab-{session}").into_boxed_str()))
            .unwrap();
        let drop = point(tab.left() + px(8.), tab.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(drop, MouseButton::Left, Default::default());
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.pane_drag.as_ref().unwrap().insert, Some(0));
            })
            .unwrap();
        visual.simulate_mouse_up(drop, MouseButton::Left, Default::default());
        visual.run_until_parked();
        let pane = window
            .update(visual, |shell, _, cx| {
                let pane = shell.workspace.active.unwrap();
                assert!(pane < 0);
                assert_eq!(shell.workspace.session_for_pane(pane), session);
                assert!(!shell.reviews.contains_key(&session));
                assert_eq!(shell.reviews[&pane], review);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
                assert_eq!(
                    shell.visible_tabs(cx),
                    [TitleTab::Session(pane), TitleTab::Session(session)]
                );
                assert_eq!(
                    shell.tab_copy(pane, cx).headline,
                    path.file_name().unwrap().to_string_lossy()
                );
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let sessions: Vec<_> = shell
                    .sessions
                    .iter()
                    .map(|(id, s)| (*id, s.read(cx).summary.cwd.clone()))
                    .collect();
                let restored =
                    Workspace::restore(Some(&saved), &sessions, &shell.workspace.project);
                assert_eq!(restored.active, Some(pane));
                assert_eq!(restored.tabs, shell.workspace.tabs);
                assert_eq!(restored.review_owners, shell.workspace.review_owners);
                pane
            })
            .unwrap();
        assert!(
            visual
                .debug_bounds(Box::leak(format!("title-tab-{pane}").into_boxed_str()))
                .is_some()
        );

        // A closed title tab retains its dirty documents for reopening.
        window
            .update(visual, |shell, w, cx| shell.close(pane, w, cx))
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert!(shell.workspace.tab_of(pane).is_none());
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: file.clone(),
                    },
                    w,
                    cx,
                );
                assert_eq!(shell.workspace.active, Some(pane));
                assert_eq!(shell.reviews[&pane], review);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
            })
            .unwrap();
        visual.run_until_parked();

        // The independent file tab can be pulled back into a split.
        window
            .update(visual, |shell, w, cx| shell.open(session, w, cx))
            .unwrap();
        visual.run_until_parked();
        let tab = visual
            .debug_bounds(Box::leak(format!("title-tab-{pane}").into_boxed_str()))
            .unwrap()
            .center();
        let bounds = window
            .update(visual, |shell, _, _| shell.pane_bounds.get().unwrap())
            .unwrap();
        let left = point(bounds.left() + px(12.), bounds.center().y);
        visual.simulate_mouse_down(tab, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(left, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(left, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [pane, session]);
                assert_eq!(shell.reviews[&pane], review);
                assert!(editor.read(cx).dirty);
            })
            .unwrap();

        // Its grip also reorders panes within the split.
        let grip = visual.debug_bounds("drag-file-pane").unwrap().center();
        let right = point(bounds.right() - px(12.), bounds.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(right, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(right, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [session, pane]);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let sessions: Vec<_> = shell
                    .sessions
                    .iter()
                    .map(|(id, s)| (*id, s.read(cx).summary.cwd.clone()))
                    .collect();
                let restored =
                    Workspace::restore(Some(&saved), &sessions, &shell.workspace.project);
                assert_eq!(restored.layout(session).leaf_ids(), [session, pane]);
                assert_eq!(restored.active, Some(pane));
                let remaining: Vec<_> = sessions
                    .into_iter()
                    .filter(|(id, _)| *id != session)
                    .collect();
                let pruned = Workspace::restore(Some(&saved), &remaining, &shell.workspace.project);
                assert!(!pruned.review_owners.contains_key(&pane));
                assert!(!pruned.reviews.contains_key(&pane));
                assert!(pruned.tab_of(pane).is_none());
            })
            .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[gpui::test]
    fn file_tab_drag_reorders_and_keeps_the_selected_editor(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let review = window
            .update(cx, |shell, w, cx| {
                for name in ["a.rs", "b.rs", "c.rs"] {
                    shell.open_review(
                        ReviewTab::File {
                            cwd: shell.workspace.project.clone(),
                            path: format!("/tmp/{name}"),
                        },
                        w,
                        cx,
                    );
                }
                shell.reviews[&session].clone()
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let first = visual.debug_bounds("file-tab-0").unwrap();
        let last = visual.debug_bounds("file-tab-2").unwrap();
        let start = point(first.left() + px(20.), first.center().y);
        let end = start + point(last.left() - first.left(), px(0.));
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        let editor = window
            .update(visual, |_, _, cx| review.read(cx).active_editor().unwrap())
            .unwrap();
        visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                let state = &review.read(cx).state;
                assert_eq!(
                    state.tabs.iter().map(ReviewTab::label).collect::<Vec<_>>(),
                    ["b.rs", "c.rs", "a.rs"]
                );
                assert_eq!(state.active, 2);
                assert_eq!(shell.workspace.reviews[&session].active, 2);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
            })
            .unwrap();
    }

    #[gpui::test]
    fn file_pane_grip_places_an_embedded_review_on_each_edge(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let review = window
            .update(cx, |shell, w, cx| {
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: "/tmp/pane-edge.rs".into(),
                    },
                    w,
                    cx,
                );
                shell.reviews[&session].clone()
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        for edge in [Edge::Left, Edge::Top, Edge::Bottom, Edge::Right] {
            let grip = visual.debug_bounds("drag-file-pane").unwrap().center();
            let target = visual
                .debug_bounds(Box::leak(format!("pane-{session}").into_boxed_str()))
                .unwrap_or_else(|| {
                    window
                        .update(visual, |shell, _, _| shell.pane_bounds.get().unwrap())
                        .unwrap()
                });
            let end = match edge {
                Edge::Left => point(target.left() + px(12.), target.center().y),
                Edge::Right => point(target.right() - px(12.), target.center().y),
                Edge::Top => point(target.center().x, target.top() + px(12.)),
                Edge::Bottom => point(target.center().x, target.bottom() - px(12.)),
            };
            visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
            visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
            visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
            visual.run_until_parked();
            window
                .update(visual, |shell, _, _| {
                    let pane = shell.workspace.active.unwrap();
                    assert_eq!(shell.workspace.review_owners.len(), 1);
                    assert_eq!(shell.reviews[&pane], review);
                    assert!(!shell.workspace.reviews.contains_key(&session));
                    let leaves = shell.workspace.layout(session).leaves();
                    let chat = leaves.iter().find(|l| l.id == session).unwrap().rect;
                    let file = leaves.iter().find(|l| l.id == pane).unwrap().rect;
                    assert!(match edge {
                        Edge::Left => file.x < chat.x,
                        Edge::Right => file.x > chat.x,
                        Edge::Top => file.y < chat.y,
                        Edge::Bottom => file.y > chat.y,
                    });
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn edge_drop_cannot_follow_navigation_into_another_project(cx: &mut TestAppContext) {
        let (window, other, session) = window(cx);
        let dir = std::env::temp_dir().join(monocode_core::mono::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("private.md");
        std::fs::write(&file, "synthetic").unwrap();
        window
            .update(cx, |shell, w, cx| {
                shell.drop_files_at_edge(session, vec![file.clone()], Edge::Left, cx);
                shell.open(other, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.active, Some(other));
                assert!(shell.workspace.review_owners.is_empty());
                assert!(
                    !shell
                        .workspace
                        .recent_files
                        .values()
                        .flatten()
                        .any(|path| path == file.to_str().unwrap())
                );
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_drop_on_an_edge_is_sorted_off_the_ui_thread_and_skips_folders(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let dir = std::env::temp_dir().join(format!("monocode-edge-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let note = dir.join("note.md");
        std::fs::write(&note, "# Note\n").unwrap();
        window
            .update(cx, |shell, _, cx| {
                shell.drop_files_at_edge(session, vec![dir.clone()], Edge::Left, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [session]);
                shell.drop_files_at_edge(session, vec![dir.clone(), note.clone()], Edge::Left, cx);
                // Nothing opens until the disk has answered.
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [session]);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                let pane = shell.workspace.active.unwrap();
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [pane, session]);
                assert_eq!(shell.workspace.reviews[&pane].tabs.len(), 1);
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn dropping_file_on_chat_edge_splits_beside_pinned_chat_without_creating_extra_tabs(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let dir =
            std::env::temp_dir().join(format!("monocode-edge-drop-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let note = dir.join("学習計画メモ.md");
        std::fs::write(&note, "# 学習計画\n初稿\n").unwrap();

        let (initial_tabs, file_pane) = window
            .update(cx, |shell, w, cx| {
                shell.toggle_pin_tab(TitleTab::Session(session), cx);
                assert!(shell.tab_pinned(&TitleTab::Session(session)));
                let before_tabs = shell.visible_tabs(cx);
                shell.open_files_split_at_edge(
                    session,
                    std::slice::from_ref(&note),
                    Edge::Left,
                    w,
                    cx,
                );
                let after_tabs = shell.visible_tabs(cx);
                assert_eq!(
                    after_tabs, before_tabs,
                    "edge split must not add extra top-level chat tabs"
                );
                assert!(shell.tab_pinned(&TitleTab::Session(session)));
                let pane = shell.workspace.active.unwrap();
                assert_ne!(pane, session);
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [pane, session]);
                // Resizing split ratio persists cleanly.
                shell.workspace.place_sash(session, &[], 0, 0.35);
                let leaves = shell.workspace.layout(session).leaves();
                let left = leaves.iter().find(|l| l.id == pane).unwrap().rect;
                assert!((left.w - 0.35).abs() < 0.02);
                (before_tabs, pane)
            })
            .unwrap();
        cx.run_until_parked();

        // Closing the split file pane collapses back to the pinned chat tab intact.
        window
            .update(cx, |shell, w, cx| {
                shell.close_pane(file_pane, w, cx);
                assert_eq!(shell.visible_tabs(cx), initial_tabs);
                assert!(shell.tab_pinned(&TitleTab::Session(session)));
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [session]);
            })
            .unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[gpui::test]
    fn detaching_single_file_tab_from_multi_tab_review_splits_preserving_dirty_draft(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let dir = std::env::temp_dir().join(format!("monocode-tab-detach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("outline.md");
        let second = dir.join("draft.txt");
        std::fs::write(&first, "outline\n").unwrap();
        std::fs::write(&second, "original draft\n").unwrap();

        window
            .update(cx, |shell, w, cx| {
                let cwd = shell.workspace.project.clone();
                shell.open_review(
                    ReviewTab::File {
                        cwd: cwd.clone(),
                        path: first.to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
                shell.open_review(
                    ReviewTab::File {
                        cwd,
                        path: second.to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        let (before_tabs, dirty_editor) = window
            .update(cx, |shell, w, cx| {
                let editor = shell.reviews[&session].read(cx).active_editor().unwrap();
                editor.read(cx).input.clone().update(cx, |input, cx| {
                    input.replace_text_in_range(None, "edited ", w, cx);
                });
                (shell.visible_tabs(cx), editor)
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |shell, _, cx| {
                assert!(dirty_editor.read(cx).dirty);
                let pane = shell.detach_review_tab_pane(session, 1, cx).unwrap();
                shell.workspace.place(pane, session, Edge::Left);
                assert_eq!(
                    shell.visible_tabs(cx),
                    before_tabs,
                    "detaching a file tab into a split must not add top-level chat tabs"
                );
                assert_eq!(shell.reviews[&session].read(cx).state.tabs.len(), 1);
                let moved_editor = shell.reviews[&pane].read(cx).active_editor().unwrap();
                assert_eq!(moved_editor, dirty_editor);
                assert!(moved_editor.read(cx).dirty);
            })
            .unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[gpui::test]
    fn splitting_file_onto_temporary_chat_protects_split_without_accidentally_keeping_chat_after_close(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, first) = window(cx);
        let dir = std::env::temp_dir().join(format!(
            "monocode-temp-split-lifecycle-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let note = dir.join("研究計画.md");
        std::fs::write(&note, "# 研究計画\n草稿\n").unwrap();

        let second = window
            .update(cx, |shell, _, cx| {
                let summary = locked(&shell.store)
                    .unwrap()
                    .create("codex", "/work/monocode")
                    .unwrap();
                let id = summary.id;
                shell.add(summary, cx);
                shell.sessions[&first].update(cx, |chat, cx| {
                    chat.busy = true;
                    chat.input.update(cx, |input, cx| {
                        input.set_text("Temporary chat draft".into(), cx)
                    });
                });
                id
            })
            .unwrap();

        // First chat starts temporary; edge-dropping a file creates a split that stays
        // intact when clicking another session, and survives serialization/restart.
        window
            .update(cx, |shell, w, cx| {
                assert!(!shell.workspace.is_tab_kept(first));
                assert!(!shell.workspace.kept_tabs.contains(&first));
                shell.open_files_split_at_edge(
                    first,
                    std::slice::from_ref(&note),
                    Edge::Right,
                    w,
                    cx,
                );
                let pane = shell.workspace.active.unwrap();
                assert_ne!(pane, first);
                assert!(
                    shell.workspace.is_tab_kept(first),
                    "active file split is protected while open"
                );
                assert!(
                    !shell.workspace.kept_tabs.contains(&first),
                    "splitting a file must not permanently add a temporary chat to kept_tabs"
                );

                // Clicking another session opens it in the temporary slot without clobbering the split.
                shell.open(second, w, cx);
                assert_eq!(
                    shell.strip_tabs(cx),
                    [TitleTab::Session(first), TitleTab::Session(second)]
                );
                assert!(!shell.workspace.is_tab_kept(second));
                assert!(shell.sessions[&first].read(cx).busy);
                assert_eq!(
                    shell.sessions[&first]
                        .read(cx)
                        .input
                        .read(cx)
                        .content
                        .as_ref(),
                    "Temporary chat draft"
                );

                // Workspace restart preserves both the split tab and the temporary chat cleanly.
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let sessions: Vec<_> = shell
                    .sessions
                    .iter()
                    .map(|(id, s)| (*id, s.read(cx).summary.cwd.clone()))
                    .collect();
                let restored =
                    Workspace::restore(Some(&saved), &sessions, &shell.workspace.project);
                assert_eq!(restored.layout(first).leaf_ids(), [first, pane]);
                assert!(restored.is_tab_kept(first));
                assert!(!restored.kept_tabs.contains(&first));
                assert!(!restored.is_tab_kept(second));

                // Closing the file pane collapses back to the temporary chat (not accidentally kept),
                // and dismisses any redundant inactive temporary tab.
                shell.open(first, w, cx);
                shell.close_pane(pane, w, cx);
                assert!(!shell.workspace.is_tab_kept(first));
                assert!(!shell.workspace.kept_tabs.contains(&first));
                assert_eq!(shell.strip_tabs(cx), [TitleTab::Session(first)]);
            })
            .unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
