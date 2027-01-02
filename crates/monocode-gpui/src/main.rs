#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod accounts;
mod activity;
mod app_log;
mod app_menu;
mod arcade;
mod assets;
mod automations;
mod changes;
mod composer_completion;
mod composer_motion;
mod composer_runner;
mod context_meter;
mod conversation;
#[cfg(debug_assertions)]
mod dev_reload;
mod diff_view;
mod editor_analysis;
mod editor_scrollbar;
mod editor_syntax;
mod explorer;
mod file_editor;
mod file_icons;
mod fixtures;
mod fonts;
mod frame_log;
mod fs_watch;
mod git_cache;
mod git_graph;
mod git_picker;
mod git_status;
mod gpu_trim;
#[cfg(target_os = "macos")]
mod hang_watchdog;
mod history;
mod i18n;
mod image_lightbox;
mod image_memory;
mod inbox;
mod ink_field;
mod input;
mod loop_layer;
mod markdown;
mod markdown_model;
#[cfg(target_os = "macos")]
mod memory_log;
#[cfg(all(test, target_os = "macos"))]
mod metal_tests;
mod mobile;
mod modal;
mod monos;
mod notes;
mod notifications;
mod pane_layout;
mod pane_motion;
mod particle_text;
mod phase_tile;
mod pickers;
mod popover;
mod project_background;
mod project_search;
mod project_settings;
mod project_tabs;
mod project_theme;
mod pulse;
mod questions;
mod quick_composer;
mod quick_open;
mod reflow_motion;
mod resource_pressure;
mod response_actions;
mod reveal;
mod review;
mod right_panel;
mod runtime;
mod search;
mod send_morph;
mod session_mark;
mod session_review;
mod settings;
mod shell;
mod sound;
mod syntax;
mod tab_label;
mod tab_motion;
mod tab_tile;
mod terminal;
mod theme;
#[cfg(target_os = "macos")]
mod traffic_lights;
mod transcript;
mod usage_footer;
mod visuals;
mod web_links;
#[cfg(test)]
mod wheel_glide_tests;
mod window_state;
mod workspace;
mod worktree_switcher;

use gpui::{
    App, Context, KeyBinding, Role, TitlebarOptions, Window, WindowBounds, WindowOptions, actions,
    div, point, prelude::*, px, size,
};
use monocode_core::{store::Store, transcript::Transcript};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
/// libmalloc keeps freed large spans dirty, so startup decodes and image churn
/// stayed in the footprint. mimalloc 2 returns them; 3 retains churn too.
#[cfg(target_os = "macos")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

actions!(application, [Quit]);
fn quit(cx: &mut App) {
    shell::exit::request(shell::exit::Exit::Quit, cx);
}

fn data_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("MONOCODE_NATIVE_DATA_DIR") {
        return path.into();
    }
    #[cfg(target_os = "macos")]
    let base = PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join("Library/Application Support");
    #[cfg(windows)]
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default());
    #[cfg(not(any(target_os = "macos", windows)))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
        });
    base.join("Monocode Development")
}
// The packaged app runs this binary directly: a launcher that execs it changes the
// process's pid version, and macOS then refuses its menu bar item. The bundle
// records its data mode in Info.plist instead of passing a flag.
fn bundle_uses_monocode_data() -> Option<bool> {
    let exe = std::env::current_exe().ok()?;
    let plist = std::fs::read_to_string(exe.parent()?.parent()?.join("Info.plist")).ok()?;
    plist_data_mode(&plist)
}
fn plist_data_mode(plist: &str) -> Option<bool> {
    let rest = plist.split("<key>MonocodeDataMode</key>").nth(1)?;
    let mode = rest
        .trim_start()
        .strip_prefix("<string>")?
        .split('<')
        .next()?;
    match mode {
        "monocode-data" => Some(true),
        "dev-data" => Some(false),
        _ => None,
    }
}
/// Whether the file itself is broken. Anything else, such as a lock, a full
/// disk or missing permissions, goes away without touching the data.
fn damaged(error: &str) -> bool {
    let error = error.to_lowercase();
    ["malformed", "not a database", "corrupt"]
        .iter()
        .any(|sign| error.contains(sign))
}

/// Move the database and everything beside it into a folder of its own, for
/// the next launch to start a new one. Nothing is deleted, and if any file
/// cannot be moved they all stay where they were.
fn set_database_aside(database: &Path, stamp: u64) -> Result<PathBuf, String> {
    let name = database
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("数据库路径无效")?;
    let aside = database.with_file_name(format!("{name}.backup-{stamp}"));
    std::fs::create_dir(&aside).map_err(|e| e.to_string())?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for file in ["", ".gpui.sqlite3"]
        .iter()
        .flat_map(|store| ["", "-wal", "-shm"].map(|part| format!("{name}{store}{part}")))
    {
        let (from, to) = (database.with_file_name(&file), aside.join(&file));
        match std::fs::rename(&from, &to) {
            Ok(()) => moved.push((from, to)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                for (from, to) in moved.iter().rev() {
                    let _ = std::fs::rename(to, from);
                }
                let _ = std::fs::remove_dir(&aside);
                return Err(error.to_string());
            }
        }
    }
    Ok(aside)
}

/// Shown instead of the workspace when its database will not open, which used
/// to end the app without a word.
struct Recovery {
    database: PathBuf,
    error: String,
    /// The reset button was pressed once.
    confirming: bool,
    notice: Option<String>,
}
impl Recovery {
    fn reset(&mut self, cx: &mut Context<Self>) {
        if !self.confirming {
            self.confirming = true;
            cx.notify();
            return;
        }
        self.confirming = false;
        match set_database_aside(&self.database, monocode_core::time::now_ms()) {
            Ok(aside) => {
                self.notice = Some(format!("原数据已移到：{}", aside.display()));
                cx.notify();
                cx.restart();
            }
            Err(error) => {
                self.notice = Some(format!("无法备份，数据没有改动：{error}"));
                cx.notify();
            }
        }
    }
    fn button(&self, id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .debug_selector(move || id.into())
            .role(Role::Button)
            .aria_label(label)
            .px_3()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .bg(theme::content(0.08))
            .hover(|s| s.bg(theme::content(0.14)))
            .child(label)
    }
}
impl Render for Recovery {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let database = self.database.clone();
        let damaged = damaged(&self.error);
        div()
            .size_full()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .bg(theme::background_base())
            .text_color(theme::content(0.9))
            .text_size(px(13.))
            .child(div().text_size(px(18.)).child("无法打开 MonoCode 的数据"))
            .child(if damaged {
                "数据库文件已损坏。可以先重试；如果仍然打不开，可以备份后重新开始。"
            } else {
                "数据库暂时打不开，可能被其他程序占用、磁盘已满或没有权限。你的数据没有改动。"
            })
            .child(
                div()
                    .text_color(theme::content(0.6))
                    .child(self.database.display().to_string()),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme::content(0.05))
                    .child(self.error.clone()),
            )
            .children(self.notice.clone())
            .when(self.confirming, |d| {
                d.child(
                    "备份并重置会把全部会话、笔记和设置移到同目录的备份文件夹，然后以空数据重新打开。桌面版 MonoCode 使用同一份数据，也会变为空。再按一次确认。",
                )
            })
            .child(
                div()
                    .pt_2()
                    .flex()
                    .gap_2()
                    .child(
                        self.button("recovery-retry", "重试")
                            .on_click(|_, _, cx| cx.restart()),
                    )
                    .child(
                        self.button("recovery-reveal", "在文件夹中显示")
                            .on_click(move |_, _, cx| cx.reveal_path(&database)),
                    )
                    .when(damaged, |d| {
                        d.child(
                            self.button(
                                "recovery-reset",
                                if self.confirming {
                                    "确认备份并重置"
                                } else {
                                    "备份并重置…"
                                },
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.reset(cx))),
                        )
                    })
                    .child(
                        self.button("recovery-quit", "退出")
                            .on_click(|_, _, cx| cx.quit()),
                    ),
            )
    }
}
fn recovery_window(
    database: PathBuf,
    error: String,
    cx: &mut App,
) -> Option<gpui::WindowHandle<Recovery>> {
    let bounds = gpui::Bounds::centered(None, size(px(620.), px(380.)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Monocode Native".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        |window, cx| {
            window.activate_window();
            cx.new(|_| Recovery {
                database,
                error,
                confirming: false,
                notice: None,
            })
        },
    )
    .ok()
}
/// The database failed while launching. Explain it in a window; what the app
/// would have run on does not exist.
fn recover(database: &Path, error: String) -> ! {
    eprintln!("Cannot open {}: {error}", database.display());
    let database = database.to_path_buf();
    app_log::init();
    gpui::Application::with_platform(gpui_platform::current_platform(false))
        .with_assets(assets::Assets)
        .run(move |cx: &mut App| {
            fonts::init(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([KeyBinding::new("secondary-q", Quit, None)]);
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            if recovery_window(database, error, cx).is_none() {
                cx.quit();
            }
            cx.activate(true);
        });
    std::process::exit(1);
}

fn main() {
    if let Some(code) = monocode_core::remote::ssh_askpass::maybe_run() {
        std::process::exit(code);
    }
    let cli_args: Vec<_> = std::env::args().skip(1).collect();
    if cli_args
        .first()
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        println!("Monocode Native {}", notifications::updater::version());
        return;
    }
    if cli_args.first().is_some_and(|a| a == "visual-mcp") {
        if let Err(error) = monocode_core::visual_bridge::mcp_stdio() {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    if cli_args.first().is_some_and(|a| a == "app-mcp") {
        if let Err(error) = monocode_core::mono::bridge::mcp_stdio() {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    if cli_args.first().is_some_and(|a| a == "visual") {
        match monocode_core::visual_bridge::client(&cli_args[1..]) {
            Ok(value) => {
                println!("{value}");
                if value.get("ok") == Some(&serde_json::Value::Bool(false)) {
                    std::process::exit(1);
                }
            }
            Err(error) => {
                println!("{}", serde_json::json!({"ok":false,"error":error}));
                std::process::exit(1);
            }
        }
        return;
    }
    if cli_args.first().is_some_and(|a| a == "app") {
        match monocode_core::mono::bridge::client(&cli_args[1..]) {
            Ok(value) => {
                println!("{value}");
                if value.get("ok") == Some(&serde_json::Value::Bool(false)) {
                    std::process::exit(1);
                }
            }
            Err(error) => {
                println!("{}", serde_json::json!({"ok":false,"error":error}));
                std::process::exit(1);
            }
        }
        return;
    }
    let mut args = std::env::args().skip(1);
    let mut fixture = false;
    let mut chat_fixture = false;
    let mut visual_fixture = false;
    // Development stays separate; release builds use the installed app's data.
    let mut use_monocode = bundle_uses_monocode_data().unwrap_or(!cfg!(debug_assertions));
    let mut monocode_db = monocode_core::store::monocode_database();
    let mut check_data = false;
    let mut explicit_cwd = false;
    let mut cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fixture" => fixture = true,
            "--chat-fixture" => chat_fixture = true,
            "--visual-fixture" => visual_fixture = true,
            "--dev-data" => use_monocode = false,
            "--monocode-data" => use_monocode = true,
            "--monocode-db" => {
                use_monocode = true;
                monocode_db = PathBuf::from(args.next().expect("--monocode-db needs a path"));
            }
            "--check-data" => check_data = true,
            "--cwd" => {
                explicit_cwd = true;
                cwd = PathBuf::from(args.next().expect("--cwd needs a path"));
            }
            "--help" | "-h" => {
                println!(
                    "monocode-gpui [--cwd PATH] [--dev-data | --monocode-data | --monocode-db PATH]\nDevelopment builds use a separate database; release builds use the installed MonoCode database.\n--dev-data opens an isolated development database using Monocode's existing schema.\n--monocode-data opens the existing desktop monocode.db directly.\n--monocode-db PATH opens a specific desktop database.\n--fixture, --chat-fixture and --visual-fixture add local samples to isolated development data only.\nvisual docs prints the native visual SDK reference.\nvisual check/show --input FILE validates or publishes native session visuals.\nvisual-mcp runs the session visual tool server over standard input/output.\n--check-data validates and lists the selected store read-only, then exits."
                );
                return;
            }
            _ => {
                eprintln!("Unknown option: {arg}");
                std::process::exit(2);
            }
        }
    }
    if use_monocode && (fixture || chat_fixture || visual_fixture) {
        eprintln!(
            "Fixtures require --dev-data; they cannot be written into your Monocode database."
        );
        std::process::exit(2);
    }
    let cwd = cwd
        .canonicalize()
        .unwrap_or(cwd)
        .to_string_lossy()
        .to_string();
    let database = if use_monocode {
        monocode_db
    } else {
        data_dir().join("monocode.db")
    };
    if !use_monocode
        && database
            .canonicalize()
            .ok()
            .zip(
                monocode_core::store::monocode_database()
                    .canonicalize()
                    .ok(),
            )
            .is_some_and(|(development, desktop)| development == desktop)
    {
        eprintln!(
            "The isolated development directory points at the desktop database. Choose a separate MONOCODE_NATIVE_DATA_DIR."
        );
        std::process::exit(2);
    }
    let mut db = if check_data {
        Store::read_monocode(&database)
    } else {
        Store::open_monocode(&database)
    }
    .unwrap_or_else(|error| {
        if !check_data {
            recover(&database, error);
        }
        eprintln!("Cannot open {}: {error}", database.display());
        std::process::exit(1);
    });
    if check_data {
        match db.sessions() {
            Ok(sessions) => eprintln!(
                "Database: {}\n{} saved sessions; existing Monocode schema; no import or migration.",
                database.display(),
                sessions.len()
            ),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return;
    }
    monocode_core::checkpoint::init(
        database
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("checkpoints"),
    );
    let saved = db.ui_state().unwrap_or_else(|e| {
        eprintln!("Cannot read workspace settings: {e}");
        None
    });
    let existing_project = if use_monocode {
        saved
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|state| {
                state["project"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                db.sessions()
                    .ok()
                    .and_then(|sessions| sessions.into_iter().find(|s| !s.archived).map(|s| s.cwd))
            })
    } else {
        None
    };
    // Opened from the Dock or Finder, macOS starts the app in `/`. Resume the
    // saved project instead of deriving a project from an internal chat path.
    let cwd = if let Some(project) = existing_project.filter(|_| !explicit_cwd) {
        project
    } else if explicit_cwd || std::path::Path::new(&cwd).parent().is_some() {
        cwd
    } else {
        db.sessions()
            .ok()
            .and_then(|sessions| sessions.into_iter().map(|s| s.cwd).find(|c| c != &cwd))
            .unwrap_or_else(|| std::env::var("HOME").unwrap_or(cwd))
    };
    if fixture {
        let s = db.create("codex", &cwd).expect("create fixture");
        db.title(s.id, "Scroll lab · 10,000 messages").unwrap();
        let mut t = Transcript::default();
        let started = Instant::now();
        for i in 0..10_000 {
            t.begin(if i % 2 == 0 { "user" } else { "assistant" });
            t.append(&format!("Message {i:05} · Native transcript stress fixture.\nUnicode stays intact: 🙂 漢字 café. Scroll up while another session streams.\nThis message is local fixture data; sending resumes a new real provider conversation."));
        }
        db.write_rows(s.id, 0, &t.rows).unwrap();
        eprintln!("Seeded {} rows in {:?}", t.rows.len(), started.elapsed());
    }
    if chat_fixture {
        let s = db.create("codex", &cwd).expect("create chat fixture");
        db.title(s.id, "Native chat · Markdown and tools").unwrap();
        db.write_rows(s.id, 0, &fixtures::chat().rows).unwrap();
    }
    if visual_fixture {
        let s = db.create("codex", &cwd).expect("create visual fixture");
        db.title(s.id, "Native visuals · Controls, charts and 3D")
            .unwrap();
        db.write_rows(s.id, 0, &fixtures::visuals().rows).unwrap();
        let s = db
            .create("claude", &cwd)
            .expect("create visual story fixture");
        db.title(s.id, "Native visuals · Charts inside an answer")
            .unwrap();
        db.write_rows(s.id, 0, &fixtures::visual_story().rows)
            .unwrap();
    }
    // Damage can also show only once the rows are read.
    let mut sessions = db
        .sessions()
        .unwrap_or_else(|error| recover(&database, error));
    if sessions.is_empty() {
        sessions.push(
            db.create("codex", &cwd)
                .unwrap_or_else(|error| recover(&database, error)),
        );
    }
    // Gather compact sidebar state before entering the platform event loop.
    // The shell does not query thousands of saved agents on the UI thread.
    let metadata = sessions
        .iter()
        .map(|s| (s.id, s.cwd.clone()))
        .collect::<Vec<_>>();
    let workspace = workspace::Workspace::restore(saved.as_deref(), &metadata, &cwd);
    let mut projects = workspace.projects;
    if !projects.contains(&workspace.project) {
        projects.push(workspace.project);
    }
    let sidebar_metadata = db.session_sidebar_metadata(&projects);
    let db = Arc::new(Mutex::new(db));
    app_log::init();
    let platform = gpui_platform::current_platform(false);
    let title_raster = particle_text::GlyphRaster(platform.text_system());
    gpui::Application::with_platform(platform)
        .with_assets(assets::Assets)
        .run(move |cx: &mut App| {
            #[cfg(debug_assertions)]
            dev_reload::install(cx);
            cx.set_global(title_raster);
            image_memory::init(cx);
            #[cfg(target_os = "macos")]
            memory_log::start(cx);
            frame_log::start(cx);
            gpu_trim::start(cx);
            #[cfg(target_os = "macos")]
            hang_watchdog::start(database.with_file_name("gpui-hangs"), cx);
            input::bind(cx);
            image_lightbox::bind(cx);
            composer_completion::bind(cx);
            file_editor::bind(cx);
            popover::bind(cx);
            cx.set_prompt_builder(modal::prompt_builder);
            explorer::bind(cx);
            history::bind(cx);
            diff_view::bind(cx);
            fonts::init(cx);
            terminal::bind(cx);
            let modifier = if cfg!(target_os = "macos") {
                "cmd"
            } else {
                "ctrl"
            };
            cx.bind_keys([KeyBinding::new(&format!("{modifier}-q"), Quit, None)]);
            shell::bind_keys(cx);
            app_menu::bind(cx);
            usage_footer::bind(cx);
            // The workspace may be hidden or another window focused.
            cx.on_action(|_: &Quit, cx| quit(cx));
            cx.on_should_quit(shell::exit::system_may_quit);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    quit(cx)
                }
            })
            .detach();
            let bounds = workspace.window.bounds(cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(bounds),
                    window_min_size: Some(size(px(820.), px(520.))),
                    window_decorations: workspace
                        .preferences
                        .wayland_decorations(cx.compositor_name()),
                    // Linux desktops match this to the .desktop file's
                    // StartupWMClass to show the app icon.
                    app_id: Some("dev.usemono.gpui".into()),
                    window_background: theme::window_backdrop(true),
                    // GPUI owns the custom chrome. AppKit must not reinterpret
                    // its controls as native titlebar double-click/drag gestures.
                    app_owns_titlebar_drag: cfg!(target_os = "macos"),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Monocode Native".into()),
                        // Windows also drops its caption: the app's drag areas
                        // hit-test as the caption and the frame still resizes.
                        appears_transparent: cfg!(any(target_os = "macos", target_os = "windows")),
                        traffic_light_position: if cfg!(target_os = "macos") {
                            // Original macOS chrome: 12 pt left inset, with
                            // 14 pt native buttons centered in the 40 pt bar.
                            Some(point(px(12.), px((theme::TITLE_BAR_HEIGHT - 14.) / 2.)))
                        } else {
                            None
                        },
                    }),
                    ..Default::default()
                },
                |window, cx| {
                    // Install the menu one frame later, after the first frame presents.
                    window.on_next_frame(|window, _| {
                        window.on_next_frame(|_, cx| app_menu::ready(cx));
                    });
                    // Off the launch path: it lists every conversation folder.
                    let cleanup = db.clone();
                    window.on_next_frame(move |_, cx| {
                        cx.background_executor()
                            .spawn(async move {
                                let result = cleanup
                                    .lock()
                                    .map_err(|error| error.to_string())
                                    .and_then(|store| store.sweep_thread_dirs());
                                if let Err(error) = result {
                                    eprintln!(
                                        "Cannot clean up deleted conversations' files: {error}"
                                    );
                                }
                            })
                            .detach();
                    });
                    let shell = cx.new(|cx| {
                        shell::Shell::new_with_metadata(
                            db,
                            sessions,
                            cwd,
                            saved,
                            sidebar_metadata,
                            cx,
                        )
                    });
                    shell.update(cx, |shell, cx| shell.focus_active(window, cx));
                    #[cfg(target_os = "macos")]
                    {
                        traffic_lights::pin(window, theme::TITLE_BAR_HEIGHT);
                        // AppKit rebuilds the buttons on some titlebar changes.
                        shell.update(cx, |_, cx| {
                            cx.observe_window_activation(window, |_, window, _| {
                                traffic_lights::pin(window, theme::TITLE_BAR_HEIGHT)
                            })
                            .detach();
                        });
                    }
                    window.activate_window();
                    shell
                },
            )
            .expect("open GPUI window");
            cx.activate(true);
        });
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use crate::{input, transcript::TranscriptView};
    use gpui::{Bounds, Entity, StyleRefinement};
    use gpui::{EntityInputHandler, ListOffset, TestAppContext};
    use monocode_core::transcript::Row;
    struct Surface {
        transcript: Entity<TranscriptView>,
        input: Entity<input::Input>,
    }
    impl Render for Surface {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .size_full()
                .child(
                    div().flex_1().min_h_0().child(
                        self.transcript
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    ),
                )
                .child(
                    self.input
                        .clone()
                        .cached(StyleRefinement::default().w_full().h(px(76.))),
                )
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_panicking_gcd_task_fails_without_stopping_other_tasks() {
        let pool =
            gpui::BackgroundExecutor::new(std::sync::Arc::new(gpui_apple::AppleDispatcher::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let failed = pool
            .spawn::<()>(async { panic!("injected task failure") })
            .fallible();
        let next = pool.clone();
        pool.spawn(async move {
            let cancelled = failed.await.is_none();
            let value = next.spawn(async { 42 }).await;
            tx.send((cancelled, value)).unwrap();
        })
        .detach();
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            (true, 42)
        );
    }

    #[test]
    fn bundle_plist_selects_the_data_mode() {
        let plist = |mode: &str| {
            format!("<dict>\n<key>MonocodeDataMode</key><string>{mode}</string>\n</dict>")
        };
        assert_eq!(plist_data_mode(&plist("monocode-data")), Some(true));
        assert_eq!(plist_data_mode(&plist("dev-data")), Some(false));
        assert_eq!(plist_data_mode(&plist("other")), None);
        assert_eq!(plist_data_mode("<dict></dict>"), None);
    }
    fn recovery_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "monocode-recovery-{name}-{}",
            monocode_core::mono::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn only_a_damaged_database_offers_a_reset() {
        let dir = recovery_dir("damaged");
        let database = dir.join("monocode.db");
        std::fs::write(&database, "this is not a database, ".repeat(400)).unwrap();
        let error = Store::open_monocode(&database).err().unwrap();
        assert!(damaged(&error), "{error}");
        assert!(!damaged("database is locked"));
        assert!(!damaged("unable to open database file"));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn resetting_keeps_every_file_and_a_failed_move_changes_nothing() {
        let dir = recovery_dir("aside");
        let database = dir.join("monocode.db");
        let files = [
            "monocode.db",
            "monocode.db-wal",
            "monocode.db.gpui.sqlite3",
            "monocode.db.gpui.sqlite3-shm",
        ];
        for file in files {
            std::fs::write(dir.join(file), file).unwrap();
        }
        std::fs::write(dir.join("other.txt"), "stays").unwrap();
        let aside = set_database_aside(&database, 7).unwrap();
        for file in files {
            assert!(!dir.join(file).exists());
            assert_eq!(std::fs::read_to_string(aside.join(file)).unwrap(), file);
        }
        assert!(dir.join("other.txt").exists());
        drop(Store::open_monocode(&database).unwrap());
        assert!(database.exists(), "the next launch starts a new one");
        // The same folder again: nothing is overwritten, nothing moves.
        assert!(set_database_aside(&database, 7).is_err());
        assert!(database.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
    #[gpui::test]
    fn a_damaged_database_shows_its_error_and_resets_only_after_confirming(
        cx: &mut TestAppContext,
    ) {
        let dir = recovery_dir("window");
        let database = dir.join("monocode.db");
        std::fs::write(&database, "broken").unwrap();
        let window = cx
            .update(|cx| recovery_window(database.clone(), "database is locked".into(), cx))
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("recovery-retry").is_some());
        assert!(visual.debug_bounds("recovery-reset").is_none());
        window
            .update(visual, |view, _, cx| {
                view.error = "file is not a database".into();
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        let reset = visual.debug_bounds("recovery-reset").unwrap().center();
        visual.simulate_click(reset, gpui::Modifiers::default());
        visual.run_until_parked();
        window
            .update(visual, |view, _, _| {
                assert!(view.confirming && view.notice.is_none());
            })
            .unwrap();
        assert!(database.exists(), "the first press only asks");
        let _ = std::fs::remove_dir_all(dir);
    }
    #[gpui::test]
    fn long_history_virtualizes_and_typing_does_not_rebuild_it(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(900.), px(700.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|cx| {
                        let transcript = cx.new(|_| TranscriptView::new());
                        let mut history = Transcript::default();
                        for _ in 0..10_000 {
                            history.begin("assistant");
                            history.append("A bounded block of text.\nA second line.");
                        }
                        transcript.update(cx, |v, cx| v.patch(0, history.rows, cx));
                        Surface {
                            transcript,
                            input: cx.new(input::Input::new),
                        }
                    })
                },
            )
            .unwrap()
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let root = window.root(cx).unwrap();
        let transcript = root.read_with(cx, |v, _| v.transcript.clone());
        let (passes, rendered) = transcript.read_with(cx, |t, _| (t.render_passes, t.rendered));
        assert!(
            rendered > 0 && rendered < 100,
            "expected viewport-sized work, rendered {rendered} rows"
        );
        window
            .update(cx, |v, w, cx| {
                v.input.update(cx, |i, cx| {
                    i.replace_text_in_range(None, "Typing 🙂 stays local", w, cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            transcript.read_with(cx, |t, _| t.render_passes),
            passes,
            "typing must not rerender the transcript entity"
        );
        window
            .update(cx, |v, _, cx| {
                v.transcript.update(cx, |t, cx| {
                    t.list.pause_following_tail();
                    t.list.scroll_to(ListOffset {
                        item_ix: 5000,
                        offset_in_item: px(7.),
                    });
                    let anchor = t.list.logical_scroll_top();
                    t.patch(
                        9999,
                        vec![Row {
                            role: "assistant".into(),
                            text: "Changed streaming tail".into(),
                            first: true,
                            sent_at: None,
                        }],
                        cx,
                    );
                    assert_eq!(t.list.logical_scroll_top().item_ix, anchor.item_ix);
                    assert_eq!(
                        t.list.logical_scroll_top().offset_in_item,
                        anchor.offset_in_item
                    );
                });
            })
            .unwrap();
    }
}
