//! The file pane a review opens beside the chat (FilePane.tsx with
//! SurfaceTabs.tsx), holding files, Changes and commit tabs. WorkingTreeDiff.tsx and
//! CommitDiff.tsx load groups of files off the UI thread and
//! build each diff there too; the view only lays out rows.
use crate::{
    diff_view::{DiffEvent, DiffFile, DiffView},
    file_editor::{FileEditor, FileEvent},
    git_status::{GitChanged, ProjectGit},
    pane_motion::PaneReveal,
    popover::{Anchor, Menu, MenuAction, MenuEvent, menu_popover},
    right_panel::{RED_400, selection, spinner, stroke},
    theme::*,
};
use gpui::{
    AnyElement, Bounds, Context, CursorStyle, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Role,
    ScrollHandle, SharedString, Subscription, Task, Window, div, prelude::*, px, rgb,
};
use monocode_core::{
    diff,
    scm::{self, ChangedFile, FileDiff, FileDiffVersion, StageBase},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

const REVIEW_BATCH: usize = 16;
const MAX_CACHED_SOURCES: usize = 8;
const MAX_CACHED_TEXT_BYTES: usize = 32 * 1024 * 1024;

/// A review tab as the workspace saves it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum ReviewTab {
    File {
        cwd: String,
        path: String,
    },
    /// Working-tree changes, one side when opened from a sidebar section.
    Changes {
        cwd: String,
        path: Option<String>,
        staged: Option<bool>,
    },
    Commit {
        cwd: String,
        sha: String,
        short_sha: String,
        subject: String,
    },
    /// SessionChangesDiff: a session's recorded turn, focused on one file.
    Session {
        cwd: String,
        session: i64,
        path: Option<String>,
    },
}
impl ReviewTab {
    /// SurfaceTabs's `surfaceTabPresentation`.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::File { path, .. } => std::path::Path::new(path)
                .file_name()
                .map_or_else(|| path.clone(), |p| p.to_string_lossy().into_owned()),
            Self::Changes {
                path: Some(path), ..
            } => std::path::Path::new(path)
                .file_name()
                .map_or_else(|| path.clone(), |p| p.to_string_lossy().into_owned()),
            Self::Changes { staged, .. } => {
                if *staged == Some(true) {
                    crate::i18n::t("docs.staged_changes").into()
                } else {
                    crate::i18n::t("docs.changes").into()
                }
            }
            Self::Commit {
                short_sha, subject, ..
            } => {
                let subject = subject.trim();
                if subject.is_empty() {
                    short_sha.clone()
                } else {
                    subject.into()
                }
            }
            Self::Session { .. } => crate::i18n::t("docs.session_changes").into(),
        }
    }
    /// `editorTabKey`: one Changes tab per checkout and side, one per commit.
    pub(crate) fn same_tab(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File { path: a, .. }, Self::File { path: b, .. }) => a == b,
            (
                Self::Changes {
                    cwd: a,
                    staged: x,
                    path: p,
                },
                Self::Changes {
                    cwd: b,
                    staged: y,
                    path: q,
                },
            ) => a == b && p == q && (x == y || x.is_none() || y.is_none()),
            (Self::Commit { cwd: a, sha: x, .. }, Self::Commit { cwd: b, sha: y, .. }) => {
                a == b && x == y
            }
            (
                Self::Session {
                    cwd: a, session: x, ..
                },
                Self::Session {
                    cwd: b, session: y, ..
                },
            ) => a == b && x == y,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ReviewState {
    pub tabs: Vec<ReviewTab>,
    pub active: usize,
    /// The pane's share of the split.
    pub ratio: f32,
    /// The chat beside it was closed; the review fills the card.
    pub chat_hidden: bool,
}

pub(crate) enum ReviewEvent {
    Changed,
    Comment(String),
    DragPane(Point<Pixels>),
    /// Pulling a single file tab out of the tab strip to split it onto a pane edge.
    DragTab(usize, Point<Pixels>),
    /// The last tab closed.
    Empty,
    WordWrap(bool),
}

/// Live tab payload transferred between `ReviewPane`s without recreating a dirty editor.
pub(crate) struct DetachedReviewTab {
    pub(crate) tab: ReviewTab,
    pub(crate) editor: Option<Entity<FileEditor>>,
    pub(crate) editor_mode: bool,
}

#[derive(Clone)]
struct Loaded {
    version: Option<FileDiffVersion>,
    diff: Arc<FileDiff>,
    /// What the index held for `diff`; staging a hunk is refused otherwise.
    base: Option<StageBase>,
    unified: Option<Arc<Vec<diff::Block>>>,
    additions: u32,
    deletions: u32,
    error: Option<String>,
}

/// One tab's files and diffs.
struct Source {
    tab: ReviewTab,
    view: Entity<DiffView>,
    editor: Option<Entity<FileEditor>>,
    editor_mode: bool,
    _editor_events: Option<Subscription>,
    files: Option<Vec<ChangedFile>>,
    error: Option<String>,
    loaded: HashMap<String, Arc<Loaded>>,
    generation: Arc<AtomicU64>,
    complete: bool,
    loading: bool,
    refresh_pending: bool,
    viewport_pending: bool,
    versions: Option<HashMap<String, FileDiffVersion>>,
    _tasks: Vec<Task<()>>,
    _events: Subscription,
}
impl Source {
    fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self._tasks.clear();
        self.loading = false;
        self.refresh_pending = false;
        self.viewport_pending = false;
    }
}

/// Closed diff tabs retain their models, viewport and completed highlights.
/// Editors are deliberately excluded, so no dirty document is kept here.
#[derive(Default)]
pub(crate) struct ReviewCache {
    sources: VecDeque<CachedSource>,
}
struct CachedSource {
    tab: ReviewTab,
    view: Entity<DiffView>,
    files: Option<Vec<ChangedFile>>,
    loaded: HashMap<String, Arc<Loaded>>,
    complete: bool,
    text_bytes: usize,
}
#[derive(Default)]
struct ReviewOwners(Vec<gpui::WeakEntity<ProjectGit>>);
impl gpui::Global for ReviewOwners {}

/// Called by the idle memory trimmer. Drop only closed tabs, never the
/// visible view or an editor with unsaved changes.
pub(crate) fn trim_idle(cx: &mut gpui::App) {
    let owners = &mut cx.default_global::<ReviewOwners>().0;
    owners.retain(|owner| owner.upgrade().is_some());
    for weak in owners.clone() {
        if let Some(owner) = weak.upgrade() {
            owner.update(cx, |git, _| git.review_cache.sources.clear());
        }
    }
}

fn loaded_bytes(loaded: &Loaded) -> usize {
    use std::mem::size_of;
    let mut bytes = size_of::<Loaded>()
        + size_of::<FileDiff>()
        + loaded.diff.original.capacity()
        + loaded.diff.current.capacity();
    if let Some(blocks) = &loaded.unified {
        bytes += blocks.capacity() * size_of::<diff::Block>();
        for block in blocks.iter() {
            bytes += size_of::<Vec<Vec<crate::syntax::HighlightSpan>>>();
            for line in block.lines() {
                // DiffView owns rows both in its body cache and flattened
                // list. Estimate a syntax span per eight bytes, plus the
                // per-line vector even when the line has no tokens.
                bytes += size_of::<diff::Line>()
                    + line.text.capacity()
                    + 2 * 6 * size_of::<usize>()
                    + size_of::<f32>()
                    + size_of::<Vec<crate::syntax::HighlightSpan>>()
                    + line.text.len().div_ceil(8) * size_of::<crate::syntax::HighlightSpan>();
            }
        }
    }
    bytes
}

impl ReviewCache {
    fn matches(a: &ReviewTab, b: &ReviewTab) -> bool {
        match (a, b) {
            (
                ReviewTab::Changes {
                    cwd: a, staged: x, ..
                },
                ReviewTab::Changes {
                    cwd: b, staged: y, ..
                },
            ) => a == b && x == y,
            (
                ReviewTab::Commit { cwd: a, sha: x, .. },
                ReviewTab::Commit { cwd: b, sha: y, .. },
            ) => a == b && x == y,
            _ => false,
        }
    }
    fn take(&mut self, tab: &ReviewTab) -> Option<CachedSource> {
        let ix = self
            .sources
            .iter()
            .position(|s| Self::matches(&s.tab, tab))?;
        self.sources.remove(ix)
    }
    fn remember(&mut self, source: &Source) {
        if source.editor.is_some() || source.files.is_none() || source.error.is_some() {
            return;
        }
        let text_bytes = source
            .loaded
            .iter()
            .map(|(id, loaded)| id.capacity() + loaded_bytes(loaded))
            .sum::<usize>()
            + source
                .files
                .iter()
                .flatten()
                .map(|f| {
                    std::mem::size_of::<ChangedFile>()
                        + std::mem::size_of::<DiffFile>()
                        + 2 * (f.relative.capacity() + f.path.capacity())
                        + f.status.capacity()
                })
                .sum::<usize>();
        self.sources.retain(|s| !Self::matches(&s.tab, &source.tab));
        if text_bytes > MAX_CACHED_TEXT_BYTES {
            return;
        }
        self.sources.push_back(CachedSource {
            tab: source.tab.clone(),
            view: source.view.clone(),
            files: source.files.clone(),
            loaded: source.loaded.clone(),
            complete: source.complete,
            text_bytes,
        });
        while self.sources.len() > MAX_CACHED_SOURCES
            || self.sources.iter().map(|s| s.text_bytes).sum::<usize>() > MAX_CACHED_TEXT_BYTES
        {
            self.sources.pop_front();
        }
    }
}

pub(crate) struct ReviewPane {
    diff_interest: Option<Arc<()>>,
    git: Entity<ProjectGit>,
    focus: FocusHandle,
    /// Bodies replaced before the next paint may still own keyboard focus.
    retiring_focus: Vec<FocusHandle>,
    pub(crate) state: ReviewState,
    sources: Vec<Source>,
    /// Search results share one replaceable file tab until it is pinned or edited.
    preview_path: Option<String>,
    visible: bool,
    closed: bool,
    deferred: bool,
    /// The deferred body fades from its first rendered frame.
    revealed: Option<PaneReveal>,
    hovered_tab: Option<usize>,
    pub(crate) pane_draggable: bool,
    tab_scroll: ScrollHandle,
    /// Tab animations: opening and closing file tabs, with each tab's last look.
    tab_motion: crate::tab_motion::TabMotion<String, ReviewTab>,
    tab_drag: Option<FileTabDrag>,
    skip_tab_click: bool,
    pending_close: Option<PendingClose>,
    /// The last stage or discard that failed, until the next one.
    action_error: Option<String>,
    menu: Option<(usize, Point<gpui::Pixels>, Entity<Menu>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}
struct PendingClose {
    target: usize,
    others: bool,
    flushing: HashSet<EntityId>,
    flushing_active: bool,
    prompted: bool,
    saving: bool,
}
struct FileTabDrag {
    from: usize,
    to: usize,
    origin: Pixels,
    origin_y: Pixels,
    offset: Pixels,
    bounds: Vec<Bounds<Pixels>>,
    active: bool,
}
impl EventEmitter<ReviewEvent> for ReviewPane {}
impl Drop for ReviewPane {
    fn drop(&mut self) {
        for source in &mut self.sources {
            source.cancel();
        }
    }
}

/// workingTreeDiffEntries: staged entries first, or just one side.
fn entries(files: &[ChangedFile], staged: Option<bool>) -> Vec<(String, bool, ChangedFile)> {
    let kinds: &[bool] = match staged {
        Some(true) => &[true],
        Some(false) => &[false],
        None => &[true, false],
    };
    let mut out = Vec::new();
    for &kind in kinds {
        for file in files {
            if (kind && file.staged) || (!kind && file.unstaged) {
                let id = format!(
                    "{}:{}",
                    if kind { "staged" } else { "unstaged" },
                    file.relative
                );
                out.push((id, kind, file.clone()));
            }
        }
    }
    out
}

/// SessionChangesDiff's list: the recorded turn's files, as a commit lists them.
type Listed = (Vec<ChangedFile>, Option<HashMap<String, FileDiffVersion>>);
fn session_files(cwd: &str, session: i64) -> Result<Listed, String> {
    let store =
        monocode_core::checkpoint::store().ok_or(crate::i18n::t("docs.session_unavailable"))?;
    let status = store.exclusive(|s| s.status(&session.to_string(), cwd))?;
    Ok((
        status
            .files
            .into_iter()
            .map(|f| ChangedFile {
                path: f.path,
                relative: f.relative,
                status: f.status,
                additions: f.additions,
                deletions: f.deletions,
                staged: false,
                unstaged: true,
            })
            .collect(),
        None,
    ))
}
fn session_file_diffs(
    cwd: &str,
    session: i64,
    requests: &[(String, bool)],
) -> Vec<Result<(FileDiff, Option<StageBase>), String>> {
    let paths: Vec<_> = requests.iter().map(|(path, _)| path.as_str()).collect();
    let results = monocode_core::checkpoint::store()
        .ok_or_else(|| crate::i18n::t("docs.session_unavailable").to_string())
        .and_then(|s| s.file_diffs(&session.to_string(), cwd, &paths));
    match results {
        Ok(files) => files
            .into_iter()
            .map(|diff| diff.map(|d| (d, None)))
            .collect(),
        Err(error) => vec![Err(error); requests.len()],
    }
}

impl ReviewPane {
    pub(crate) fn new(git: Entity<ProjectGit>, state: ReviewState, cx: &mut Context<Self>) -> Self {
        let owners = &mut cx.default_global::<ReviewOwners>().0;
        owners.retain(|owner| owner.upgrade().is_some());
        let weak = git.downgrade();
        if !owners.contains(&weak) {
            owners.push(weak);
        }
        let subscriptions = vec![
            cx.subscribe(&git, |this, _, _: &GitChanged, cx| {
                this.refresh(cx);
            }),
            cx.observe_global::<crate::settings::Preferences>(|this, cx| {
                let editor_mode = cx.global::<crate::settings::Preferences>().diff_view == "editor";
                if this.sources.get(this.state.active).is_some_and(|source| {
                    matches!(source.tab, ReviewTab::Changes { path: Some(_), .. })
                        && source.editor_mode != editor_mode
                }) {
                    this.remember_body_focus(cx);
                }
                for source in &mut this.sources {
                    if matches!(source.tab, ReviewTab::Changes { path: Some(_), .. }) {
                        source.editor_mode = editor_mode;
                        if !editor_mode && let Some(editor) = &source.editor {
                            editor.update(cx, |e, cx| e.set_visible(false, cx));
                        }
                    }
                }
                this.load_active(cx);
                cx.notify();
            }),
        ];
        let mut this = Self {
            diff_interest: None,
            git,
            focus: cx.focus_handle(),
            retiring_focus: Vec::new(),
            state: ReviewState {
                ratio: if state.ratio > 0.05 { state.ratio } else { 0.5 },
                ..state
            },
            sources: Vec::new(),
            preview_path: None,
            visible: false,
            closed: false,
            deferred: false,
            revealed: None,
            hovered_tab: None,
            pane_draggable: false,
            tab_scroll: ScrollHandle::new(),
            tab_motion: Default::default(),
            tab_drag: None,
            skip_tab_click: false,
            pending_close: None,
            action_error: None,
            menu: None,
            _subscriptions: subscriptions,
        };
        let tabs = this.state.tabs.clone();
        for tab in tabs {
            let source = this.source(tab, cx);
            this.sources.push(source);
        }
        this.state.active = this.state.active.min(this.sources.len().saturating_sub(1));
        this
    }
    pub(crate) fn new_with_detached(
        git: Entity<ProjectGit>,
        detached: DetachedReviewTab,
        chat_hidden: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::new(
            git,
            ReviewState {
                tabs: Vec::new(),
                active: 0,
                ratio: 0.5,
                chat_hidden,
            },
            cx,
        );
        let source = this.source_from_detached(detached, cx);
        this.sources.push(source);
        this.state.active = 0;
        this.sync_state();
        this.load_active(cx);
        this
    }
    fn source_from_detached(
        &mut self,
        detached: DetachedReviewTab,
        cx: &mut Context<Self>,
    ) -> Source {
        let view = cx.new(DiffView::new);
        let events = cx.subscribe(&view, |this, view, event: &DiffEvent, cx| {
            let Some(ix) = this.sources.iter().position(|s| s.view == view) else {
                return;
            };
            this.diff_event(ix, event, cx);
        });
        let editor_events = detached.editor.as_ref().map(|editor| {
            cx.subscribe(editor, |this, editor, event: &FileEvent, cx| {
                this.handle_editor_event(editor, event, cx);
            })
        });
        Source {
            editor_mode: detached.editor_mode,
            editor: detached.editor,
            _editor_events: editor_events,
            tab: detached.tab,
            view,
            files: None,
            error: None,
            loaded: HashMap::new(),
            generation: Arc::new(AtomicU64::new(0)),
            complete: false,
            loading: false,
            refresh_pending: false,
            viewport_pending: false,
            versions: None,
            _tasks: Vec::new(),
            _events: events,
        }
    }
    /// Removes tab `ix` while transferring its live `FileEditor` entity intact.
    /// Returns `None` if `ix` is out of range or is the pane's only tab.
    pub(crate) fn take_tab(
        &mut self,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<DetachedReviewTab> {
        if self.pending_close.is_some() || self.sources.len() <= 1 || ix >= self.sources.len() {
            return None;
        }
        if ix == self.state.active {
            self.remember_body_focus(cx);
        }
        let mut removed = self.sources.remove(ix);
        removed.cancel();
        if self.state.active >= ix && self.state.active > 0 {
            self.state.active -= 1;
        }
        self.hovered_tab = None;
        self.sync_state();
        self.load_active(cx);
        cx.emit(ReviewEvent::Changed);
        cx.notify();
        Some(DetachedReviewTab {
            tab: removed.tab,
            editor: removed.editor,
            editor_mode: removed.editor_mode,
        })
    }
    fn source(&mut self, tab: ReviewTab, cx: &mut Context<Self>) -> Source {
        let cached = self.git.update(cx, |git, _| git.review_cache.take(&tab));
        let view = cached
            .as_ref()
            .map_or_else(|| cx.new(DiffView::new), |s| s.view.clone());
        let events = cx.subscribe(&view, |this, view, event: &DiffEvent, cx| {
            let Some(ix) = this.sources.iter().position(|s| s.view == view) else {
                return;
            };
            this.diff_event(ix, event, cx);
        });
        let editor_mode = matches!(tab, ReviewTab::File { .. })
            || cx
                .try_global::<crate::settings::Preferences>()
                .is_none_or(|p| p.diff_view == "editor");
        let editor_path = match &tab {
            ReviewTab::File { path, .. } => Some((path, false)),
            ReviewTab::Changes {
                path: Some(path), ..
            } => Some((path, true)),
            _ => None,
        };
        let editor = if let Some((path, show_diff)) = editor_path {
            Some(cx.new(|cx| {
                let mut editor = if self.deferred || !editor_mode {
                    FileEditor::new_deferred(path.clone(), self.git.clone(), cx)
                } else {
                    FileEditor::new(path.clone(), self.git.clone(), cx)
                };
                editor.show_diff = show_diff;
                editor
            }))
        } else {
            None
        };
        let editor_events = editor.as_ref().map(|editor| {
            cx.subscribe(editor, |this, editor, event: &FileEvent, cx| {
                this.handle_editor_event(editor, event, cx);
            })
        });
        Source {
            editor_mode,
            editor,
            _editor_events: editor_events,
            tab,
            view,
            files: cached.as_ref().and_then(|s| s.files.clone()),
            error: None,
            loaded: cached
                .as_ref()
                .map_or_else(HashMap::new, |s| s.loaded.clone()),
            generation: Arc::new(AtomicU64::new(0)),
            complete: cached.is_some_and(|s| s.complete),
            loading: false,
            refresh_pending: false,
            viewport_pending: false,
            versions: None,
            _tasks: Vec::new(),
            _events: events,
        }
    }
    /// openChangesTab / openCommitTab: an existing tab takes the new focus.
    pub(crate) fn open(&mut self, tab: ReviewTab, cx: &mut Context<Self>) {
        self.remember_body_focus(cx);
        self.tab_drag = None;
        if matches!(&tab, ReviewTab::File { path, .. } if self.preview_path.as_ref() == Some(path))
        {
            self.preview_path = None;
        }
        if let Some(ix) = self.sources.iter().position(|s| s.tab.same_tab(&tab)) {
            let reload = !matches!(
                (&self.sources[ix].tab, &tab),
                (
                    ReviewTab::Changes { staged: a, .. },
                    ReviewTab::Changes { staged: b, .. }
                ) if a == b
            ) && matches!(tab, ReviewTab::Changes { .. } | ReviewTab::Session { .. });
            self.sources[ix].tab = tab;
            if reload {
                self.sources[ix].cancel();
                self.sources[ix].files = None;
                self.sources[ix].loaded.clear();
            }
            self.state.active = ix;
        } else {
            let source = self.source(tab, cx);
            self.sources.push(source);
            self.state.active = self.sources.len() - 1;
        }
        self.state.chat_hidden = self.state.chat_hidden && !self.sources.is_empty();
        self.sync_state();
        self.load_active(cx);
        cx.emit(ReviewEvent::Changed);
        cx.notify();
    }
    /// Single-clicked search matches reuse a clean preview; explicit opens pin it.
    pub(crate) fn open_file(&mut self, tab: ReviewTab, pin: bool, cx: &mut Context<Self>) {
        let ReviewTab::File { path, .. } = &tab else {
            self.open(tab, cx);
            return;
        };
        if pin {
            self.open(tab, cx);
            return;
        }
        self.remember_body_focus(cx);
        let path = path.clone();
        let existing = self.sources.iter().any(|source| source.tab.same_tab(&tab));
        let keep_preview = self.preview_path.as_ref() == Some(&path)
            && !self.sources.iter().any(|source| {
                source.tab.same_tab(&tab)
                    && source
                        .editor
                        .as_ref()
                        .is_some_and(|editor| editor.read(cx).dirty)
            });
        if !existing
            && let Some(preview) = self.preview_path.take()
            && let Some(ix) = self.sources.iter().position(
                |source| matches!(&source.tab, ReviewTab::File { path, .. } if path == &preview),
            )
            && self.pending_close.is_none()
            && !self.sources[ix]
                .editor
                .as_ref()
                .is_some_and(|editor| editor.read(cx).dirty)
        {
            let mut removed = self.sources.remove(ix);
            removed.cancel();
            if self.state.active >= ix && self.state.active > 0 {
                self.state.active -= 1;
            }
            self.hovered_tab = None;
        }
        self.open(tab, cx);
        // Selecting a permanent tab must not make it replaceable again.
        if !existing || keep_preview {
            self.preview_path = Some(path);
        }
        cx.notify();
    }
    fn handle_editor_event(
        &mut self,
        editor: Entity<FileEditor>,
        event: &FileEvent,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, FileEvent::Dirty) {
            let editor = editor.read(cx);
            if editor.dirty && self.preview_path.as_ref() == Some(&editor.path) {
                self.preview_path = None;
            }
        }
        if let FileEvent::AddToChat(text) = event {
            cx.emit(ReviewEvent::Comment(text.clone()));
        }
        if let FileEvent::WordWrap(wrap) = event {
            cx.emit(ReviewEvent::WordWrap(*wrap));
        }
        if matches!(
            event,
            FileEvent::Saved | FileEvent::SaveFailed | FileEvent::DraftCopyFinished
        ) {
            self.handle_close_editor_event(&editor, event, cx);
        }
        cx.notify();
    }
    fn closing_target_contains(&self, editor: &Entity<FileEditor>) -> bool {
        let Some(pending) = &self.pending_close else {
            return false;
        };
        self.sources
            .iter()
            .enumerate()
            .filter(|(ix, _)| {
                if pending.others {
                    *ix != pending.target
                } else {
                    *ix == pending.target
                }
            })
            .any(|(_, s)| s.editor.as_ref() == Some(editor))
    }
    fn handle_close_editor_event(
        &mut self,
        editor: &Entity<FileEditor>,
        event: &FileEvent,
        cx: &mut Context<Self>,
    ) {
        let id = editor.entity_id();
        let is_target = self
            .pending_close
            .as_ref()
            .is_some_and(|pending| pending.flushing.contains(&id))
            || self.closing_target_contains(editor);
        if !is_target {
            return;
        }
        let Some(pending) = self.pending_close.as_mut() else {
            return;
        };
        if pending.flushing_active {
            if editor.read(cx).docx_flush_in_flight() {
                return;
            }
            pending.flushing.remove(&id);
            if pending.flushing.is_empty() {
                pending.flushing_active = false;
                if self.closing_editors(cx).is_empty() {
                    self.approve_close(cx);
                }
            }
            return;
        }
        if pending.prompted {
            return;
        }
        if pending.saving {
            if matches!(event, FileEvent::SaveFailed | FileEvent::DraftCopyFinished) {
                self.pending_close = None;
                return;
            }
            if matches!(event, FileEvent::Saved) && self.closing_editors(cx).is_empty() {
                self.approve_close(cx);
            }
        }
    }
    fn begin_close(&mut self, target: usize, others: bool, cx: &mut Context<Self>) {
        if self.pending_close.is_some() || target >= self.sources.len() {
            return;
        }
        self.tab_drag = None;
        self.pending_close = Some(PendingClose {
            target,
            others,
            flushing: HashSet::new(),
            flushing_active: true,
            prompted: false,
            saving: false,
        });
        let editors = self.closing_editors(cx);
        if editors.is_empty() {
            self.approve_close(cx);
            return;
        }
        if let Some(pending) = self.pending_close.as_mut() {
            pending.flushing = editors.iter().map(Entity::entity_id).collect();
        }
        for editor in &editors {
            editor.update(cx, |e, cx| e.flush_docx_autosave(cx));
        }
        let in_flight: HashSet<EntityId> = editors
            .iter()
            .filter(|e| e.read(cx).docx_flush_in_flight())
            .map(Entity::entity_id)
            .collect();
        if let Some(pending) = self.pending_close.as_mut() {
            pending.flushing = in_flight;
            if pending.flushing.is_empty() {
                pending.flushing_active = false;
                if self.closing_editors(cx).is_empty() {
                    self.approve_close(cx);
                    return;
                }
            }
        }
        cx.notify();
    }
    pub(crate) fn close_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.begin_close(ix, false, cx);
    }
    fn remove_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.sources.len() {
            return;
        }
        // The last tab's files stay on screen while the pane slides away;
        // the shell drops the pane once it has gone.
        if self.sources.len() == 1 {
            self.preview_path = None;
            self.hovered_tab = None;
            cx.emit(ReviewEvent::Empty);
            return;
        }
        if ix == self.state.active {
            self.remember_body_focus(cx);
        }
        let mut removed = self.sources.remove(ix);
        removed.cancel();
        self.git
            .update(cx, |git, _| git.review_cache.remember(&removed));
        if self.state.active >= ix && self.state.active > 0 {
            self.state.active -= 1;
        }
        self.hovered_tab = None;
        self.sync_state();
        self.load_active(cx);
        cx.emit(ReviewEvent::Changed);
        cx.notify();
    }
    pub(crate) fn close_active(&mut self, cx: &mut Context<Self>) {
        self.close_tab(self.state.active, cx);
    }
    fn close_others(&mut self, keep: usize, cx: &mut Context<Self>) {
        self.begin_close(keep, true, cx);
    }
    fn remove_others(&mut self, keep: usize, cx: &mut Context<Self>) {
        if keep >= self.sources.len() {
            return;
        }
        if keep != self.state.active {
            self.remember_body_focus(cx);
        }
        let source = self.sources.remove(keep);
        for mut removed in self.sources.drain(..) {
            removed.cancel();
            self.git
                .update(cx, |git, _| git.review_cache.remember(&removed));
        }
        self.sources.push(source);
        self.state.active = 0;
        self.sync_state();
        cx.emit(ReviewEvent::Changed);
        cx.notify();
    }
    pub(crate) fn unsaved_files(&self, cx: &gpui::App) -> bool {
        self.sources
            .iter()
            .filter_map(|s| s.editor.as_ref())
            .any(|e| e.read(cx).needs_close_confirmation(cx))
    }
    fn closing_editors(&self, cx: &gpui::App) -> Vec<Entity<FileEditor>> {
        let Some(pending) = &self.pending_close else {
            return Vec::new();
        };
        self.sources
            .iter()
            .enumerate()
            .filter(|(ix, _)| {
                if pending.others {
                    *ix != pending.target
                } else {
                    *ix == pending.target
                }
            })
            .filter_map(|(_, s)| s.editor.clone())
            .filter(|e| e.read(cx).needs_close_confirmation(cx))
            .collect()
    }
    fn approve_close(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_close.take() {
            if pending.others {
                self.remove_others(pending.target, cx);
            } else {
                self.remove_tab(pending.target, cx);
            }
        }
    }
    fn prompt_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_close.as_mut() else {
            return;
        };
        if pending.flushing_active || pending.prompted || pending.saving {
            return;
        }
        let editors = self.closing_editors(cx);
        if editors.is_empty() {
            self.approve_close(cx);
            return;
        }
        if let Some(pending) = self.pending_close.as_mut() {
            pending.prompted = true;
        }
        let names = editors
            .iter()
            .map(|e| {
                std::path::Path::new(&e.read(cx).path)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>()
            .join(", ");
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &crate::i18n::tf("docs.save_changes_confirm", &[("names", &names)]),
            Some(crate::i18n::t("docs.unsaved_lost")),
            &[
                crate::i18n::t("common.save"),
                crate::i18n::t("docs.discard"),
                crate::i18n::t("common.cancel"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.pending_close.is_none() {
                    return;
                }
                match answer {
                    Ok(0) => {
                        let editors = this.closing_editors(cx);
                        if editors.is_empty() {
                            this.approve_close(cx);
                        } else {
                            if let Some(pending) = this.pending_close.as_mut() {
                                pending.prompted = false;
                                pending.saving = true;
                            }
                            for editor in editors {
                                editor.update(cx, |e, cx| e.save(cx));
                            }
                            if this.pending_close.is_some() {
                                let remaining = this.closing_editors(cx);
                                if remaining.is_empty() {
                                    this.approve_close(cx);
                                } else if !remaining
                                    .iter()
                                    .any(|e| e.read(cx).docx_flush_in_flight())
                                {
                                    this.pending_close = None;
                                    this.focus_active(window, cx);
                                }
                            }
                        }
                    }
                    Ok(1) => {
                        let editors = this.closing_editors(cx);
                        if editors.iter().any(|e| e.read(cx).is_close_busy()) {
                            this.pending_close = None;
                            this.focus_active(window, cx);
                        } else if editors
                            .iter()
                            .all(|e| e.update(cx, |editor, _| editor.discard_docx_autosave()))
                        {
                            this.approve_close(cx);
                        } else {
                            this.pending_close = None;
                            this.focus_active(window, cx);
                        }
                    }
                    _ => {
                        this.pending_close = None;
                        this.focus_active(window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
    /// Whether `tab`'s file is open here with edits not yet on disk.
    pub(crate) fn has_unsaved(&self, tab: &ReviewTab, cx: &gpui::App) -> bool {
        self.sources
            .iter()
            .filter(|source| source.tab.same_tab(tab))
            .filter_map(|source| source.editor.as_ref())
            .any(|editor| editor.read(cx).dirty)
    }
    pub(crate) fn active_editor(&self) -> Option<Entity<FileEditor>> {
        self.sources
            .get(self.state.active)
            .and_then(|s| s.editor.clone())
    }
    pub(crate) fn navigate_file(&mut self, line: usize, column: usize, cx: &mut Context<Self>) {
        if let Some(editor) = self
            .sources
            .get(self.state.active)
            .and_then(|s| s.editor.clone())
        {
            editor.update(cx, |editor, cx| editor.navigate(line, column, cx));
        }
    }
    pub(crate) fn focus_active(&self, window: &mut Window, cx: &mut gpui::App) {
        // Keep workspace shortcuts reachable while the active body is loading,
        // deferred or showing an error. Rendering hands focus to a ready body.
        window.focus(&self.focus, cx);
    }
    pub(crate) fn contains_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.focus.contains_focused(window, cx)
    }
    fn remember_body_focus(&mut self, cx: &gpui::App) {
        if let Some(source) = self.sources.get(self.state.active) {
            for handle in std::iter::once(source.view.focus_handle(cx))
                .chain(source.editor.as_ref().map(|editor| editor.focus_handle(cx)))
            {
                if !self
                    .retiring_focus
                    .iter()
                    .any(|existing| existing == &handle)
                {
                    self.retiring_focus.push(handle);
                }
            }
        }
    }
    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.sources.len() && ix != self.state.active {
            self.remember_body_focus(cx);
            self.state.active = ix;
            self.sync_state();
            self.load_active(cx);
            cx.emit(ReviewEvent::Changed);
            cx.notify();
        }
    }
    fn sync_state(&mut self) {
        self.state.tabs = self.sources.iter().map(|s| s.tab.clone()).collect();
        if self.preview_path.as_ref().is_some_and(|preview| {
            !self.sources.iter().any(
                |source| matches!(&source.tab, ReviewTab::File { path, .. } if path == preview),
            )
        }) {
            self.preview_path = None;
        }
    }

    fn start_tab_drag(&mut self, ix: usize, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if self.pending_close.is_some() {
            return;
        }
        self.skip_tab_click = false;
        self.select(ix, cx);
        let bounds: Vec<_> = (0..self.sources.len())
            .filter_map(|ix| self.tab_scroll.bounds_for_item(ix))
            .collect();
        if bounds.len() != self.sources.len() {
            return;
        }
        self.tab_drag = Some(FileTabDrag {
            from: ix,
            to: ix,
            origin: event.position.x,
            origin_y: event.position.y,
            offset: px(0.),
            bounds,
            active: false,
        });
    }
    fn move_tab_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.tab_drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.tab_drag = None;
            cx.notify();
            return;
        }
        // Pulling a file tab vertically off the tab strip starts a split-pane drag.
        if self.pane_draggable && (event.position.y - drag.origin_y).abs() > px(26.) {
            let from = drag.from;
            self.tab_drag = None;
            self.skip_tab_click = true;
            cx.emit(ReviewEvent::DragTab(from, event.position));
            cx.notify();
            return;
        }
        let delta = event.position.x - drag.origin;
        if !drag.active && delta.abs() < px(4.) {
            return;
        }
        drag.active = true;
        let start = drag.bounds[drag.from].left();
        drag.offset = delta.clamp(
            drag.bounds[0].left() - start,
            drag.bounds.last().unwrap().left() - start,
        );
        drag.to = drag
            .bounds
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                (a.left() - start - drag.offset)
                    .abs()
                    .partial_cmp(&(b.left() - start - drag.offset).abs())
                    .unwrap()
            })
            .map_or(drag.from, |(ix, _)| ix);
        cx.notify();
    }
    fn finish_tab_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.tab_drag.take() else {
            return;
        };
        self.skip_tab_click = drag.active;
        if drag.active
            && drag.from != drag.to
            && drag.from < self.sources.len()
            && drag.to < self.sources.len()
        {
            let source = self.sources.remove(drag.from);
            self.sources.insert(drag.to, source);
            self.state.active = drag.to;
            self.hovered_tab = None;
            self.sync_state();
            cx.emit(ReviewEvent::Changed);
        }
        cx.notify();
    }
    fn tab_shift(&self, ix: usize) -> Pixels {
        let Some(drag) = self.tab_drag.as_ref().filter(|d| d.active) else {
            return px(0.);
        };
        if ix == drag.from {
            drag.offset
        } else if drag.from < ix && ix <= drag.to {
            drag.bounds[ix - 1].left() - drag.bounds[ix].left()
        } else if drag.to <= ix && ix < drag.from {
            drag.bounds[ix + 1].left() - drag.bounds[ix].left()
        } else {
            px(0.)
        }
    }
    pub(crate) fn set_deferred(&mut self, deferred: bool, cx: &mut Context<Self>) {
        if self.deferred != deferred {
            if deferred {
                self.diff_interest = None;
                self.remember_body_focus(cx);
            }
            if self.deferred {
                self.revealed = (!cx.reduce_motion()).then(PaneReveal::default);
            }
            self.deferred = deferred;
            if !deferred {
                self.load_active(cx);
            }
            cx.notify();
        }
    }
    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let was = self.visible;
        self.visible = visible;
        if !visible {
            self.diff_interest = None;
        }
        if !visible && was {
            for source in &mut self.sources {
                source.cancel();
            }
        }
        for (ix, source) in self.sources.iter_mut().enumerate() {
            if ix != self.state.active && source.loading {
                source.cancel();
            }
            if let Some(editor) = &source.editor {
                editor.update(cx, |e, cx| {
                    e.set_visible(
                        source.editor_mode && visible && !self.deferred && ix == self.state.active,
                        cx,
                    )
                });
            }
        }
        if visible && !was {
            self.load_active(cx);
        }
    }
    pub(crate) fn cache_closed(&mut self, cx: &mut Context<Self>) {
        self.diff_interest = None;
        self.closed = true;
        self.visible = false;
        for source in &mut self.sources {
            source.cancel();
            if let Some(editor) = &source.editor {
                editor.update(cx, |editor, cx| editor.set_visible(false, cx));
            }
            self.git
                .update(cx, |git, _| git.review_cache.remember(source));
        }
    }
    /// Focus and Git changes reread the working tree; commits never change.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.visible
            && let Some(source) = self.sources.get(self.state.active)
            && matches!(
                source.tab,
                ReviewTab::Changes { .. } | ReviewTab::Session { .. }
            )
        {
            self.load_active(cx);
        }
    }

    fn load_active(&mut self, cx: &mut Context<Self>) {
        self.load_review(false, cx);
    }

    fn load_review(&mut self, viewport_only: bool, cx: &mut Context<Self>) {
        // The editor preference also defaults to true on an all-files tab,
        // which has no editor. Track the actual visible body.
        let project = self.git.read(cx);
        self.diff_interest = self.sources.get(self.state.active).and_then(|source| {
            let changes =
                matches!(&source.tab,ReviewTab::Changes{cwd,..} if cwd==project.project());
            let editor = source.editor_mode && source.editor.is_some();
            (self.visible && !self.deferred && changes && !editor)
                .then(|| project.diff_interest.clone())
        });
        if !self.visible || self.deferred {
            return;
        }
        for (ix, source) in self.sources.iter_mut().enumerate() {
            if ix != self.state.active && source.loading {
                source.cancel();
            }
            if let Some(editor) = &source.editor {
                editor.update(cx, |e, cx| {
                    e.set_visible(
                        source.editor_mode && self.visible && ix == self.state.active,
                        cx,
                    )
                });
            }
        }
        let ix = self.state.active;
        let Some(source) = self.sources.get_mut(ix) else {
            return;
        };
        if source.editor_mode && source.editor.is_some() {
            return;
        }
        if source.complete && matches!(source.tab, ReviewTab::Commit { .. }) {
            return;
        }
        if source.loading {
            source.viewport_pending |= viewport_only;
            source.refresh_pending |= !viewport_only;
            return;
        }
        let cached = viewport_only.then(|| source.files.clone().map(|files| (files, source.versions.clone()))).flatten();
        if viewport_only && cached.is_none() {
            return;
        }
        source.loading = true;
        let generation = source.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let tab = source.tab.clone();
        let counter = source.generation.clone();
        let known_index = match &tab {
            ReviewTab::Changes { cwd, .. } if self.git.read(cx).project() == cwd => {
                self.git.read(cx).index.clone()
            }
            _ => None,
        };
        let list = cx.background_executor().spawn({
            let tab = tab.clone();
            async move {
                if let Some(listed) = cached {
                    return Ok(listed);
                }
                match &tab {
                    ReviewTab::File { .. } => unreachable!(),
                    ReviewTab::Changes { cwd, .. } => {
                        let root = PathBuf::from(cwd);
                        let index = scm::review_index(&root, known_index.as_ref())?;
                        // Remote version probes read the entire file body.
                        let versions = if monocode_core::files::remote::is_remote(&root) {
                            None
                        } else {
                            scm::file_diff_versions(&root, &index).ok()
                        };
                        Ok((index.files, versions))
                    }
                    ReviewTab::Commit { cwd, sha, .. } => {
                        scm::commit_files(&PathBuf::from(cwd), sha).map(|files| (files, None))
                    }
                    ReviewTab::Session { cwd, session, .. } => session_files(cwd, *session),
                }
            }
        });
        let task = cx.spawn(async move |this, cx| {
            let listed = list.await;
            let order = this.update(cx, |this, cx| {
                let source = this
                    .sources
                    .iter_mut()
                    .find(|s| Arc::ptr_eq(&s.generation, &counter))?;
                if counter.load(Ordering::SeqCst) != generation {
                    return None;
                }
                match listed {
                    Ok((files, versions)) => {
                        source.error = None;
                        let order: Vec<(String, Option<bool>, ChangedFile)> = match &tab {
                            ReviewTab::File { .. } => unreachable!(),
                            ReviewTab::Changes { path, staged, .. } => {
                                let mut entries: Vec<_> = entries(&files, *staged)
                                    .into_iter()
                                    .map(|(id, kind, file)| (id, Some(kind), file))
                                    .collect();
                                // The focused file loads first.
                                if let Some(at) = path.as_ref().and_then(|p| {
                                    entries
                                        .iter()
                                        .position(|e| &e.2.path == p || &e.2.relative == p)
                                }) {
                                    let focused = entries.remove(at);
                                    entries.insert(0, focused);
                                }
                                entries
                            }
                            ReviewTab::Commit { .. } => files
                                .iter()
                                .map(|f| (f.relative.clone(), None, f.clone()))
                                .collect(),
                            ReviewTab::Session { path, .. } => {
                                let mut entries: Vec<_> = files
                                    .iter()
                                    .map(|f| (f.relative.clone(), None, f.clone()))
                                    .collect();
                                if let Some(at) = path
                                    .as_ref()
                                    .and_then(|p| entries.iter().position(|e| &e.2.path == p))
                                {
                                    let focused = entries.remove(at);
                                    entries.insert(0, focused);
                                }
                                entries
                            }
                        };
                        let total = order.len();
                        source.files = Some(files);
                        source.versions = versions.clone();
                        if !viewport_only {
                            this.publish(cx);
                        }
                        let source = this.sources.iter_mut().find(|s| Arc::ptr_eq(&s.generation, &counter))?;
                        let nearby = source.view.read(cx).nearby();
                        let wanted: std::collections::HashSet<&str> = nearby.iter().map(|id| id.as_ref()).collect();
                        let old_len = source.loaded.len();
                        source.loaded.retain(|id, _| wanted.contains(id.as_str()));
                        if old_len != source.loaded.len() {
                            this.publish(cx);
                        }
                        let order: Vec<_> = order.into_iter().filter(|e| wanted.contains(e.0.as_str())).collect();
                        Some((order, versions, total))
                    }
                    Err(error) => {
                        source.error = Some(error);
                        source.files = Some(Vec::new());
                        source.loading = false;
                        source.refresh_pending = false;
                        cx.notify();
                        None
                    }
                }
            });
            let Ok(Some((order, versions, total))) = order else {
                return;
            };
            let mut order = order.into_iter();
            loop {
                if counter.load(Ordering::SeqCst) != generation {
                    return;
                }
                let chunk: Vec<_> = order.by_ref().take(REVIEW_BATCH).collect();
                if chunk.is_empty() {
                    break;
                }
                let Ok(Some(jobs)) = this.update(cx, |this, _| {
                    let source = this
                        .sources
                        .iter()
                        .find(|s| Arc::ptr_eq(&s.generation, &counter))?;
                    Some(
                        chunk
                            .into_iter()
                            .filter_map(|(id, staged, file)| {
                                let previous = source.loaded.get(&id).cloned();
                                let version = versions.as_ref().and_then(|v| v.get(&id)).cloned();
                                if viewport_only && previous.is_some() {
                                    return None;
                                }
                                if previous.as_ref().is_some_and(|p| {
                                    p.error.is_none()
                                        && (matches!(tab, ReviewTab::Commit { .. })
                                            || (version.is_some() && p.version == version))
                                }) {
                                    return None;
                                }
                                Some((id, (file.relative, staged == Some(true)), previous, version))
                            })
                            .collect::<Vec<_>>(),
                    )
                }) else {
                    return;
                };
                if jobs.is_empty() {
                    continue;
                }
                let tab = tab.clone();
                let work_counter = counter.clone();
                let loaded = cx
                    .background_executor()
                    .spawn(async move {
                        let requests: Vec<_> = jobs.iter().map(|j| j.1.clone()).collect();
                        let results = match &tab {
                            ReviewTab::File { .. } => unreachable!(),
                            ReviewTab::Changes { cwd, .. } => {
                                scm::review_batch(&PathBuf::from(cwd), None, &requests)
                            }
                            ReviewTab::Commit { cwd, sha, .. } => {
                                scm::review_batch(&PathBuf::from(cwd), Some(sha), &requests)
                            }
                            ReviewTab::Session { cwd, session, .. } => {
                                session_file_diffs(cwd, *session, &requests)
                            }
                        };
                        jobs.into_iter()
                            .zip(results)
                            .take_while(|_| work_counter.load(Ordering::SeqCst) == generation)
                            .map(|((id, _, previous, version), diff)| {
                                (id, build_loaded(previous, version, diff))
                            })
                            .collect::<Vec<_>>()
                    })
                    .await;
                if counter.load(Ordering::SeqCst) != generation {
                    return;
                }
                let _ = this.update(cx, |this, cx| {
                    if let Some(source) = this
                        .sources
                        .iter_mut()
                        .find(|s| Arc::ptr_eq(&s.generation, &counter))
                    {
                        source.loaded.extend(loaded);
                        this.publish(cx);
                    }
                });
            }
            let _ = this.update(cx, |this, cx| {
                let mut refresh = false;
                let mut moved = false;
                if let Some(source) = this
                    .sources
                    .iter_mut()
                    .find(|s| Arc::ptr_eq(&s.generation, &counter))
                    && counter.load(Ordering::SeqCst) == generation
                {
                    source.complete = source.loaded.len() == total && source.loaded.values().all(|l| l.error.is_none());
                    source.loading = false;
                    refresh = std::mem::take(&mut source.refresh_pending);
                    moved = std::mem::take(&mut source.viewport_pending);
                }
                if refresh || moved {
                    this.load_review(!refresh, cx);
                }
            });
        });
        if let Some(source) = self.sources.get_mut(ix) {
            source._tasks = vec![task];
        }
    }

    /// WorkingTreeDiff's and CommitDiff's file models.
    fn publish(&mut self, cx: &mut Context<Self>) {
        let ix = self.state.active;
        let Some(source) = self.sources.get(ix) else {
            return;
        };
        let Some(files) = &source.files else {
            cx.notify();
            return;
        };
        let models: Vec<DiffFile> = match &source.tab {
            ReviewTab::File { .. } => return,
            ReviewTab::Changes { staged, .. } => entries(files, *staged)
                .into_iter()
                .map(|(id, kind, file)| {
                    let loaded = source.loaded.get(&id);
                    let unchanged = loaded.is_some_and(|l| {
                        l.unified.is_some()
                            && l.additions == 0
                            && l.deletions == 0
                            && !l.diff.binary
                    });
                    let index_counts =
                        loaded.is_none_or(|l| l.error.is_none()) && !(file.staged && file.unstaged);
                    let label = if file.staged && file.unstaged {
                        format!(
                            "{} ({})",
                            file.relative,
                            if kind { "已暂存" } else { "未暂存" }
                        )
                    } else {
                        file.relative.clone()
                    };
                    DiffFile {
                        id: id.into(),
                        path: file.path.clone(),
                        label,
                        binary: loaded.is_some_and(|l| l.diff.binary),
                        too_large: loaded.is_some_and(|l| l.diff.too_large),
                        empty_message: match loaded {
                            None => Some(crate::i18n::t("docs.loading").into()),
                            Some(l) if l.error.is_some() => Some(crate::i18n::tf(
                                "error.load_diff",
                                &[(
                                    "error",
                                    crate::i18n::message_label(
                                        l.error.as_deref().unwrap_or_default(),
                                    ),
                                )],
                            )),
                            _ if unchanged => Some(
                                if kind {
                                    crate::i18n::t("docs.no_staged")
                                } else {
                                    crate::i18n::t("docs.no_unstaged")
                                }
                                .into(),
                            ),
                            _ => None,
                        },
                        additions: loaded
                            .filter(|l| l.unified.is_some())
                            .map(|l| l.additions)
                            .unwrap_or(if index_counts {
                                file.additions as u32
                            } else {
                                0
                            }),
                        deletions: loaded
                            .filter(|l| l.unified.is_some())
                            .map(|l| l.deletions)
                            .unwrap_or(if index_counts {
                                file.deletions as u32
                            } else {
                                0
                            }),
                        blocks: if unchanged {
                            empty_blocks()
                        } else {
                            loaded
                                .and_then(|l| l.unified.clone())
                                .unwrap_or_else(|| empty_blocks())
                        },
                        can_stage: !kind,
                        can_discard: !kind,
                        can_stage_hunk: !kind && loaded.is_some_and(|l| l.base.is_some()),
                    }
                })
                .collect(),
            ReviewTab::Commit { .. } | ReviewTab::Session { .. } => files
                .iter()
                .map(|file| {
                    let loaded = source.loaded.get(&file.relative);
                    let unified = loaded.and_then(|l| l.unified.clone());
                    DiffFile {
                        id: file.relative.clone().into(),
                        path: file.path.clone(),
                        label: file.relative.clone(),
                        binary: loaded.is_some_and(|l| l.diff.binary),
                        too_large: loaded.is_some_and(|l| l.diff.too_large),
                        empty_message: match loaded {
                            None => Some(crate::i18n::t("docs.loading").into()),
                            Some(l) if l.error.is_some() => Some(crate::i18n::tf(
                                "error.load_diff",
                                &[(
                                    "error",
                                    crate::i18n::message_label(
                                        l.error.as_deref().unwrap_or_default(),
                                    ),
                                )],
                            )),
                            Some(l)
                                if l.unified.is_some()
                                    && l.additions == 0
                                    && l.deletions == 0
                                    && !l.diff.binary =>
                            {
                                Some(crate::i18n::t("docs.no_textual_diff").into())
                            }
                            _ => None,
                        },
                        additions: loaded
                            .filter(|l| l.unified.is_some())
                            .map_or(file.additions as u32, |l| l.additions),
                        deletions: loaded
                            .filter(|l| l.unified.is_some())
                            .map_or(file.deletions as u32, |l| l.deletions),
                        blocks: unified.unwrap_or_else(|| empty_blocks()),
                        can_stage: false,
                        can_discard: false,
                        can_stage_hunk: false,
                    }
                })
                .collect(),
        };
        let totals = models
            .iter()
            .fold((0, 0), |(a, d), f| (a + f.additions, d + f.deletions));
        let (focus, file_count) = match &source.tab {
            ReviewTab::File { .. } => return,
            ReviewTab::Changes { path, staged, .. } => (
                path.as_ref().and_then(|p| {
                    entries(files, *staged)
                        .into_iter()
                        .find(|(_, kind, f)| {
                            staged.is_none_or(|s| s == *kind) && (&f.path == p || &f.relative == p)
                        })
                        .map(|(id, _, _)| SharedString::from(id))
                }),
                if staged.is_some() {
                    models.len()
                } else {
                    files.len()
                },
            ),
            ReviewTab::Commit { .. } => (None, models.len()),
            ReviewTab::Session { path, .. } => (
                path.as_ref().and_then(|p| {
                    files
                        .iter()
                        .find(|f| &f.path == p)
                        .map(|f| SharedString::from(f.relative.clone()))
                }),
                models.len(),
            ),
        };
        source.view.update(cx, |view, cx| {
            view.totals = Some(totals);
            view.file_count = Some(file_count);
            view.set_files(models, cx);
            view.focus_file(focus, cx);
        });
        cx.notify();
    }

    fn diff_event(&mut self, ix: usize, event: &DiffEvent, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        if matches!(event, DiffEvent::Viewport) {
            if ix == self.state.active {
                self.load_review(true, cx);
            }
            return;
        }
        let source = &self.sources[ix];
        let ReviewTab::Changes { cwd, .. } = &source.tab else {
            if let DiffEvent::Comment(text) = event {
                cx.emit(ReviewEvent::Comment(text.clone()));
            }
            return;
        };
        let cwd = PathBuf::from(cwd);
        let (id, work): (SharedString, Box<dyn FnOnce() -> Result<(), String> + Send>) = match event
        {
            DiffEvent::Viewport => return,
            DiffEvent::Comment(text) => {
                cx.emit(ReviewEvent::Comment(text.clone()));
                return;
            }
            DiffEvent::StageFile(id) | DiffEvent::DiscardFile(id) => {
                let Some(relative) = id.strip_prefix("unstaged:").map(str::to_owned) else {
                    return;
                };
                let stage = matches!(event, DiffEvent::StageFile(_));
                (
                    id.clone(),
                    Box::new(move || {
                        if stage {
                            scm::stage_file(&cwd, &relative)
                        } else {
                            scm::discard_file(&cwd, &relative)
                        }
                    }),
                )
            }
            DiffEvent::StageHunk(id, chunk) => {
                let Some(relative) = id.strip_prefix("unstaged:").map(str::to_owned) else {
                    return;
                };
                let Some(loaded) = source.loaded.get(id.as_ref()) else {
                    return;
                };
                let Some(base) = loaded.base.clone() else {
                    return;
                };
                // The same diff the view showed, so the same hunk is staged.
                let Some(next) =
                    diff::stage_chunk(&loaded.diff.original, &loaded.diff.current, *chunk)
                else {
                    return;
                };
                (
                    id.clone(),
                    Box::new(move || scm::stage_contents(&cwd, &relative, &base, next.as_bytes())),
                )
            }
        };
        let view = source.view.clone();
        self.action_error = None;
        cx.notify();
        view.update(cx, |v, cx| {
            v.busy_id = Some(id.clone());
            cx.notify();
        });
        let task = cx.background_executor().spawn(async move { work() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                view.update(cx, |v, cx| {
                    v.busy_id = None;
                    cx.notify();
                });
                // Also after a failure: the view must show what Git holds now.
                this.git.update(cx, |git, cx| git.changed(cx));
                if let Err(error) = result {
                    log_error(&error);
                    this.action_error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_tab_menu(
        &mut self,
        ix: usize,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = vec![
            MenuAction::new("close", "关闭").into(),
            MenuAction::new("close-others", crate::i18n::t("docs.close_others"))
                .disabled(self.sources.len() < 2)
                .into(),
        ];
        let menu = cx.new(|cx| Menu::new(crate::i18n::t("docs.tab_actions"), items, window, cx));
        let events = cx.subscribe(&menu, move |this, _, event: &MenuEvent, cx| {
            this.menu = None;
            if let MenuEvent::Picked(id, _) = event {
                match id.as_ref() {
                    "close" => this.close_tab(ix, cx),
                    "close-others" => this.close_others(ix, cx),
                    _ => {}
                }
            }
            cx.notify();
        });
        self.menu = Some((ix, at, menu, events));
        cx.notify();
    }

    /// SurfaceTabs: `h-9` strip of `w-56` tabs with a close button each.
    fn tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let animate = cx
            .try_global::<crate::settings::Preferences>()
            .is_some_and(|p| p.tab_animations)
            && !cx.reduce_motion()
            && !self.tab_drag.as_ref().is_some_and(|d| d.active);
        let keyed = self
            .sources
            .iter()
            .map(|s| (format!("{:?}", s.tab), s.tab.clone()))
            .collect();
        let (slots, moving) = self
            .tab_motion
            .sync(keyed, animate, std::time::Instant::now());
        if moving {
            window.request_animation_frame();
        }
        let mut live: Vec<Option<AnyElement>> =
            self.tab_elements(cx).into_iter().map(Some).collect();
        let keys: Vec<String> = self
            .sources
            .iter()
            .map(|s| format!("{:?}", s.tab))
            .collect();
        // TabWidthMotion: `w-56 min-w-28` eases in from nothing, or out to it.
        let slot = |open: f32| {
            div()
                .h_full()
                .w(px(224. * open))
                .min_w_0()
                .flex_shrink(1.)
                .mr(px(-crate::tab_motion::GAP * (1. - open)))
                .overflow_hidden()
                .flex()
        };
        let elements: Vec<AnyElement> = slots
            .into_iter()
            .filter_map(|s| match s {
                crate::tab_motion::Slot::Live { key, open } => {
                    let ix = keys.iter().position(|k| *k == key)?;
                    let element = live.get_mut(ix)?.take()?;
                    Some(if open >= 1. {
                        element
                    } else {
                        slot(open).child(element).into_any_element()
                    })
                }
                crate::tab_motion::Slot::Closing { ghost, open, .. } => {
                    let label: SharedString = ghost.label().into();
                    Some(
                        slot(open)
                            .child(
                                div()
                                    .w(px(224.))
                                    .h_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .h(px(TAB_PLATE_HEIGHT))
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .gap(px(crate::tab_tile::TAB_TILE_GAP))
                                            .pl(px(crate::tab_tile::tab_tile_inset()))
                                            .pr_2()
                                            .rounded_md()
                                            .text_size(px(13.))
                                            .text_color(content(0.5))
                                            .child(crate::tab_tile::file_tile(
                                                matches!(ghost, ReviewTab::File { .. })
                                                    .then_some(label.as_ref()),
                                            ))
                                            .child(div().min_w_0().truncate().child(label)),
                                    ),
                            )
                            .into_any_element(),
                    )
                }
            })
            .collect();
        div()
            .h(px(PANE_HEADER_HEIGHT))
            .debug_selector(|| "review-tab-strip".into())
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(stroke())
            .when(self.pane_draggable, |d| {
                d.child(
                    div()
                        .id("drag-file-pane")
                        .debug_selector(|| "drag-file-pane".into())
                        .role(Role::Button)
                        .aria_label(crate::i18n::t("docs.drag_pane"))
                        .w(px(20.))
                        .h(px(TAB_PLATE_HEIGHT))
                        .ml(px(6.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .cursor(CursorStyle::OpenHand)
                        .text_color(content(0.35))
                        .hover(|s| s.bg(content(0.05)).text_color(content(0.7)))
                        .child(icon("grip-vertical", 14.))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                cx.emit(ReviewEvent::DragPane(event.position));
                            }),
                        ),
                )
            })
            .child(
                div()
                    .id("review-tabs")
                    .role(Role::TabList)
                    .aria_label("文件")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .pl(px(if self.pane_draggable { 2. } else { 6. }))
                    .pr(px(10.))
                    // Every tab fits, sharing the strip however many there are.
                    .overflow_hidden()
                    .track_scroll(&self.tab_scroll)
                    .children(elements),
            )
    }
    fn tab_elements(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.sources
            .iter()
            .enumerate()
            .map(|(ix, source)| {
                let active = ix == self.state.active;
                let hovered = self.hovered_tab == Some(ix);
                let preview = matches!(&source.tab, ReviewTab::File { path, .. } if self.preview_path.as_ref() == Some(path));
                let label: SharedString = source.tab.label().into();
                div()
                    .id(("review-tab", ix))
                    .relative()
                    .left(self.tab_shift(ix))
                    .debug_selector(move || format!("file-tab-{ix}"))
                    .h_full()
                    .w(px(224.))
                    .min_w_0()
                    .flex_shrink(1.)
                    .flex()
                    .items_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event, window, cx| {
                            this.start_tab_drag(ix, event, cx);
                            this.focus_active(window, cx);
                        }),
                    )
                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                        let next = if *hovering {
                            Some(ix)
                        } else if this.hovered_tab == Some(ix) {
                            None
                        } else {
                            this.hovered_tab
                        };
                        if next != this.hovered_tab {
                            this.hovered_tab = next;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| this.close_tab(ix, cx)),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.select(ix, cx);
                            this.open_tab_menu(ix, event.position, window, cx);
                        }),
                    )
                    .child(
                        div()
                            .id(("review-tab-button", ix))
                            .role(Role::Tab)
                            .aria_label(label.clone())
                            .aria_selected(active)
                            .relative()
                            .h(px(TAB_PLATE_HEIGHT))
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap(px(crate::tab_tile::TAB_TILE_GAP))
                            .pl(px(crate::tab_tile::tab_tile_inset()))
                            .pr(px(28.))
                            .rounded_md()
                            .text_size(px(13.))
                            .map(|d| {
                                if active {
                                    d.bg(selection()).text_color(content(1.))
                                } else if hovered {
                                    d.bg(content(0.05)).text_color(content(1.))
                                } else {
                                    d.text_color(content(0.5))
                                }
                            })
                            .child(crate::tab_tile::file_tile(
                                matches!(source.tab, ReviewTab::File { .. })
                                    .then_some(label.as_ref()),
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .when(preview, |d| d.italic())
                                    .child(label.clone()),
                            )
                            .when(
                                source.editor.as_ref().is_some_and(|e| e.read(cx).dirty),
                                |d| d.child(div().size(px(6.)).rounded_full().bg(content(0.7))),
                            )
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                                if std::mem::take(&mut this.skip_tab_click) {
                                    return;
                                }
                                if preview && event.click_count() == 2 {
                                    this.preview_path = None;
                                    cx.notify();
                                }
                                this.select(ix, cx);
                                this.focus_active(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .id(("review-tab-close", ix))
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!("关闭{label}")))
                            .absolute()
                            .right_1()
                            .top(gpui::relative(0.5))
                            .mt(px(-10.))
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .when(!(active || hovered), |d| d.opacity(0.))
                            .hover(|s| s.bg(content(0.1)))
                            .child(icon("x", 12.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_tab(ix, cx)
                            })),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

fn log_error(error: &str) {
    eprintln!("monocode: review action failed: {error}");
}

// DiffView compares block identity. Unloaded rows must not invalidate
// their body cache whenever an unrelated group finishes.
fn empty_blocks() -> Arc<Vec<diff::Block>> {
    static EMPTY: std::sync::OnceLock<Arc<Vec<diff::Block>>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(Vec::new())).clone()
}

fn build_loaded(
    previous: Option<Arc<Loaded>>,
    version: Option<FileDiffVersion>,
    diff: Result<(FileDiff, Option<StageBase>), String>,
) -> Arc<Loaded> {
    match diff {
        Ok((diff, base)) => {
            if let Some(prev) = previous.filter(|p| {
                p.error.is_none()
                    && p.diff.original == diff.original
                    && p.diff.current == diff.current
                    && p.diff.binary == diff.binary
                    && p.diff.too_large == diff.too_large
            }) {
                return Arc::new(Loaded {
                    version,
                    base,
                    ..prev.as_ref().clone()
                });
            }
            let unified = (!diff.binary && !diff.too_large).then(|| {
                diff::build_unified_file(&diff.original, &diff.current, diff::CONTEXT_DEFAULT)
            });
            Arc::new(Loaded {
                version,
                additions: unified.as_ref().map_or(0, |u| u.additions),
                deletions: unified.as_ref().map_or(0, |u| u.deletions),
                unified: unified.map(|u| Arc::new(u.blocks)),
                diff: Arc::new(diff),
                base,
                error: None,
            })
        }
        Err(error) => Arc::new(Loaded {
            version: None,
            diff: Arc::new(FileDiff::default()),
            base: None,
            unified: None,
            additions: 0,
            deletions: 0,
            error: Some(error),
        }),
    }
}

impl Render for ReviewPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.retiring_focus)
            .iter()
            .any(|handle| handle.contains_focused(window, cx))
        {
            window.focus(&self.focus, cx);
        }
        self.prompt_close(window, cx);
        // PaneTree's reveal: the files fade in once the pane has arrived.
        if cx.reduce_motion() {
            self.revealed = None;
        }
        let fade = match &self.revealed {
            Some(reveal) => {
                let (opacity, done) = reveal.opacity(std::time::Instant::now());
                if !done {
                    window.request_animation_frame();
                } else {
                    self.revealed = None;
                }
                opacity
            }
            None => 1.,
        };
        let body: AnyElement = match self.sources.get(self.state.active) {
            None => div().into_any_element(),
            Some(_) if self.deferred => div().into_any_element(),
            Some(source) if source.editor_mode && source.editor.is_some() => {
                let editor = source.editor.as_ref().unwrap();
                if self.focus.is_focused(window) {
                    window.focus(&editor.focus_handle(cx), cx);
                }
                editor.clone().into_any_element()
            }
            Some(source) => {
                let cwd = match &source.tab {
                    ReviewTab::File { cwd, .. }
                    | ReviewTab::Changes { cwd, .. }
                    | ReviewTab::Commit { cwd, .. }
                    | ReviewTab::Session { cwd, .. } => cwd,
                };
                if cwd.is_empty() || cwd == "~" {
                    centered()
                        .text_size(px(13.))
                        .text_color(content(0.45))
                        .child("没有项目文件夹")
                        .into_any_element()
                } else if let Some(error) = &source.error {
                    centered()
                        .p_6()
                        .flex_col()
                        .text_center()
                        .child(icon("circle-alert", 20.).mb_3().text_color(rgb(RED_400)))
                        .child(div().text_size(px(13.)).text_color(content(1.)).child(
                            match source.tab {
                                ReviewTab::File { .. } => crate::i18n::t("docs.open_file_failed"),
                                ReviewTab::Changes { .. } | ReviewTab::Session { .. } => {
                                    crate::i18n::t("docs.load_changes_failed")
                                }
                                ReviewTab::Commit { .. } => {
                                    crate::i18n::t("docs.load_commit_failed")
                                }
                            },
                        ))
                        .child(
                            div()
                                .mt_1()
                                .text_size(px(12.))
                                .text_color(content(0.5))
                                .child(crate::i18n::message_label(&error).to_owned()),
                        )
                        .into_any_element()
                } else if source.files.is_none() {
                    centered()
                        .child(spinner("review-loading", "loader", 16.))
                        .into_any_element()
                } else {
                    if self.focus.is_focused(window) {
                        window.focus(&source.view.focus_handle(cx), cx);
                    }
                    source.view.clone().into_any_element()
                }
            }
        };
        let menu = self
            .menu
            .as_ref()
            .map(|(_, at, menu, _)| menu_popover(menu, Anchor::Point(*at), cx).gap(0.));
        div()
            .id("review-pane")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .on_mouse_move(
                cx.listener(|this, event: &MouseMoveEvent, _, cx| this.move_tab_drag(event, cx)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_tab_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_tab_drag(cx)),
            )
            .font_weight(FontWeight::NORMAL)
            .child(self.tabs(window, cx))
            .when_some(self.action_error.clone(), |d, error| {
                d.child(
                    div()
                        .id("review-action-error")
                        .debug_selector(|| "review-action-error".into())
                        .px_3()
                        .py_2()
                        .flex_shrink_0()
                        .text_size(px(12.))
                        .text_color(rgb(RED_400))
                        .child(crate::i18n::tf(
                            "error.review_action",
                            &[("error", crate::i18n::message_label(&error))],
                        )),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .opacity(fade)
                    .child(body),
            )
            .children(menu)
    }
}

fn centered() -> gpui::Div {
    div().size_full().flex().items_center().justify_center()
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Repo(PathBuf);
    impl Repo {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "monocode-review-cache-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&root).unwrap();
            let repo = Self(root);
            repo.git(&["init"]);
            for name in ["a.txt", "b.txt"] {
                std::fs::write(repo.0.join(name), "base\n").unwrap();
            }
            repo.git(&["add", "."]);
            repo.git(&["commit", "-m", "base"]);
            for name in ["a.txt", "b.txt"] {
                std::fs::write(repo.0.join(name), "edit1\n").unwrap();
            }
            repo
        }
        fn git(&self, args: &[&str]) {
            let result = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&self.0)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        fn cwd(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[gpui::test]
    fn review_focus_follows_the_visible_body_after_loading(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        let cwd = repo.cwd();
        let preview = repo.0.join("preview.md");
        std::fs::write(&preview, "# Preview\n").unwrap();
        let window = cx.update(|cx| {
            crate::input::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
                cx.new(|cx| ReviewPane::new(git, Default::default(), cx))
            })
            .unwrap()
        });
        window
            .update(cx, |pane, w, cx| {
                pane.set_deferred(true, cx);
                pane.open(
                    ReviewTab::Changes {
                        cwd: cwd.clone(),
                        path: None,
                        staged: None,
                    },
                    cx,
                );
                pane.set_visible(true, cx);
                pane.focus_active(w, cx);
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |pane, w, cx| {
                assert!(pane.focus.is_focused(w), "the deferred pane retains focus");
                pane.set_deferred(false, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |pane, w, cx| {
                assert!(pane.sources[0].view.focus_handle(cx).is_focused(w));
            })
            .unwrap();
        for path in [repo.0.join("a.txt"), preview] {
            window
                .update(visual, |pane, w, cx| {
                    pane.open(
                        ReviewTab::File {
                            cwd: cwd.clone(),
                            path: path.to_string_lossy().into_owned(),
                        },
                        cx,
                    );
                    pane.focus_active(w, cx);
                })
                .unwrap();
            visual.run_until_parked();
            window
                .update(visual, |pane, w, cx| {
                    let editor = pane.active_editor().unwrap();
                    assert!(editor.focus_handle(cx).contains_focused(w, cx));
                    if path.extension().unwrap() == "txt" {
                        assert!(editor.read(cx).input.focus_handle(cx).is_focused(w));
                    } else {
                        assert!(editor.focus_handle(cx).is_focused(w));
                    }
                })
                .unwrap();
        }
        // Closing a cached preview must not leave focus in its hidden editor.
        window
            .update(visual, |pane, _, cx| pane.close_active(cx))
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |pane, w, cx| {
                let editor = pane.active_editor().unwrap();
                assert!(editor.focus_handle(cx).contains_focused(w, cx));
                assert!(editor.read(cx).input.focus_handle(cx).is_focused(w));
            })
            .unwrap();
    }

    #[gpui::test]
    fn all_files_diff_requests_versions_only_while_visible(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        let cwd = repo.cwd();
        let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
        let pane = cx.new(|cx| ReviewPane::new(git.clone(), Default::default(), cx));
        pane.update(cx, |pane, cx| {
            pane.open(
                ReviewTab::Changes {
                    cwd,
                    path: None,
                    staged: None,
                },
                cx,
            );
            pane.sources[0].editor_mode = true;
            pane.set_visible(true, cx);
            assert_eq!(Arc::strong_count(&git.read(cx).diff_interest), 2);
            pane.set_deferred(true, cx);
            assert_eq!(Arc::strong_count(&git.read(cx).diff_interest), 1);
            pane.set_deferred(false, cx);
            assert_eq!(Arc::strong_count(&git.read(cx).diff_interest), 2);
            pane.set_visible(false, cx);
            assert_eq!(Arc::strong_count(&git.read(cx).diff_interest), 1);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn viewport_moves_review_reads_and_releases_distant_bodies(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        for i in 0..100 {
            std::fs::write(repo.0.join(format!("item-{i:03}.txt")), "edit").unwrap();
        }
        let cwd = repo.cwd();
        let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
        let pane = cx.new(|cx| ReviewPane::new(git, Default::default(), cx));
        pane.update(cx, |pane, cx| {
            pane.open(ReviewTab::Changes { cwd, path: None, staged: None }, cx);
            pane.set_visible(true, cx);
        });
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            let source = &pane.sources[0];
            assert!(source.loaded.contains_key("unstaged:a.txt"));
            assert!(!source.loaded.contains_key("unstaged:item-099.txt"));
            source.view.update(cx, |view, cx| {
                view.focus_file(Some("unstaged:item-099.txt".into()), cx);
                cx.emit(DiffEvent::Viewport);
            });
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            let loaded = &pane.sources[0].loaded;
            assert!(loaded.contains_key("unstaged:item-099.txt"));
            assert!(!loaded.contains_key("unstaged:a.txt"));
        });
    }

    #[gpui::test]
    fn entering_panes_defer_file_reads_and_diff_construction(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        let cwd = repo.cwd();
        let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
        let pane = cx.new(|cx| ReviewPane::new(git, Default::default(), cx));
        pane.update(cx, |pane, cx| {
            pane.set_deferred(true, cx);
            pane.open(
                ReviewTab::Changes {
                    cwd: cwd.clone(),
                    path: None,
                    staged: None,
                },
                cx,
            );
            pane.set_visible(true, cx);
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert!(!pane.sources[0].loading);
            assert!(pane.sources[0].files.is_none());
            assert!(pane.sources[0].loaded.is_empty());
        });
        pane.update(cx, |pane, cx| pane.set_deferred(false, cx));
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| assert!(pane.sources[0].complete));
        pane.update(cx, |pane, cx| {
            pane.set_deferred(true, cx);
            pane.open(
                ReviewTab::File {
                    cwd,
                    path: repo.0.join("a.txt").to_string_lossy().into_owned(),
                },
                cx,
            );
        });
        cx.run_until_parked();
        let input = pane.read_with(cx, |pane, cx| {
            pane.active_editor().unwrap().read(cx).input.clone()
        });
        assert!(input.read_with(cx, |input, _| input.content.is_empty()));
        pane.update(cx, |pane, cx| pane.set_deferred(false, cx));
        cx.run_until_parked();
        assert_eq!(
            input.read_with(cx, |input, _| input.content.to_string()),
            "edit1\n"
        );
    }

    #[gpui::test]
    fn reopening_diffs_reuses_views_and_only_reads_changed_files(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        let cwd = repo.cwd();
        let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
        cx.run_until_parked();
        let tab = ReviewTab::Changes {
            cwd: cwd.clone(),
            path: None,
            staged: None,
        };
        let pane = cx.new(|cx| ReviewPane::new(git.clone(), Default::default(), cx));
        pane.update(cx, |pane, cx| {
            pane.open(tab.clone(), cx);
            pane.set_visible(true, cx);
        });
        cx.run_until_parked();
        let (view, a, b) = pane.read_with(cx, |pane, _| {
            let source = &pane.sources[0];
            assert!(source.complete);
            (
                source.view.clone(),
                source.loaded["unstaged:a.txt"].clone(),
                source.loaded["unstaged:b.txt"].clone(),
            )
        });
        pane.update(cx, |pane, cx| {
            pane.set_visible(false, cx);
            pane.set_visible(true, cx);
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert!(Arc::ptr_eq(&a, &pane.sources[0].loaded["unstaged:a.txt"]));
            assert!(Arc::ptr_eq(&b, &pane.sources[0].loaded["unstaged:b.txt"]));
        });
        pane.update(cx, |pane, cx| pane.cache_closed(cx));
        drop(pane);
        let reopened = cx.new(|cx| ReviewPane::new(git.clone(), Default::default(), cx));
        reopened.update(cx, |pane, cx| {
            pane.open(tab.clone(), cx);
            pane.set_visible(true, cx);
        });
        cx.run_until_parked();
        reopened.read_with(cx, |pane, _| {
            assert_eq!(
                view, pane.sources[0].view,
                "viewport and highlighting survive closing"
            );
            assert!(Arc::ptr_eq(&a, &pane.sources[0].loaded["unstaged:a.txt"]));
            assert!(Arc::ptr_eq(&b, &pane.sources[0].loaded["unstaged:b.txt"]));
        });
        reopened.update(cx, |pane, cx| pane.cache_closed(cx));
        drop(reopened);
        std::fs::write(repo.0.join("a.txt"), "edit2\n").unwrap();
        std::fs::write(repo.0.join("new.txt"), "new\n").unwrap();
        let reopened = cx.new(|cx| ReviewPane::new(git, Default::default(), cx));
        reopened.update(cx, |pane, cx| {
            pane.open(tab, cx);
            pane.set_visible(true, cx);
        });
        cx.run_until_parked();
        reopened.read_with(cx, |pane, _| {
            let source = &pane.sources[0];
            assert!(!Arc::ptr_eq(&a, &source.loaded["unstaged:a.txt"]));
            assert_eq!(source.loaded["unstaged:a.txt"].diff.current, "edit2\n");
            assert!(Arc::ptr_eq(&b, &source.loaded["unstaged:b.txt"]));
            assert!(source.loaded.contains_key("unstaged:new.txt"));
        });
    }

    #[gpui::test]
    fn failed_review_actions_are_shown_and_reload_the_diff(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        let cwd = repo.cwd();
        let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
        cx.run_until_parked();
        let pane = cx.new(|cx| ReviewPane::new(git, Default::default(), cx));
        pane.update(cx, |pane, cx| {
            pane.open(
                ReviewTab::Changes {
                    cwd,
                    path: None,
                    staged: None,
                },
                cx,
            );
            pane.set_visible(true, cx);
        });
        cx.run_until_parked();
        let view = pane.read_with(cx, |pane, _| pane.sources[0].view.clone());
        let act = |event: DiffEvent, cx: &mut gpui::TestAppContext| {
            view.update(cx, |_, cx| cx.emit(event));
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
            cx.run_until_parked();
        };
        // Another process stages a different version behind the open diff.
        std::fs::write(repo.0.join("a.txt"), "staged elsewhere\n").unwrap();
        repo.git(&["add", "a.txt"]);
        std::fs::write(repo.0.join("a.txt"), "edit1\n").unwrap();
        act(DiffEvent::StageHunk("unstaged:a.txt".into(), 0), cx);
        pane.read_with(cx, |pane, _| {
            assert!(
                pane.action_error
                    .as_deref()
                    .is_some_and(|e| e.contains("changed since")),
                "{:?}",
                pane.action_error
            );
            assert_eq!(
                pane.sources[0].loaded["unstaged:a.txt"].diff.original,
                "staged elsewhere\n"
            );
        });

        // A held index lock fails staging; the edit stays and the error shows.
        let lock = repo.0.join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        act(DiffEvent::StageFile("unstaged:b.txt".into()), cx);
        pane.read_with(cx, |pane, _| assert!(pane.action_error.is_some()));
        assert_eq!(
            std::fs::read_to_string(repo.0.join("b.txt")).unwrap(),
            "edit1\n"
        );
        std::fs::remove_file(&lock).unwrap();
        act(DiffEvent::StageHunk("unstaged:a.txt".into(), 0), cx);
        pane.read_with(cx, |pane, _| assert_eq!(pane.action_error, None));
    }

    #[gpui::test]
    fn idle_trim_releases_closed_review_rows_and_highlights(cx: &mut gpui::TestAppContext) {
        let git = cx.new(|cx| ProjectGit::new("~".into(), cx));
        let pane = cx.new(|cx| ReviewPane::new(git.clone(), Default::default(), cx));
        pane.update(cx, |pane, cx| {
            let mut source = pane.source(
                ReviewTab::Changes {
                    cwd: "/synthetic".into(),
                    path: None,
                    staged: None,
                },
                cx,
            );
            source.files = Some(vec![file("test.rs", false, true)]);
            let text = "let a = 1;\n".repeat(200);
            let loaded = build_loaded(
                None,
                None,
                Ok((
                    FileDiff {
                        current: text.clone(),
                        ..Default::default()
                    },
                    None,
                )),
            );
            assert!(
                loaded_bytes(&loaded) > text.len() * 2 + 200 * std::mem::size_of::<diff::Line>()
            );
            source.loaded.insert("unstaged:test.rs".into(), loaded);
            git.update(cx, |git, _| git.review_cache.remember(&source));
        });
        git.read_with(cx, |git, _| assert_eq!(git.review_cache.sources.len(), 1));
        cx.update(trim_idle);
        git.read_with(cx, |git, _| assert!(git.review_cache.sources.is_empty()));
    }

    #[gpui::test]
    fn closed_diff_cache_is_scoped_and_bounded(cx: &mut gpui::TestAppContext) {
        let git = cx.new(|cx| ProjectGit::new("~".into(), cx));
        let pane = cx.new(|cx| ReviewPane::new(git.clone(), Default::default(), cx));
        let tab = |sha: String| ReviewTab::Commit {
            cwd: "/r".into(),
            short_sha: sha.clone(),
            sha,
            subject: "Test".into(),
        };
        pane.update(cx, |pane, cx| {
            for i in 0..=MAX_CACHED_SOURCES {
                let mut source = pane.source(tab(i.to_string()), cx);
                source.files = Some(Vec::new());
                git.update(cx, |git, _| git.review_cache.remember(&source));
            }
            git.update(cx, |git, _| {
                assert_eq!(git.review_cache.sources.len(), MAX_CACHED_SOURCES);
                assert!(git.review_cache.take(&tab("0".into())).is_none());
                assert!(git.review_cache.take(&tab("1".into())).is_some());
                assert!(!ReviewCache::matches(
                    &ReviewTab::Changes {
                        cwd: "/r".into(),
                        path: None,
                        staged: Some(true)
                    },
                    &ReviewTab::Changes {
                        cwd: "/r".into(),
                        path: None,
                        staged: Some(false)
                    }
                ));
                assert!(!ReviewCache::matches(
                    &tab("2".into()),
                    &ReviewTab::Commit {
                        cwd: "/other-worktree".into(),
                        sha: "2".into(),
                        short_sha: "2".into(),
                        subject: "Test".into()
                    }
                ));
            });
            let mut source = pane.source(tab("huge".into()), cx);
            source.files = Some(Vec::new());
            source.loaded.insert(
                "huge".into(),
                Arc::new(Loaded {
                    version: None,
                    base: None,
                    diff: Arc::new(FileDiff {
                        current: "x".repeat(MAX_CACHED_TEXT_BYTES + 1),
                        ..Default::default()
                    }),
                    unified: None,
                    additions: 0,
                    deletions: 0,
                    error: None,
                }),
            );
            git.update(cx, |git, _| {
                git.review_cache.remember(&source);
                assert!(git.review_cache.take(&source.tab).is_none());
            });
        });
    }
    #[gpui::test]
    fn file_reviews_are_editable_and_view_switches_preserve_the_unsaved_document(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler;
        let repo = Repo::new();
        cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
        let cwd = repo.cwd();
        let path = repo.0.join("a.txt").to_string_lossy().into_owned();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
                cx.new(|cx| {
                    let mut pane = ReviewPane::new(git, Default::default(), cx);
                    pane.open(
                        ReviewTab::Changes {
                            cwd: cwd.clone(),
                            path: Some(path.clone()),
                            staged: Some(false),
                        },
                        cx,
                    );
                    pane.set_visible(true, cx);
                    pane
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        let editor = window
            .update(cx, |pane, w, cx| {
                assert!(pane.sources[0].editor_mode);
                let editor = pane.active_editor().unwrap();
                assert!(editor.read(cx).show_diff);
                editor
                    .read(cx)
                    .input
                    .clone()
                    .update(cx, |i, cx| i.replace_text_in_range(None, "draft ", w, cx));
                editor
            })
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|p, _| {
                p.diff_view = "unified".into()
            })
        });
        cx.run_until_parked();
        window
            .update(cx, |pane, _, cx| {
                assert!(!pane.sources[0].editor_mode);
                assert!(editor.read(cx).dirty);
            })
            .unwrap();
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|p, _| {
                p.diff_view = "editor".into()
            })
        });
        cx.run_until_parked();
        window
            .update(cx, |pane, _, cx| {
                assert!(pane.sources[0].editor_mode);
                assert_eq!(pane.active_editor().unwrap(), editor);
                assert!(editor.read(cx).input.read(cx).content.contains("draft"));
                pane.open(
                    ReviewTab::Changes {
                        cwd,
                        path: Some(repo.0.join("b.txt").to_string_lossy().into_owned()),
                        staged: Some(false),
                    },
                    cx,
                );
                assert_eq!(pane.sources.len(), 2);
            })
            .unwrap();
    }
    fn file(relative: &str, staged: bool, unstaged: bool) -> ChangedFile {
        ChangedFile {
            path: format!("/r/{relative}"),
            relative: relative.into(),
            status: "modified".into(),
            additions: 1,
            deletions: 0,
            staged,
            unstaged,
        }
    }
    #[test]
    fn entries_put_staged_first_and_scope_to_one_side() {
        let files = [file("a", true, true), file("b", false, true)];
        let ids: Vec<_> = entries(&files, None).into_iter().map(|e| e.0).collect();
        assert_eq!(ids, ["staged:a", "unstaged:a", "unstaged:b"]);
        assert_eq!(entries(&files, Some(true)).len(), 1);
        let changes = ReviewTab::Changes {
            cwd: "/r".into(),
            path: None,
            staged: Some(true),
        };
        assert_eq!(changes.label(), "已暂存的更改");
        assert!(!changes.same_tab(&ReviewTab::Changes {
            cwd: "/r".into(),
            path: Some("a".into()),
            staged: None
        }));
    }

    fn open_docx_close_window(
        repo: &Repo,
        autosave: bool,
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::WindowHandle<ReviewPane>,
        Entity<FileEditor>,
        PathBuf,
    ) {
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.set_global(crate::settings::Preferences {
                autosave,
                ..Default::default()
            });
        });
        let cwd = repo.cwd();
        let a_path = repo.0.join("a.txt").to_string_lossy().into_owned();
        let docx_path = repo.0.join("draft.docx");
        std::fs::write(
            &docx_path,
            crate::file_editor::parity_tests::synthetic_sop_docx_bytes(),
        )
        .unwrap();
        let docx_str = docx_path.to_string_lossy().into_owned();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
                cx.new(|cx| {
                    let mut pane = ReviewPane::new(git, Default::default(), cx);
                    pane.open(
                        ReviewTab::File {
                            cwd: cwd.clone(),
                            path: a_path.clone(),
                        },
                        cx,
                    );
                    pane.open(
                        ReviewTab::File {
                            cwd: cwd.clone(),
                            path: docx_str.clone(),
                        },
                        cx,
                    );
                    pane.set_visible(true, cx);
                    pane
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        let editor = window
            .update(cx, |pane, _, cx| {
                let editor = pane.active_editor().unwrap();
                let title = editor.read(cx).docx_first_input_for_test(cx);
                title.update(cx, |input, cx| input.set_text("Draft edit".into(), cx));
                editor
            })
            .unwrap();
        cx.run_until_parked();
        editor.read_with(cx, |e, _| assert!(e.dirty));
        (window, editor, docx_path)
    }

    #[gpui::test]
    fn closing_during_conflict_copy_rechecks_reload_or_failed_copy(cx: &mut gpui::TestAppContext) {
        for fail in [true, false] {
            let repo = Repo::new();
            let (window, editor, path) = open_docx_close_window(&repo, false, cx);
            let original = std::fs::read(&path).unwrap();
            window
                .update(cx, |pane, _, cx| {
                    editor.update(cx, |e, cx| {
                        if fail {
                            e.path = repo.0.join("missing/a.docx").to_string_lossy().into_owned();
                        }
                        e.start_conflict_copy_for_test(cx);
                    });
                    if fail {
                        pane.close_others(0, cx);
                    } else {
                        pane.close_tab(1, cx);
                    }
                    assert!(pane.pending_close.as_ref().unwrap().flushing_active);
                })
                .unwrap();
            cx.run_until_parked();
            if fail {
                assert!(cx.has_pending_prompt());
                cx.simulate_prompt_answer(crate::i18n::t("common.cancel"));
                cx.run_until_parked();
                editor.read_with(cx, |e, _| assert!(e.dirty && e.error.is_some()));
            }
            window
                .update(cx, |pane, _, _| {
                    assert!(pane.pending_close.is_none());
                    assert_eq!(pane.sources.len(), if fail { 2 } else { 1 });
                })
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[gpui::test]
    fn close_tab_flushes_docx_autosave_before_closing(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        let (window, editor, docx_path) = open_docx_close_window(&repo, true, cx);
        window
            .update(cx, |pane, _, cx| pane.close_tab(1, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        window
            .update(cx, |pane, _, _| {
                assert_eq!(pane.sources.len(), 1);
                assert!(pane.pending_close.is_none());
            })
            .unwrap();
        editor.read_with(cx, |e, _| assert!(!e.dirty && !e.saving));
        let saved =
            monocode_core::files::docx::parse_docx(std::fs::read(&docx_path).unwrap()).unwrap();
        assert_eq!(saved.original_slot_texts()[0], "Draft edit");
    }

    #[gpui::test]
    fn close_tab_prompts_on_failed_docx_flush_and_discard_never_writes_back(
        cx: &mut gpui::TestAppContext,
    ) {
        let repo = Repo::new();
        let (window, editor, docx_path) = open_docx_close_window(&repo, true, cx);
        let before = std::fs::read(&docx_path).unwrap();
        let backup = docx_path.with_extension("bak");
        std::fs::rename(&docx_path, &backup).unwrap();

        window
            .update(cx, |pane, _, cx| pane.close_tab(1, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        window
            .update(cx, |pane, _, _| assert_eq!(pane.sources.len(), 2))
            .unwrap();
        editor.read_with(cx, |e, _| assert!(e.dirty && e.error.is_some()));

        std::fs::rename(&backup, &docx_path).unwrap();
        cx.simulate_prompt_answer(crate::i18n::t("docs.discard"));
        cx.run_until_parked();
        window
            .update(cx, |pane, _, _| {
                assert_eq!(pane.sources.len(), 1);
                assert!(pane.pending_close.is_none());
            })
            .unwrap();
        editor.update(cx, |e, cx| e.flush_docx_autosave(cx));
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        assert_eq!(std::fs::read(&docx_path).unwrap(), before);
    }

    #[gpui::test]
    fn close_tab_discard_refuses_to_close_while_docx_is_busy(cx: &mut gpui::TestAppContext) {
        let repo = Repo::new();
        let (window, editor, docx_path) = open_docx_close_window(&repo, false, cx);
        let before = std::fs::read(&docx_path).unwrap();

        window
            .update(cx, |pane, _, cx| pane.close_tab(1, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        editor.update(cx, |e, _| e.saving = true);

        cx.simulate_prompt_answer(crate::i18n::t("docs.discard"));
        cx.run_until_parked();
        window
            .update(cx, |pane, _, _| {
                assert_eq!(pane.sources.len(), 2);
                assert!(pane.pending_close.is_none());
            })
            .unwrap();
        editor.update(cx, |e, _| e.saving = false);
        editor.read_with(cx, |e, cx| {
            assert_ne!(
                e.docx_exit_state(cx),
                crate::file_editor::DocxExit::Ready
            );
        });
        assert_eq!(std::fs::read(&docx_path).unwrap(), before);
    }

    #[gpui::test]
    fn close_others_flushes_docx_and_prompts_only_remaining_dirty_tab(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler;
        let repo = Repo::new();
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.set_global(crate::settings::Preferences {
                autosave: true,
                ..Default::default()
            });
        });
        let cwd = repo.cwd();
        let a_path = repo.0.join("a.txt").to_string_lossy().into_owned();
        let b_path = repo.0.join("b.txt");
        let b_str = b_path.to_string_lossy().into_owned();
        let docx_path = repo.0.join("draft.docx");
        std::fs::write(
            &docx_path,
            crate::file_editor::parity_tests::synthetic_sop_docx_bytes(),
        )
        .unwrap();
        let docx_str = docx_path.to_string_lossy().into_owned();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(cwd.clone(), cx));
                cx.new(|cx| {
                    let mut pane = ReviewPane::new(git, Default::default(), cx);
                    pane.open(
                        ReviewTab::File {
                            cwd: cwd.clone(),
                            path: a_path.clone(),
                        },
                        cx,
                    );
                    pane.open(
                        ReviewTab::File {
                            cwd: cwd.clone(),
                            path: b_str.clone(),
                        },
                        cx,
                    );
                    pane.set_visible(true, cx);
                    pane
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |pane, w, cx| {
                let b_editor = pane.active_editor().unwrap();
                b_editor
                    .read(cx)
                    .input
                    .clone()
                    .update(cx, |i, cx| i.replace_text_in_range(None, "unsaved ", w, cx));
                pane.open(
                    ReviewTab::File {
                        cwd: cwd.clone(),
                        path: docx_str.clone(),
                    },
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |pane, _, cx| {
                let docx_editor = pane.active_editor().unwrap();
                let title = docx_editor.read(cx).docx_first_input_for_test(cx);
                title.update(cx, |input, cx| input.set_text("Draft edit".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |pane, _, cx| {
                assert!(pane.sources[1].editor.as_ref().unwrap().read(cx).dirty);
                assert!(pane.sources[2].editor.as_ref().unwrap().read(cx).dirty);
                pane.close_others(0, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let (title, _) = cx.pending_prompt().expect("dirty text tab still prompts");
        assert!(title.contains("b.txt"), "{title}");
        assert!(!title.contains("draft.docx"), "{title}");
        let saved =
            monocode_core::files::docx::parse_docx(std::fs::read(&docx_path).unwrap()).unwrap();
        assert_eq!(saved.original_slot_texts()[0], "Draft edit");

        cx.simulate_prompt_answer(crate::i18n::t("docs.discard"));
        cx.run_until_parked();
        window
            .update(cx, |pane, _, _| {
                assert_eq!(pane.sources.len(), 1);
                assert!(pane.pending_close.is_none());
            })
            .unwrap();
        assert_eq!(std::fs::read_to_string(&b_path).unwrap(), "edit1\n");
    }
}
