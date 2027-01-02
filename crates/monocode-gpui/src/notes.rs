//! The desktop Notes split view, backed by the same notes and image assets.
mod preview;

use crate::{
    explorer::DraggedFile,
    input::{self, Input},
    popover::{Anchor, AnchorSlot, popover},
    runtime::{Database, locked},
    shell::if_free,
    theme::*,
};
use gpui::{
    AnyElement, App, ClipboardItem, Context, CursorStyle, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, FontWeight, MouseButton, Role, Subscription, Task, Window, div,
    prelude::*, px,
};
use monocode_core::notes::{self, Note};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::Duration,
};

pub(crate) enum Event {
    Close,
    OpenSource(i64),
    AddToChat(Note),
}

pub(crate) struct Notes {
    store: Database,
    notes: Vec<Note>,
    selected: Option<String>,
    query: Entity<Input>,
    title: Entity<Input>,
    body: Entity<Input>,
    tag: Entity<Input>,
    project_query: Entity<Input>,
    project_anchor: AnchorSlot,
    project_open: bool,
    cwd: String,
    projects: Vec<String>,
    appearances: HashMap<String, monocode_core::project_appearance::ProjectAppearance>,
    source: bool,
    modes: HashMap<String, bool>,
    document: Option<Entity<preview::Preview>>,
    dirty: bool,
    revision: u64,
    loading: bool,
    error: Option<String>,
    debounce: Option<Task<()>>,
    /// Something else is using the store. Saving and `next` resume once it is
    /// free; the draft stays dirty meanwhile.
    waiting: Option<Task<()>>,
    waiting_finalize: bool,
    next: Option<Next>,
    /// Notes changed outside the editor and not yet saved.
    unsaved: HashSet<String>,
    image_busy: bool,
    image_drag: bool,
    list_width: f32,
    resize: Option<(f32, f32)>,
    blurs_bound: bool,
    _subscriptions: Vec<Subscription>,
}

const BUSY: &str = "数据库正忙，笔记尚未保存";

/// What the user asked for while the open note waited to be saved.
enum Next {
    Select(String),
    Create,
    Delete(String),
    AddToChat,
    OpenSource(String),
    Close,
}

impl EventEmitter<Event> for Notes {}
impl Focusable for Notes {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
}

impl Notes {
    pub(crate) fn new(store: Database, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| {
            Input::field(
                crate::i18n::t("notes_ui.filter"),
                crate::i18n::t("notes_ui.filter"),
                content(0.4),
                cx,
            )
        });
        query.update(cx, |input, _| input.set_font_size(12.));
        let title = cx.new(|cx| {
            let mut input = Input::field(
                crate::i18n::t("notes_ui.title_label"),
                crate::i18n::t("notes_ui.untitled"),
                content(0.35),
                cx,
            );
            input.set_font_size(20.);
            input.set_max_chars(notes::MAX_TITLE);
            input
        });
        let body = cx.new(|cx| {
            let mut input = Input::editor(cx);
            input.set_font_size(13.);
            input.set_editor_path("note.md".into());
            input.set_max_chars(notes::MAX_BODY);
            input
        });
        let tag = cx.new(|cx| {
            let mut input = Input::field(
                crate::i18n::t("notes_ui.add_tag_aria"),
                crate::i18n::t("notes_ui.add_tag_placeholder"),
                content(0.35),
                cx,
            );
            input.set_font_size(11.);
            input.set_max_chars(notes::MAX_TAG_LENGTH + 1);
            input
        });
        let project_query = cx.new(|cx| {
            Input::field(
                crate::i18n::t("notes_ui.find_project_aria"),
                crate::i18n::t("notes_ui.find_project_placeholder"),
                content(0.4),
                cx,
            )
        });
        let subscriptions = vec![
            cx.subscribe(&query, |_, _, _: &input::Changed, cx| cx.notify()),
            cx.subscribe(&title, |this, _, _: &input::Changed, cx| {
                this.text_edited(cx)
            }),
            cx.subscribe(&body, |this, _, _: &input::Changed, cx| {
                this.highlight_source(cx);
                this.text_edited(cx);
            }),
            cx.subscribe(&body, |this, _, event: &input::Rejected, cx| {
                this.error = Some(event.0.into());
                cx.notify();
            }),
            cx.subscribe(&tag, |this, _, _: &input::Changed, cx| {
                if this.tag.read(cx).content.ends_with(',') {
                    this.add_tag(cx);
                }
            }),
            cx.subscribe(&tag, |this, _, _: &input::Submitted, cx| this.add_tag(cx)),
            cx.subscribe(&title, |this, _, _: &input::Submitted, cx| this.flush(cx)),
            cx.subscribe(&project_query, |_, _, _: &input::Changed, cx| cx.notify()),
        ];
        let mut this = Self {
            store,
            notes: Vec::new(),
            selected: None,
            query,
            title,
            body,
            tag,
            project_query,
            project_anchor: AnchorSlot::default(),
            project_open: false,
            cwd: String::new(),
            projects: Vec::new(),
            appearances: HashMap::new(),
            source: false,
            modes: HashMap::new(),
            document: None,
            dirty: false,
            revision: 0,
            loading: true,
            error: None,
            debounce: None,
            waiting: None,
            waiting_finalize: false,
            next: None,
            unsaved: HashSet::new(),
            image_busy: false,
            image_drag: false,
            list_width: 280.,
            resize: None,
            blurs_bound: false,
            _subscriptions: subscriptions,
        };
        if crate::shell::exit::editing_frozen(cx) {
            this.freeze_for_exit(true, cx);
        }
        this.refresh(cx);
        this
    }

    pub(crate) fn set_appearances(
        &mut self,
        appearances: HashMap<String, monocode_core::project_appearance::ProjectAppearance>,
        cx: &mut Context<Self>,
    ) {
        self.appearances = appearances;
        cx.notify();
    }

    fn project_mark(&self, path: &str, side: f32) -> AnyElement {
        crate::project_settings::project_icon(
            &self.appearances.get(path).cloned().unwrap_or_default(),
            &project_name(path),
            side,
        )
    }

    fn highlight_source(&self, cx: &mut Context<Self>) {
        let text = self.body.read(cx).content.clone();
        let mut at = 0;
        let mut analysis = crate::editor_analysis::Analysis::default();
        for line in text.split_inclusive('\n') {
            let start = at;
            at += line.len();
            let trimmed = line.trim_start_matches(' ');
            let count = trimmed.bytes().take_while(|byte| *byte == b'#').count();
            if line.len() - trimmed.len() <= 3
                && (1..=6).contains(&count)
                && trimmed[count..].starts_with(char::is_whitespace)
            {
                analysis.tokens.push(crate::editor_analysis::Token {
                    from: start,
                    to: at - usize::from(line.ends_with('\n')),
                    kind: "var(--color-markdown-heading)".into(),
                });
            }
        }
        self.body
            .update(cx, |input, cx| input.set_editor_analysis(analysis, cx));
    }

    pub(crate) fn set_context(
        &mut self,
        cwd: String,
        projects: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.cwd = cwd;
        self.projects = projects;
        cx.notify();
    }

    /// How many notes the list holds, once it has loaded.
    pub(crate) fn count(&self) -> Option<usize> {
        (!self.loading).then_some(self.notes.len())
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.flush(cx);
        if self.dirty {
            return;
        }
        let revision = self.revision;
        let store = self.store.clone();
        let work = cx
            .background_executor()
            .spawn(async move { crate::shell::read_apart(&store, |store| store.list_notes()) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                if this.revision != revision {
                    return;
                }
                match result {
                    Ok(mut notes) => {
                        // Preserve edits made while the refresh was in flight.
                        if this.dirty
                            && let Some(draft) = this.draft(cx)
                        {
                            notes.retain(|note| note.id != draft.id);
                            notes.insert(0, draft);
                        }
                        this.notes = notes;
                        let next = this
                            .selected
                            .clone()
                            .filter(|id| this.notes.iter().any(|note| &note.id == id))
                            .or_else(|| this.notes.first().map(|note| note.id.clone()));
                        if !this.dirty || next != this.selected || this.document.is_none() {
                            this.load_selection(next, cx);
                        }
                        this.error = None;
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn draft(&self, cx: &App) -> Option<Note> {
        let mut note = self
            .notes
            .iter()
            .find(|note| Some(&note.id) == self.selected.as_ref())?
            .clone();
        note.title = self.title.read(cx).committed_content().to_string();
        note.body = self.body.read(cx).committed_content().to_string();
        Some(note)
    }

    fn text_edited(&mut self, cx: &mut Context<Self>) {
        // set_text also emits Changed. By the time the callback runs, the
        // write may have succeeded or another note may have been installed.
        // Compare the current fields to that selection, not to an old event.
        let Some(note) = self
            .notes
            .iter()
            .find(|note| Some(&note.id) == self.selected.as_ref())
        else {
            return;
        };
        if self.title.read(cx).committed_content().as_str() == note.title
            && self.body.read(cx).committed_content().as_str() == note.body
        {
            return;
        }
        self.edited(cx);
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
        self.error = None;
        self.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |this, cx| this.persist(false, cx));
        }));
        cx.notify();
    }

    /// Serializing at the editor boundary means a delayed save never overwrites
    /// a newer edit or resurrects a deleted note.
    pub(crate) fn flush(&mut self, cx: &mut Context<Self>) {
        self.add_tag(cx);
        self.persist(true, cx);
    }

    #[cfg(test)]
    pub(crate) fn type_for_test(&mut self, body: &str, cx: &mut Context<Self>) {
        self.body
            .update(cx, |input, cx| input.set_text(body.to_owned(), cx));
        self.edited(cx);
    }

    pub(crate) fn freeze_for_exit(&mut self, frozen: bool, cx: &mut Context<Self>) -> bool {
        for field in [&self.title, &self.body, &self.tag] {
            field.update(cx, |input, _| input.set_read_only(frozen));
        }
        if frozen {
            self.text_edited(cx);
            return !self.image_busy && self.save_now(cx).is_ok();
        }
        true
    }

    /// `flush` for an exit, where a failed save must be reported, not retried
    /// later: the edit debounce is still pending when the app quits.
    pub(crate) fn save_now(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        self.flush(cx);
        self.save_unsaved(cx);
        if self.composing(cx) {
            return Err("请先完成笔记中的输入法组字。".into());
        }
        if (self.dirty && self.draft(cx).is_some()) || !self.unsaved.is_empty() {
            return Err(self.error.clone().unwrap_or_else(|| BUSY.into()));
        }
        Ok(())
    }

    fn composing(&self, cx: &App) -> bool {
        [&self.title, &self.body, &self.tag]
            .iter()
            .any(|field| field.read(cx).is_composing())
    }

    fn persist(&mut self, finalize: bool, cx: &mut Context<Self>) {
        // Do not reset the title input or finalize a slug under a live IME.
        let finalize = finalize && !self.composing(cx);
        self.debounce = None;
        let Some(mut draft) = self.draft(cx) else {
            return;
        };
        let saved_title = self
            .notes
            .iter()
            .find(|note| note.id == draft.id)
            .map(|note| note.title.clone())
            .unwrap_or_default();
        if !self.dirty && !(finalize && (draft.slug_pending || draft.title != saved_title)) {
            return;
        }
        self.dirty = true;
        if draft.title.trim().is_empty() {
            draft.title = if finalize {
                notes::title(&draft.body)
            } else {
                saved_title
            };
        }
        // Never wait for the store on the UI thread. The quit coordinator
        // wants an answer now; anything else is saved once the store is free.
        let update = draft.upsert(finalize);
        let result = match if_free(&self.store, |store| store.upsert_note(&update)) {
            Some(result) => result,
            None if crate::shell::exit::in_progress(cx) => Err(BUSY.into()),
            None => return self.wait_for_store(finalize, cx),
        };
        match result {
            Ok(saved) => {
                self.revision = self.revision.wrapping_add(1);
                if finalize {
                    self.title
                        .update(cx, |input, cx| input.set_text(saved.title.clone(), cx));
                }
                self.notes.retain(|note| note.id != saved.id);
                self.notes.push(saved);
                self.notes
                    .sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
                self.dirty = false;
                self.error = None;
            }
            Err(error) => {
                self.error = Some(crate::i18n::tf(
                    "error.save_note",
                    &[("error", &error.to_string())],
                ))
            }
        }
        cx.notify();
    }

    fn wait_for_store(&mut self, finalize: bool, cx: &mut Context<Self>) {
        self.waiting_finalize |= finalize;
        if self.waiting.is_some() {
            return;
        }
        let store = self.store.clone();
        let free = cx
            .background_executor()
            .spawn(async move { drop(store.lock()) });
        self.waiting = Some(cx.spawn(async move |this, cx| {
            free.await;
            let next = this.update(cx, |this, cx| {
                this.waiting = None;
                let finalize = std::mem::take(&mut this.waiting_finalize);
                this.persist(finalize, cx);
                this.save_unsaved(cx);
                // Someone else may have been quicker; then this runs again.
                if this.waiting.is_some() {
                    return None;
                }
                this.next.take().filter(|_| !this.dirty)
            });
            if let Ok(Some(next)) = next {
                let _ = this.update_in(cx, |this, window, cx| this.resume(next, window, cx));
            }
        }));
        cx.notify();
    }

    /// Whether the open note is saved and the user can leave it. If it is
    /// waiting for the store, `next` follows by itself.
    fn saved_or_next(&mut self, next: impl FnOnce() -> Next, cx: &mut Context<Self>) -> bool {
        self.flush(cx);
        if self.composing(cx) {
            return false;
        }
        if self.dirty && self.waiting.is_some() {
            self.next = Some(next());
        }
        !self.dirty
    }

    fn resume(&mut self, next: Next, window: &mut Window, cx: &mut Context<Self>) {
        match next {
            Next::Select(id) => self.select(id, cx),
            Next::Create => self.create(window, cx),
            Next::Delete(id) if self.selected.as_ref() == Some(&id) => self.delete(cx),
            Next::Delete(_) => {}
            Next::AddToChat => {
                if let Some(note) = self.draft(cx) {
                    cx.emit(Event::AddToChat(note));
                }
            }
            Next::OpenSource(source) => self.open_source(&source, cx),
            Next::Close => cx.emit(Event::Close),
        }
    }

    fn open_source(&mut self, source: &str, cx: &mut Context<Self>) {
        let found = crate::shell::read_now(&self.store, |store| {
            Ok(store.resolve_existing_session_id(source))
        });
        if let Some(id) = found.ok().flatten() {
            cx.emit(Event::OpenSource(id));
        } else {
            self.error = Some(crate::i18n::t("notes_ui.source_missing").into());
            cx.notify();
        }
    }

    /// Save notes that changed while another one was open.
    fn save_unsaved(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<_> = self.unsaved.iter().cloned().collect();
        for id in ids {
            let Some(note) = self.notes.iter().find(|note| note.id == id) else {
                self.unsaved.remove(&id);
                continue;
            };
            let update = note.upsert(false);
            let Some(result) = if_free(&self.store, |store| store.upsert_note(&update)) else {
                return self.wait_for_store(false, cx);
            };
            match result {
                Ok(_) => {
                    self.unsaved.remove(&id);
                }
                // Stays listed: an exit must report it, and the next save of
                // any note tries it again.
                Err(error) => self.error = Some(error),
            }
        }
    }

    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&id) {
            return;
        }
        if !self.saved_or_next(|| Next::Select(id.clone()), cx) {
            return;
        }
        self.load_selection(Some(id), cx);
    }

    fn load_selection(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.project_open = false;
        self.selected = id;
        self.debounce = None;
        self.dirty = false;
        let note = self
            .notes
            .iter()
            .find(|note| Some(&note.id) == self.selected.as_ref())
            .cloned();
        self.title.update(cx, |input, cx| {
            input.set_text(
                note.as_ref()
                    .map(|note| note.title.clone())
                    .unwrap_or_default(),
                cx,
            )
        });
        self.body.update(cx, |input, cx| {
            input.set_text(
                note.as_ref()
                    .map(|note| note.body.clone())
                    .unwrap_or_default(),
                cx,
            )
        });
        self.highlight_source(cx);
        self.body
            .update(cx, |input, cx| input.set_word_wrap(true, cx));
        self.tag
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.source = note.as_ref().is_some_and(|note| {
            self.modes
                .get(&note.id)
                .copied()
                .unwrap_or(note.body.trim().is_empty() && note.title == "Untitled")
        });
        self.update_preview(cx);
        cx.notify();
    }

    fn update_preview(&mut self, cx: &mut Context<Self>) {
        self.document = self.draft(cx).map(|note| {
            cx.new(|_| {
                preview::Preview::new(
                    &note.body,
                    note.source_cwd.as_deref().unwrap_or(&self.cwd),
                    &self.store,
                )
            })
        });
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.saved_or_next(|| Next::Create, cx) {
            return;
        }
        let created = if_free(&self.store, |store| {
            store.create_note(Some(self.cwd.clone()))
        });
        let Some(result) = created else {
            self.next = Some(Next::Create);
            return self.wait_for_store(false, cx);
        };
        match result {
            Ok(note) => {
                self.revision = self.revision.wrapping_add(1);
                let id = note.id.clone();
                self.notes.insert(0, note);
                self.query
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
                self.load_selection(Some(id), cx);
                window.focus(&self.body.focus_handle(cx), cx);
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.debounce = None;
        let Some(result) = if_free(&self.store, |store| store.delete_note(&id)) else {
            self.next = Some(Next::Delete(id));
            return self.wait_for_store(false, cx);
        };
        match result {
            Ok(()) => {
                self.unsaved.remove(&id);
                self.revision = self.revision.wrapping_add(1);
                self.notes.retain(|note| note.id != id);
                self.modes.remove(&id);
                self.dirty = false;
                self.load_selection(self.notes.first().map(|note| note.id.clone()), cx);
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    fn add_tag(&mut self, cx: &mut Context<Self>) {
        if self.tag.read(cx).is_composing() {
            return;
        }
        let text = self
            .tag
            .read(cx)
            .content
            .trim()
            .trim_end_matches(',')
            .to_owned();
        if text.is_empty() {
            return;
        }
        self.tag
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if let Some(note) = self
            .notes
            .iter_mut()
            .find(|note| Some(&note.id) == self.selected.as_ref())
        {
            let tags = notes::normalize_tags(&[note.tags.clone(), vec![text]].concat());
            if tags != note.tags {
                note.tags = tags;
                self.edited(cx);
            }
        }
    }

    fn remove_tag(&mut self, tag: &str, cx: &mut Context<Self>) {
        if crate::shell::exit::editing_frozen(cx) {
            return;
        }
        if let Some(note) = self
            .notes
            .iter_mut()
            .find(|note| Some(&note.id) == self.selected.as_ref())
        {
            note.tags.retain(|saved| saved != tag);
            self.edited(cx);
        }
    }

    fn move_project(&mut self, path: String, cx: &mut Context<Self>) {
        if crate::shell::exit::editing_frozen(cx) {
            return;
        }
        if let Some(note) = self
            .notes
            .iter_mut()
            .find(|note| Some(&note.id) == self.selected.as_ref())
        {
            note.source_cwd = Some(path);
            self.revision = self.revision.wrapping_add(1);
            self.dirty = true;
            self.persist(false, cx);
            self.update_preview(cx);
        }
        self.project_open = false;
        cx.notify();
    }

    fn add_images(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() || self.image_busy || crate::shell::exit::editing_frozen(cx) {
            return;
        }
        let Some(id) = self.selected.clone() else {
            return;
        };
        let range = if self.source {
            self.body.read(cx).selection_range()
        } else {
            let length = self.body.read(cx).content.len();
            length..length
        };
        let store = self.store.clone();
        self.image_busy = true;
        self.image_drag = false;
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            let mut images = Vec::new();
            let mut failure = None;
            for path in paths {
                match store.save_note_image(&id, &path) {
                    Ok(image) => images.push(image),
                    Err(error) => failure = Some(error),
                }
            }
            if images.is_empty() {
                return Err(
                    failure.unwrap_or_else(|| crate::i18n::t("notes_ui.drop_image_formats").into())
                );
            }
            Ok((id, images))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.image_busy = false;
                match result {
                    Ok((id, images)) => {
                        let block = images
                            .iter()
                            .map(notes::image_markdown)
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        if this.selected.as_deref() == Some(&id) {
                            let text = this.body.read(cx).content.to_string();
                            let from = range.start.min(text.len());
                            let to = range.end.max(from).min(text.len());
                            let range = if text.is_char_boundary(from) && text.is_char_boundary(to)
                            {
                                from..to
                            } else {
                                text.len()..text.len()
                            };
                            let before = &text[..range.start];
                            let after = &text[range.end..];
                            let leading = if before.is_empty() || before.ends_with("\n\n") {
                                ""
                            } else if before.ends_with('\n') {
                                "\n"
                            } else {
                                "\n\n"
                            };
                            let trailing = if after.is_empty() || after.starts_with("\n\n") {
                                ""
                            } else if after.starts_with('\n') {
                                "\n"
                            } else {
                                "\n\n"
                            };
                            let insert = format!("{leading}{block}{trailing}");
                            let cursor = leading.len() + block.len();
                            this.body.update(cx, |input, cx| {
                                input.replace_bytes(range, &insert, cursor, cx)
                            });
                            this.edited(cx);
                            this.update_preview(cx);
                            if this.source {
                                window.focus(&this.body.focus_handle(cx), cx);
                            }
                        } else if let Some(note) = this.notes.iter_mut().find(|note| note.id == id)
                        {
                            this.revision = this.revision.wrapping_add(1);
                            // Finish a drop on its original note after navigation.
                            note.body = format!(
                                "{}{}{}",
                                note.body,
                                if note.body.is_empty() || note.body.ends_with("\n\n") {
                                    ""
                                } else {
                                    "\n\n"
                                },
                                block
                            );
                            this.unsaved.insert(id);
                            this.save_unsaved(cx);
                        }
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn project_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.project_query.read(cx).content.to_lowercase();
        let mut projects = self.projects.clone();
        if notes::is_project(&self.cwd) {
            projects.insert(0, self.cwd.clone());
        }
        for note in &self.notes {
            if let Some(path) = note
                .source_cwd
                .as_ref()
                .filter(|path| notes::is_project(path))
            {
                projects.push(path.clone());
            }
        }
        let mut seen = std::collections::HashSet::new();
        projects.retain(|path| seen.insert(path.clone()) && path.to_lowercase().contains(&query));
        let weak = cx.weak_entity();
        popover(
            "note-project-picker",
            Anchor::Slot(self.project_anchor.clone()),
        )
        .width(300.)
        .max_height(340.)
        .on_dismiss(move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.project_open = false;
                cx.notify();
            });
        })
        .child(
            div()
                .p_2()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().px_2().py_1().child(self.project_query.clone()))
                .child(
                    div()
                        .id("note-no-project")
                        .role(Role::Button)
                        .aria_label(crate::i18n::t("quick.no_project"))
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .text_size(px(12.))
                        .hover(|style| style.bg(content(0.08)))
                        .child(crate::i18n::t("quick.no_project"))
                        .on_click(cx.listener(|this, _, _, cx| this.move_project("~".into(), cx))),
                )
                .child(
                    div()
                        .id("note-project-results")
                        .min_h_0()
                        .overflow_y_scroll()
                        .children(projects.into_iter().enumerate().map(|(ix, path)| {
                            let name = project_name(&path);
                            div()
                                .id(("note-project", ix))
                                .role(Role::Button)
                                .aria_label(path.clone())
                                .px_2()
                                .py_1p5()
                                .rounded_md()
                                .text_size(px(12.))
                                .hover(|style| style.bg(content(0.08)))
                                .child(name)
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(10.))
                                        .text_color(content(0.4))
                                        .child(path.clone()),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.move_project(path.clone(), cx)
                                }))
                        })),
                ),
        )
        .into_any_element()
    }

    fn detail(&mut self, note: Note, cx: &mut Context<Self>) -> AnyElement {
        let body = note.body.clone();
        let source = note.source_session_id.clone();
        let can_add = !body.trim().is_empty();
        let project = div()
            .relative()
            .id("note-move-project")
            .role(Role::Button)
            .aria_label(crate::i18n::t("notes_ui.move_to_project"))
            .rounded_md()
            .px_1p5()
            .py_1()
            .hover(|style| style.bg(content(0.08)))
            .child(self.project_anchor.probe())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        note.source_cwd
                            .as_deref()
                            .map(|path| self.project_mark(path, 12.))
                            .unwrap_or_else(|| icon("folder", 12.).into_any_element()),
                    )
                    .child(
                        note.project_name()
                            .unwrap_or_else(|| crate::i18n::t("quick.no_project").into()),
                    )
                    .child(icon("chevron-down", 11.)),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.project_open = !this.project_open;
                if this.project_open {
                    this.project_query
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                    window.focus(&this.project_query.focus_handle(cx), cx);
                }
                cx.notify();
            }));
        let tags = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .text_size(px(11.))
            .child(
                div()
                    .mr(px(2.))
                    .text_color(content(0.45))
                    .child(crate::i18n::t("notes_ui.tags")),
            )
            .children(note.tags.iter().enumerate().map(|(ix, tag)| {
                let tag = tag.clone();
                div()
                    .h(px(24.))
                    .max_w(px(192.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .bg(content(0.08))
                    .pl_2()
                    .pr_1()
                    .text_color(content(0.7))
                    .child(div().truncate().child(format!("#{tag}")))
                    .child(
                        div()
                            .id(("remove-note-tag", ix))
                            .role(Role::Button)
                            .aria_label(crate::i18n::tf("notes_ui.remove_tag", &[("tag", &tag)]))
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .hover(|style| style.bg(content(0.1)))
                            .child(icon("close", 10.))
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_tag(&tag, cx))),
                    )
            }))
            .when(note.tags.len() < notes::MAX_TAGS, |d| {
                d.child(div().min_w(px(80.)).flex_1().child(self.tag.clone()))
            });
        // Solid ink on the inverted fill: dark text on a light button in dark
        // mode, light text on a dark one in light mode.
        let mut ink = shell_fill();
        ink.a = 1.;
        let danger: gpui::Hsla = gpui::rgb(0xf87171).into();
        let actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(
                div()
                    .id("note-add-to-chat")
                    .role(Role::Button)
                    .aria_label(crate::i18n::t("docs.add_to_chat"))
                    .h(px(28.))
                    .px_3()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(content(1.))
                    .text_color(ink)
                    .map(|d| {
                        if can_add {
                            d.cursor_pointer()
                                .hover(move |s| s.bg(content(0.85)).text_color(ink))
                        } else {
                            d.opacity(0.4)
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if can_add {
                            if this.saved_or_next(|| Next::AddToChat, cx)
                                && let Some(note) = this.draft(cx)
                            {
                                cx.emit(Event::AddToChat(note));
                            }
                        }
                    }))
                    .child(crate::i18n::t("docs.add_to_chat")),
            )
            .child(
                div()
                    .id("delete-note")
                    .role(Role::Button)
                    .aria_label(crate::i18n::t("notes_ui.delete_note"))
                    .h(px(28.))
                    .px_3()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(danger)
                    .cursor_pointer()
                    .hover(|style| style.bg(content(0.08)))
                    .child(icon("trash", 14.).text_color(danger))
                    .child(crate::i18n::t("common.delete"))
                    .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
            )
            .when_some(source, |d, source| {
                d.child(
                    div()
                        .id("note-source-session")
                        .role(Role::Button)
                        .aria_label(crate::i18n::t("notes_ui.open_source_conversation"))
                        .rounded_md()
                        .px_2()
                        .py_1()
                        .text_size(px(12.))
                        .text_color(content(0.5))
                        .hover(|style| style.bg(content(0.08)))
                        .child(crate::i18n::t("notes_ui.source_conversation"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.saved_or_next(|| Next::OpenSource(source.clone()), cx) {
                                this.open_source(&source, cx);
                            }
                        })),
                )
            })
            .child(
                icon_button(
                    "copy-note",
                    crate::i18n::t("notes_ui.copy_note"),
                    "response-copy",
                )
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(body.clone()))
                }),
            );
        let tabs = div()
            .id("note-sections")
            .role(Role::TabList)
            .aria_label(crate::i18n::t("notes_ui.sections"))
            .h(px(36.))
            .flex()
            .items_stretch()
            .gap_4()
            .border_b_1()
            .border_color(content(0.07))
            .children(
                [
                    (false, crate::i18n::t("docs.preview")),
                    (true, crate::i18n::t("docs.source")),
                ]
                .map(|(source, label)| {
                    div()
                        .id(if source {
                            "note-source"
                        } else {
                            "note-preview"
                        })
                        .role(Role::Tab)
                        .aria_label(label)
                        .aria_selected(self.source == source)
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(content(if self.source == source { 1. } else { 0.5 }))
                        .when(self.source == source, |d| {
                            d.border_b_2().border_color(content(1.))
                        })
                        .hover(|style| style.text_color(content(1.)))
                        .child(label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.source = source;
                            if let Some(id) = &this.selected {
                                this.modes.insert(id.clone(), source);
                            }
                            if source {
                                window.focus(&this.body.focus_handle(cx), cx);
                            } else {
                                this.flush(cx);
                                this.update_preview(cx);
                            }
                            cx.notify();
                        }))
                }),
            );
        let editor = div()
            .id("note-image-drop-zone")
            .relative()
            .min_h(px(448.))
            .rounded_lg()
            .border_1()
            .border_color(if self.image_drag {
                accent_color()
            } else {
                content(0.)
            })
            .on_drag_move::<ExternalPaths>(cx.listener(
                |this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                    this.image_drag = event.bounds.contains(&event.event.position);
                    cx.notify();
                },
            ))
            .on_drag_move::<DraggedFile>(cx.listener(
                |this, event: &gpui::DragMoveEvent<DraggedFile>, _, cx| {
                    this.image_drag = event.bounds.contains(&event.event.position);
                    cx.notify();
                },
            ))
            .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                this.image_drag = false;
                cx.notify();
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_images(paths.paths().to_vec(), cx)
            }))
            .on_drop(cx.listener(|this, file: &DraggedFile, _, cx| {
                this.add_images(vec![file.0.clone()], cx)
            }))
            .when(self.source, |d| {
                d.h(px((self.body.read(cx).editor_line_count() as f32 * 20.
                    + 16.)
                    .clamp(448., 2000.)))
                    .child(self.body.clone())
            })
            .when(!self.source, |d| {
                d.when_some(self.document.clone(), |d, preview| d.child(preview))
            })
            .when(self.image_drag || self.image_busy, |d| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded_lg()
                        .bg(pane_fill().opacity(0.9))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(content(0.7))
                        .child(if self.image_busy {
                            crate::i18n::t("notes_ui.adding_images")
                        } else {
                            crate::i18n::t("notes_ui.drop_images_here")
                        }),
                )
            });
        div()
            .id("note-detail")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(20.))
                    .w_full()
                    .max_w(px(1024.))
                    .mx_auto()
                    .p(px(32.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child(icon("note", 14.))
                                    .child(crate::i18n::t("notes_ui.note_badge"))
                                    .child(div().min_w_0().truncate().child(note.slug.clone()))
                                    .child(project),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.title.clone()),
                            )
                            .child(div().text_size(px(12.)).text_color(content(0.5)).child(
                                crate::i18n::tf(
                                    "run.updated",
                                    &[("when", &relative_time(note.updated_at))],
                                ),
                            ))
                            .child(tags)
                            .child(actions),
                    )
                    .child(tabs)
                    .child(editor),
            )
            .into_any_element()
    }
}

impl gpui::Render for Notes {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.blurs_bound {
            self.blurs_bound = true;
            self._subscriptions.push(cx.on_blur(
                &self.title.focus_handle(cx),
                window,
                |this, _, cx| this.flush(cx),
            ));
            self._subscriptions.push(cx.on_blur(
                &self.tag.focus_handle(cx),
                window,
                |this, _, cx| this.add_tag(cx),
            ));
        }
        if !cx.has_active_drag() {
            self.image_drag = false;
        }
        let query = self.query.read(cx).content.to_string();
        let visible: Vec<_> = self
            .notes
            .iter()
            .filter(|note| note.matches(&query))
            .cloned()
            .collect();
        let list = div()
            .relative()
            .w(px(self.list_width))
            .h_full()
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(content(0.07))
            .child(
                div()
                    .h(px(36.))
                    .flex_shrink_0()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .border_b_1()
                    .border_color(content(0.07))
                    .child(icon("search", 12.))
                    .child(div().flex_1().min_w_0().child(self.query.clone()))
                    .child(
                        icon_button("create-note", crate::i18n::t("notes.new_note"), "plus")
                            .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                    ),
            )
            .child(
                div()
                    .id("notes-list")
                    .role(Role::ListBox)
                    .aria_label(crate::i18n::t("notes.saved_notes"))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(6.))
                    .when(visible.is_empty(), |d| {
                        d.child(
                            div()
                                .px_1p5()
                                .py_2()
                                .text_size(px(12.))
                                .text_color(content(0.5))
                                .child(if self.loading {
                                    crate::i18n::t("notes.loading")
                                } else if !query.trim().is_empty() {
                                    crate::i18n::t("notes.empty_search")
                                } else {
                                    crate::i18n::t("notes.empty")
                                }),
                        )
                    })
                    .children(visible.iter().enumerate().map(|(ix, note)| {
                        let id = note.id.clone();
                        let active = self.selected.as_ref() == Some(&id);
                        let preview = note.preview();
                        div()
                            .id(("saved-note", ix))
                            .role(Role::Button)
                            .aria_label(note.title.clone())
                            .aria_selected(active)
                            .mb(px(2.))
                            .px(px(10.))
                            .py_2()
                            .rounded_md()
                            .text_color(content(0.8))
                            .hover(|style| style.bg(content(0.05)))
                            .when(active, |d| d.bg(content(0.1)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(11.))
                                    .text_color(content(0.45))
                                    .child(div().flex_1().truncate().when_some(
                                        note.project_name(),
                                        |d, name| {
                                            d.child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(self.project_mark(
                                                        note.source_cwd.as_deref().unwrap_or(""),
                                                        12.,
                                                    ))
                                                    .child(name),
                                            )
                                        },
                                    ))
                                    .child(relative_time(note.updated_at)),
                            )
                            .child(
                                div()
                                    .mt_1()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(content(1.))
                                    .child(note.title.clone()),
                            )
                            .when(!preview.is_empty(), |d| {
                                d.child(
                                    div()
                                        .mt_1()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(content(0.45))
                                        .child(preview),
                                )
                            })
                            .when(!note.tags.is_empty(), |d| {
                                d.child(
                                    div()
                                        .mt_1p5()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .overflow_hidden()
                                        .children(note.tags.iter().take(3).map(|tag| {
                                            div()
                                                .max_w(px(96.))
                                                .truncate()
                                                .rounded_sm()
                                                .bg(content(0.08))
                                                .px_1p5()
                                                .py(px(2.))
                                                .text_size(px(10.))
                                                .text_color(content(0.55))
                                                .child(format!("#{tag}"))
                                        }))
                                        .when(note.tags.len() > 3, |d| {
                                            d.child(
                                                div()
                                                    .text_size(px(10.))
                                                    .text_color(content(0.4))
                                                    .child(format!("+{}", note.tags.len() - 3)),
                                            )
                                        }),
                                )
                            })
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.select(id.clone(), cx)),
                            )
                    })),
            )
            .child(
                div()
                    .id("resize-notes-list")
                    .role(Role::Splitter)
                    .aria_label(crate::i18n::t("notes.resize_list"))
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(px(-3.))
                    .w(px(6.))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .hover(|style| style.bg(content(0.1)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                            if event.click_count == 2 {
                                this.list_width = 280.;
                            } else {
                                this.resize = Some((event.position.x.as_f32(), this.list_width));
                            }
                            cx.notify();
                        }),
                    ),
            );
        let detail = if let Some(note) = self.draft(cx) {
            self.detail(note, cx)
        } else {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .text_size(px(13.))
                .text_color(content(0.45))
                .child(icon("note", 24.))
                .child(crate::i18n::t("notes.select_note"))
                .into_any_element()
        };
        div()
            .id("notes-view")
            .role(Role::Region)
            .aria_label(crate::i18n::t("app_view.notes"))
            .size_full()
            .flex()
            .flex_col()
            .text_color(content(1.))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if key == "enter"
                    && this.title.focus_handle(cx).is_focused(window)
                    && !this.title.read(cx).is_composing()
                {
                    this.flush(cx);
                    window.focus(&this.query.focus_handle(cx), cx);
                    cx.stop_propagation();
                } else if key == "escape" {
                    if this.project_open {
                        this.project_open = false;
                    } else {
                        if this.saved_or_next(|| Next::Close, cx) {
                            cx.emit(Event::Close);
                        }
                    }
                    cx.stop_propagation();
                    cx.notify();
                } else if (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
                    && key == "s"
                {
                    this.flush(cx);
                    cx.stop_propagation();
                } else if (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
                    && key == "n"
                {
                    this.create(window, cx);
                    cx.stop_propagation();
                } else if key == "backspace"
                    && this.tag.focus_handle(cx).is_focused(window)
                    && this.tag.read(cx).content.is_empty()
                    && let Some(tag) = this.draft(cx).and_then(|note| note.tags.last().cloned())
                {
                    this.remove_tag(&tag, cx);
                }
            }))
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    if let Some((start, width)) = this.resize {
                        this.list_width = (width + event.position.x.as_f32() - start).clamp(
                            240.,
                            420_f32
                                .min(window.viewport_size().width.as_f32() * 0.5)
                                .max(240.),
                        );
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.resize = None),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.resize = None),
            )
            .child(div().flex_1().min_h_0().flex().child(list).child(detail))
            .when_some(self.error.clone(), |d, error| {
                d.child(
                    div()
                        .id("note-error")
                        .role(Role::Alert)
                        .flex_shrink_0()
                        .px_4()
                        .py_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(12.))
                        .text_color(gpui::rgb(0xf87171))
                        .child(div().flex_1().child(error))
                        .child(
                            div()
                                .id("retry-note-save")
                                .role(Role::Button)
                                .aria_label(crate::i18n::t("notes.retry_save"))
                                .underline()
                                .child(crate::i18n::t("common.retry"))
                                .on_click(cx.listener(|this, _, _, cx| this.flush(cx))),
                        ),
                )
            })
            .when(self.project_open, |d| d.child(self.project_picker(cx)))
    }
}

fn project_name(path: &str) -> String {
    monocode_core::files::leaf_name(path)
}
fn relative_time(at: i64) -> String {
    let seconds = (monocode_core::time::now_ms() as i64 - at).max(0) / 1000;
    match seconds {
        0..60 => crate::i18n::t("notes_ui.time_now").into(),
        60..3600 => crate::i18n::tf(
            "notes_ui.time_minutes",
            &[("count", &(seconds / 60).to_string())],
        ),
        3600..86400 => crate::i18n::tf(
            "notes_ui.time_hours",
            &[("count", &(seconds / 3600).to_string())],
        ),
        86400..604800 => crate::i18n::tf(
            "notes_ui.time_days",
            &[("count", &(seconds / 86400).to_string())],
        ),
        _ => chrono::DateTime::from_timestamp_millis(at)
            .map(|date| date.format("%-m月%-d日").to_string())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn ime_selection_survives_note_debounce_and_exit_until_commit(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;
        let dir = std::env::temp_dir().join(monocode_core::mono::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open_monocode(&dir.join("ime-notes.db")).unwrap(),
        ));
        locked(&store).unwrap().create_note(None).unwrap();
        let db = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(|cx| Notes::new(db, cx)))
                .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |notes, w, cx| {
                notes.type_for_test("old text", cx);
                notes.body.update(cx, |input, cx| {
                    input.replace_and_mark_text_in_range(Some(0..3), "xin", None, w, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        let body = || {
            locked(&store).unwrap().list_notes().unwrap()[0]
                .body
                .clone()
        };
        assert_eq!(body(), "old text");
        window
            .update(cx, |notes, w, cx| {
                assert!(notes.save_now(cx).is_err());
                assert_eq!(body(), "old text");
                notes.body.update(cx, |input, cx| {
                    input.replace_text_in_range(None, "新", w, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert_eq!(body(), "新 text");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn a_busy_store_delays_saving_and_navigation_instead_of_the_window(cx: &mut TestAppContext) {
        let dir =
            std::env::temp_dir().join(format!("notes-busy-{}", monocode_core::mono::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store: Database = std::sync::Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open_monocode(&dir.join("monocode.db")).unwrap(),
        ));
        let (first, second) = {
            let db = locked(&store).unwrap();
            (
                db.create_note(None).unwrap().id,
                db.create_note(None).unwrap().id,
            )
        };
        let db = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(|cx| Notes::new(db, cx)))
                .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |notes, _, cx| notes.select(first.clone(), cx))
            .unwrap();
        cx.run_until_parked();

        // Another thread of work has the store. Waiting for it here would
        // never return, because this test holds it.
        let busy = store.lock().unwrap();
        window
            .update(cx, |notes, _, cx| {
                assert!(!notes.dirty && notes.debounce.is_none());
                notes.type_for_test("typed while busy", cx);
                notes.select(second.clone(), cx);
                assert_eq!(notes.selected.as_ref(), Some(&first));
                assert!(notes.dirty && notes.error.is_none());
            })
            .unwrap();
        drop(busy);
        cx.run_until_parked();
        window
            .update(cx, |notes, _, _| {
                assert_eq!(notes.selected.as_ref(), Some(&second));
                assert!(!notes.dirty);
                assert!(notes.debounce.is_none());
            })
            .unwrap();
        let body = |id: &str| {
            let saved = locked(&store).unwrap().list_notes().unwrap();
            saved
                .into_iter()
                .find(|note| note.id == id)
                .map(|note| note.body)
        };
        assert_eq!(body(&first).as_deref(), Some("typed while busy"));

        let busy = store.lock().unwrap();
        window
            .update(cx, |notes, window, cx| {
                notes.delete(cx);
                assert_eq!(notes.selected.as_ref(), Some(&second));
                // The latest request wins.
                notes.create(window, cx);
            })
            .unwrap();
        drop(busy);
        cx.run_until_parked();
        window
            .update(cx, |notes, _, _| {
                assert_eq!(notes.notes.len(), 3);
                assert_ne!(notes.selected.as_ref(), Some(&second));
            })
            .unwrap();
        std::fs::remove_dir_all(dir).ok();
    }
}
