//! Cmd+P's project-file search and `>` command palette, and the file index it
//! shares with the composers and global search.
use crate::{input, theme::*};
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, Focusable, Role, Subscription, Task, Window, div,
    prelude::*, px,
};
use monocode_core::{composer, files::ProjectFile};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, LazyLock, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The files of one project. Listing one can take seconds and hold megabytes,
/// so everything that shows a project's files holds the same copy, and it goes
/// with the last of them.
#[derive(Default)]
pub(crate) struct ProjectIndex {
    pub(crate) files: Vec<ProjectFile>,
    /// Some files are missing: too many of them, or Git did not answer.
    pub(crate) truncated: bool,
    mentions: OnceLock<Mentions>,
}
/// How a composer names the files of a project.
#[derive(Default)]
pub(crate) struct Mentions {
    /// Every `@` token that means a file.
    pub(crate) known: HashSet<String>,
    /// `@name` → `@relative/path` for file names unique in the project; the
    /// picker writes the short label and sending expands it back.
    pub(crate) short: HashMap<String, String>,
}
/// The last listing of one project. Locked while it is listed again, so that
/// whoever asks meanwhile gets that result instead of listing it too.
#[derive(Default)]
struct Slot {
    index: Weak<ProjectIndex>,
    at: Option<Instant>,
}
static SLOTS: LazyLock<Mutex<HashMap<String, Arc<Mutex<Slot>>>>> = LazyLock::new(Default::default);

impl ProjectIndex {
    /// Ranking more files than this happens off the UI thread.
    pub(crate) const INLINE: usize = 2_000;

    pub(crate) fn new(files: Vec<ProjectFile>, truncated: bool) -> Self {
        Self {
            files,
            truncated,
            mentions: OnceLock::new(),
        }
    }
    fn slot(cwd: &str) -> Arc<Mutex<Slot>> {
        let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        slots.retain(|key, slot| {
            key == cwd
                || Arc::strong_count(slot) > 1
                || slot
                    .try_lock()
                    .map_or(true, |slot| slot.index.strong_count() > 0)
        });
        slots.entry(cwd.to_owned()).or_default().clone()
    }
    /// What anyone already lists for `cwd`, without waiting for it.
    pub(crate) fn peek(cwd: &str) -> Option<Arc<Self>> {
        Self::slot(cwd).try_lock().ok()?.index.upgrade()
    }
    /// The files of `cwd`, listed again when the shared copy is older than
    /// `max_age`. Blocks, so call it on a background executor.
    pub(crate) fn load(
        cwd: &str,
        cancel: Option<&AtomicBool>,
        max_age: Duration,
    ) -> Result<Arc<Self>, String> {
        let slot = Self::slot(cwd);
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        let old = slot.index.upgrade();
        if let Some(old) = &old
            && slot.at.is_some_and(|at| at.elapsed() < max_age)
        {
            return Ok(old.clone());
        }
        let found = monocode_core::files::project_file_index(cwd, cancel)?;
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return Ok(Arc::default());
        }
        slot.at = Some(Instant::now());
        // The same files keep the same copy, whoever still holds it.
        if let Some(old) = old
            && old.truncated == found.truncated
            && old.files.len() == found.files.len()
            && old
                .files
                .iter()
                .zip(&found.files)
                .all(|(a, b)| a.path == b.path && a.relative == b.relative)
        {
            return Ok(old);
        }
        let index = Arc::new(Self::new(found.files, found.truncated));
        slot.index = Arc::downgrade(&index);
        Ok(index)
    }
    /// Built once, by whoever needs them first.
    pub(crate) fn mentions(&self) -> &Mentions {
        self.mentions.get_or_init(|| {
            let short = short_mentions(&self.files);
            Mentions {
                known: self
                    .files
                    .iter()
                    .map(|file| composer::mention_text(&file.relative))
                    .chain(short.keys().cloned())
                    .collect(),
                short,
            }
        })
    }
    pub(crate) fn rank(&self, query: &str, limit: usize) -> Vec<ProjectFile> {
        composer::rank_files(&self.files, query, limit)
            .into_iter()
            .cloned()
            .collect()
    }
    pub(crate) fn notice(&self) -> Option<String> {
        self.truncated.then(|| {
            format!(
                "文件索引不完整（已收录 {} 个），部分文件可能搜不到。",
                self.files.len()
            )
        })
    }
}
/// Composer.tsx's `buildMentionIndex`: a name is a label only when it is
/// unique and needs no quoting.
fn short_mentions(files: &[ProjectFile]) -> HashMap<String, String> {
    let mut counts = HashMap::<&str, usize>::new();
    for file in files {
        *counts.entry(file.name.as_str()).or_default() += 1;
    }
    files
        .iter()
        .filter(|file| {
            file.name != file.relative
                && counts[file.name.as_str()] == 1
                && !file.name.chars().any(char::is_whitespace)
        })
        .map(|file| {
            (
                composer::mention_text(&file.name),
                composer::mention_text(&file.relative),
            )
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) enum Command {
    New,
    Project,
    File,
    Model,
    Settings,
    Sidebar,
    Panel,
    Terminal,
    Layout,
    WorkspaceStyle,
    Plan,
    Operator,
    Orchestrator,
}
const COMMANDS: &[(Command, &'static str, &'static str)] = &[
    (Command::New, "quick_open_ui.cmd.new", "⌘N"),
    (Command::Project, "project.open", "⌘O"),
    (Command::File, "docs.open_local_file", "⌘⇧O"),
    (Command::Model, "quick_open_ui.cmd.model", "⌘."),
    (Command::Settings, "quick_open_ui.cmd.settings", "⌘,"),
    (Command::Sidebar, "quick_open_ui.cmd.sidebar", "⌘B"),
    (Command::Panel, "quick_open_ui.cmd.panel", "⌘⇧B"),
    (Command::Terminal, "quick_open_ui.cmd.terminal", "⌘J"),
    (Command::Layout, "quick_open_ui.cmd.layout", "⌘⇧L"),
    (
        Command::WorkspaceStyle,
        "quick_open_ui.cmd.workspace_style",
        "⌘⌥L",
    ),
    (Command::Plan, "quick_open_ui.cmd.plan", ""),
    (Command::Operator, "quick_open_ui.cmd.operator", ""),
    (Command::Orchestrator, "quick_open_ui.cmd.orchestrator", ""),
];
pub(crate) enum Picked {
    File(String),
    Command(Command),
    Dismiss,
}
#[derive(Clone)]
struct Row {
    label: String,
    detail: String,
    path: Option<String>,
    command: Option<Command>,
}
impl From<ProjectFile> for Row {
    fn from(file: ProjectFile) -> Self {
        Self {
            label: file.name,
            detail: file.relative,
            path: Some(file.path),
            command: None,
        }
    }
}
const LIMIT: usize = 80;
pub(crate) struct QuickOpen {
    pub(crate) search: Entity<input::Input>,
    index: Arc<ProjectIndex>,
    rows: Vec<Row>,
    /// Files being ranked for the text in the field; `rows` is of older text.
    ranking: Option<Task<()>>,
    active: usize,
    scroll: gpui::ScrollHandle,
    loading: bool,
    error: Option<String>,
    cancel: Arc<AtomicBool>,
    _changed: Subscription,
}
impl EventEmitter<Picked> for QuickOpen {}
impl Focusable for QuickOpen {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
}
impl Drop for QuickOpen {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl QuickOpen {
    pub(crate) fn new(cwd: String, palette: bool, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            input::Input::field(
                crate::i18n::t("docs.go_to_file"),
                crate::i18n::t("docs.search_files_by_name"),
                content(0.35),
                cx,
            )
        });
        if palette {
            search.update(cx, |input, cx| input.set_text(">".into(), cx));
        }
        let changed = cx.subscribe(&search, |this, _, _: &input::Changed, cx| {
            this.active = 0;
            this.rank(cx);
            cx.notify();
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        // What a composer already lists shows at once, then what changed since.
        let index = ProjectIndex::peek(&cwd);
        let work = cx
            .background_executor()
            .spawn(async move { ProjectIndex::load(&cwd, Some(&flag), Duration::from_secs(2)) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(index) if Arc::ptr_eq(&index, &this.index) => (),
                    Ok(index) => {
                        this.index = index;
                        this.rank(cx);
                    }
                    Err(e) => this.error = Some(e),
                };
                cx.notify();
            });
        })
        .detach();
        let mut this = Self {
            search,
            loading: index.is_none(),
            index: index.unwrap_or_default(),
            rows: Vec::new(),
            ranking: None,
            active: 0,
            scroll: gpui::ScrollHandle::new(),
            error: None,
            cancel,
            _changed: changed,
        };
        this.rank(cx);
        this
    }
    fn rank(&mut self, cx: &mut Context<Self>) {
        self.ranking = None;
        let text = self.search.read(cx).content.clone();
        let query = text.trim();
        if !query.starts_with('>') && self.index.files.len() > ProjectIndex::INLINE {
            self.rows.retain(|row| row.path.is_some());
            let (index, query) = (self.index.clone(), query.to_owned());
            let work = cx
                .background_executor()
                .spawn(async move { index.rank(&query, LIMIT) });
            self.ranking = Some(cx.spawn(async move |this, cx| {
                let files = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.ranking = None;
                    this.show(files.into_iter().map(Row::from).collect());
                    cx.notify();
                });
            }));
            return;
        }
        let rows = if let Some(query) = query.strip_prefix('>') {
            let mut commands: Vec<_> = COMMANDS
                .iter()
                .filter_map(|(command, label_key, hint)| {
                    let label = crate::i18n::t(label_key);
                    composer::score(query.trim(), label).map(|score| {
                        (
                            score,
                            Row {
                                label: label.into(),
                                detail: if cfg!(target_os = "macos") {
                                    (*hint).into()
                                } else {
                                    hint.replace('⌘', "Ctrl+").replace('⇧', "Shift+")
                                },
                                path: None,
                                command: Some(*command),
                            },
                        )
                    })
                })
                .collect();
            commands.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
            commands.into_iter().map(|(_, row)| row).collect()
        } else {
            let files = self.index.rank(query, LIMIT);
            files.into_iter().map(Row::from).collect()
        };
        self.show(rows);
    }
    fn show(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.active = self.active.min(self.rows.len().saturating_sub(1));
        self.scroll.scroll_to_item(self.active);
    }
    /// Enter means the text as it is now, not the rows still on screen.
    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.ranking.take().is_some() {
            let text = self.search.read(cx).content.clone();
            let files = self.index.rank(text.trim(), LIMIT);
            self.show(files.into_iter().map(Row::from).collect());
        }
        self.pick(self.active, cx);
    }
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.rows.is_empty() {
            self.active =
                (self.active as isize + delta).rem_euclid(self.rows.len() as isize) as usize;
            self.scroll.scroll_to_item(self.active);
            cx.notify();
        }
    }
    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.search.read(cx).is_composing() {
            return;
        }
        if let Some(row) = self.rows.get(ix) {
            if let Some(path) = &row.path {
                cx.emit(Picked::File(path.clone()));
            } else if let Some(command) = row.command {
                cx.emit(Picked::Command(command));
            }
        }
    }
}
impl Render for QuickOpen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                div()
                    .id(("quick-open-row", ix))
                    .role(Role::ListItem)
                    .aria_label(row.detail.clone())
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .flex()
                    .gap_2p5()
                    .items_center()
                    .bg(if self.active == ix {
                        content(0.1)
                    } else {
                        content(0.)
                    })
                    .hover(|s| s.bg(content(0.07)))
                    .child(if row.path.is_some() {
                        crate::file_icons::file_type_icon(&row.label, false, false, 18.)
                    } else {
                        icon("sparkles", 16.).into_any_element()
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(13.))
                            .child(div().truncate().child(row.label.clone()))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(content(0.4))
                                    .truncate()
                                    .child(row.detail.clone()),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(ix, cx)))
                    .into_any_element()
            })
            .collect();
        div()
            .id("quick-open")
            .role(Role::Dialog)
            .aria_label(crate::i18n::t("docs.go_to_file"))
            .w_full()
            .flex()
            .flex_col()
            .capture_action(cx.listener(|this, _: &input::Up, _, cx| {
                this.step(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
                this.step(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Submit, _, cx| {
                this.submit(cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|_, _: &crate::shell::DismissMenu, _, cx| {
                cx.emit(Picked::Dismiss);
                cx.stop_propagation();
            }))
            .child(
                div()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(content(0.08))
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(icon("search", 16.).text_color(content(0.5)))
                    .child(div().flex_1().min_w_0().child(self.search.clone())),
            )
            .child(
                div()
                    .id("quick-open-results")
                    .role(Role::ListBox)
                    .aria_label(crate::i18n::t("quick_open_ui.results"))
                    .p_1p5()
                    .max_h(px(380.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows)
                    .when(self.rows.is_empty(), |d| {
                        d.child(
                            div()
                                .px_3()
                                .py_6()
                                .text_size(px(13.))
                                .text_color(content(0.45))
                                .child(if self.loading || self.ranking.is_some() {
                                    crate::i18n::t("docs.loading_files").to_owned()
                                } else {
                                    self.error
                                        .clone()
                                        .unwrap_or_else(|| crate::i18n::t("docs.no_results").into())
                                }),
                        )
                    }),
            )
            .when_some(self.index.notice(), |d, notice| {
                d.child(
                    div()
                        .debug_selector(|| "quick-open-truncated".into())
                        .px_4()
                        .pb_1p5()
                        .text_size(px(11.))
                        .text_color(content(0.45))
                        .child(notice),
                )
            })
            .child(
                div()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(content(0.07))
                    .text_size(px(10.))
                    .text_color(content(0.35))
                    .child(crate::i18n::t("docs.quick_open_hint")),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowHandle};

    struct Project(std::path::PathBuf);
    impl Project {
        fn new() -> Self {
            static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "quick-open-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(root.join("src")).unwrap();
            let project = Self(root);
            project.add("README.md");
            project.add("src/main.rs");
            project
        }
        fn add(&self, relative: &str) {
            std::fs::write(self.0.join(relative), "").unwrap();
        }
        fn cwd(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }
    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn many(count: usize) -> Vec<ProjectFile> {
        (0..count)
            .map(|n| ProjectFile {
                name: format!("file{n}.rs"),
                relative: format!("src/file{n}.rs"),
                path: format!("/repo/src/file{n}.rs"),
            })
            .collect()
    }

    #[test]
    fn twenty_conversations_hold_one_index_until_the_files_change() {
        let project = Project::new();
        let cwd = project.cwd();
        let load = |age| ProjectIndex::load(&cwd, None, age).unwrap();
        let hour = Duration::from_secs(3_600);
        assert!(ProjectIndex::peek(&cwd).is_none());
        let held: Vec<_> = std::thread::scope(|scope| {
            let all: Vec<_> = (0..20).map(|_| scope.spawn(|| load(hour))).collect();
            all.into_iter().map(|one| one.join().unwrap()).collect()
        });
        assert_eq!(held[0].files.len(), 2);
        assert!(held.iter().all(|index| Arc::ptr_eq(index, &held[0])));
        assert!(Arc::ptr_eq(&ProjectIndex::peek(&cwd).unwrap(), &held[0]));
        // Listed again, but nothing is new: still that copy.
        assert!(Arc::ptr_eq(&load(Duration::ZERO), &held[0]));

        project.add("src/new.rs");
        assert_eq!(load(hour).files.len(), 2);
        let fresh = load(Duration::ZERO);
        assert_eq!(fresh.files.len(), 3);
        assert!(Arc::ptr_eq(&load(hour), &fresh));
        // A listing that was called off replaces nothing.
        let off = AtomicBool::new(true);
        let none = ProjectIndex::load(&cwd, Some(&off), Duration::ZERO).unwrap();
        assert!(none.files.is_empty());
        assert!(Arc::ptr_eq(&load(hour), &fresh));

        drop((held, fresh));
        assert!(ProjectIndex::peek(&cwd).is_none());
    }

    fn window(cx: &mut TestAppContext, cwd: String) -> WindowHandle<QuickOpen> {
        let window = cx.update(|cx| {
            input::bind(cx);
            cx.open_window(Default::default(), |window, cx| {
                let view = cx.new(|cx| QuickOpen::new(cwd, false, cx));
                window.focus(&view.focus_handle(cx), cx);
                view
            })
            .unwrap()
        });
        cx.run_until_parked();
        window
    }
    #[gpui::test]
    fn a_large_project_is_ranked_off_the_ui_thread_and_enter_takes_the_newest_text(
        cx: &mut TestAppContext,
    ) {
        let project = Project::new();
        let window = window(cx, project.cwd());
        let picked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = picked.clone();
        let _events = window
            .update(cx, |view, _, cx| {
                assert_eq!(view.rows.len(), 2);
                view.index = Arc::new(ProjectIndex::new(many(5_000), true));
                cx.subscribe(&cx.entity(), move |_, _, event: &Picked, _| {
                    if let Picked::File(path) = event {
                        seen.borrow_mut().push(path.clone());
                    }
                })
            })
            .unwrap();
        let typed = |text: &'static str, cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, cx| {
                    view.search
                        .update(cx, |input, cx| input.set_text(text.into(), cx));
                })
                .unwrap()
        };
        typed("file", cx);
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.ranking.is_none());
                assert_eq!(view.rows.len(), LIMIT);
                // Typing on leaves the list alone until the new one is ready.
                view.search
                    .update(cx, |input, cx| input.set_text("file4321".into(), cx));
                view.rank(cx);
                assert!(view.ranking.is_some());
                assert_eq!(view.rows.len(), LIMIT);
                view.submit(cx);
                assert_eq!(view.rows.len(), 1);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(*picked.borrow(), ["/repo/src/file4321.rs"]);
        // The list says that it does not have every file.
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("quick-open-truncated").is_some());
    }
}
