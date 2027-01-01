use super::*;
use crate::quick_composer::{Launch, QuickComposer};
use monocode_core::{agent::Settings, store::Store};
use std::path::{Path, PathBuf};

// Store::adopt_attachments moves each original immediately. Copy instead so
// even a failure on the last image leaves the entire draft retryable.
fn prepare_launch(
    store: &mut Store,
    launch: &Launch,
    settings: &Settings,
    staging: &Path,
) -> Result<(Session, Vec<PathBuf>), String> {
    let summary = store.create(launch.kind.id(), &launch.cwd)?;
    let prepare = || -> Result<Vec<PathBuf>, String> {
        store.save_agent_settings(summary.id, settings)?;
        let mut paths = launch.attachments.clone();
        for path in &mut paths {
            if !launch.staged_attachments.contains(path) {
                continue;
            }
            if path.parent() != Some(staging)
                || !path.symlink_metadata().is_ok_and(|meta| meta.is_file())
            {
                return Err(format!("Invalid staged attachment: {}", path.display()));
            }
            if let Some(dir) = store.thread_attachments_dir(summary.id)? {
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                *path = monocode_core::files::copy_path(path, &dir)?.into();
            }
        }
        monocode_core::composer::validate_attachments(&paths)?;
        Ok(paths)
    };
    match prepare() {
        Ok(paths) => Ok((summary, paths)),
        Err(error) => match store.delete(summary.id) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(format!("{error}; {cleanup}")),
        },
    }
}

impl Shell {
    pub(super) fn configure_quick_composer(&mut self, cx: &mut Context<Self>) {
        if let Some(receiver) = self.quick.configure(&self.workspace.preferences) {
            self.quick.task = Some(cx.spawn(async move |this, cx| {
                while receiver.recv().await.is_ok() {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.toggle_quick_composer(window, cx)
                    });
                }
            }));
        }
    }
    fn toggle_quick_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(handle) = self.quick.window
            && handle
                .update(cx, |view, window, cx| {
                    let shown = view.shown();
                    if shown {
                        view.dismiss(window, cx);
                    }
                    shown
                })
                .unwrap_or(false)
        {
            return;
        }
        self.show_quick_composer(window, cx);
    }
    /// The project and model a fresh show starts from: the last launch while
    /// its project is still open, else the current project's defaults.
    fn quick_choice(&self, cx: &App) -> crate::quick_composer::Launch {
        let cwd = self.workspace.project.clone();
        let new = self.new_chat_choice(&cwd);
        let initial = crate::quick_composer::Launch::choice(
            cwd.clone(),
            new.kind,
            new.model,
            crate::conversation::default_access(cx),
        );
        let mut choice = self
            .quick
            .last
            .clone()
            .filter(|v| self.workspace.projects.contains(&v.cwd))
            .unwrap_or(initial);
        choice.access = crate::conversation::default_access(cx);
        choice
    }
    /// The menu bar's Quick Composer: brings the composer forward rather
    /// than dismissing it, and never raises the workspace window.
    pub(super) fn show_quick_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choice = self.quick_choice(cx);
        let projects = self.workspace.projects.clone();
        let appearance = self.workspace.project_appearance.clone();
        if let Some(handle) = self.quick.window
            && handle
                .update(cx, |view, window, cx| {
                    view.reopen(projects.clone(), appearance.clone(), choice.clone(), cx);
                    view.focus(window, cx);
                })
                .is_ok()
        {
            return;
        }
        let display = cx.primary_display();
        let size = gpui::size(
            px(crate::quick_composer::WIDTH),
            px(crate::quick_composer::INITIAL_HEIGHT),
        );
        // Centered, a little down from the top of the work area, like Spotlight.
        let bounds = match &display {
            Some(display) => {
                let area = display.visible_bounds();
                gpui::Bounds {
                    origin: gpui::point(
                        area.origin.x + (area.size.width - size.width) / 2.,
                        area.origin.y + area.size.height * crate::quick_composer::TOP_FRACTION,
                    ),
                    size,
                }
            }
            None => gpui::Bounds::centered(None, size, cx),
        };
        let handle = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                display_id: display.map(|d| d.id()),
                kind: gpui::WindowKind::PopUp,
                titlebar: None,
                is_resizable: false,
                is_minimizable: false,
                window_background: crate::theme::window_backdrop(true),
                app_id: Some("dev.usemono.quick-composer".into()),
                ..Default::default()
            },
            move |window, cx| {
                #[cfg(all(target_os = "macos", not(test)))]
                crate::traffic_lights::floating_panel(window, false);
                let view = cx.new(|cx| {
                    crate::quick_composer::QuickComposer::new(projects, appearance, choice, cx)
                });
                view.update(cx, |v, cx| v.focus(window, cx));
                view
            },
        );
        match handle {
            Ok(handle) => {
                let view = handle.update(cx, |_, _, cx| cx.entity()).unwrap();
                let events =
                    cx.subscribe_in(&view, window, move |this, _, launch: &Launch, _, cx| {
                        this.launch_quick_composer(launch.clone(), handle, cx);
                    });
                self.quick.events = Some(events);
                self.quick.window = Some(handle);
            }
            Err(e) => self.quick.error = Some(e.to_string()),
        }
    }
    fn launch_quick_composer(
        &mut self,
        launch: Launch,
        handle: gpui::WindowHandle<QuickComposer>,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let choice = launch.clone();
        let account = crate::accounts::get(cx)
            .map(|a| a.read(cx).selected(launch.kind, &launch.cwd))
            .unwrap_or_default();
        let work = cx.background_executor().spawn(async move {
            let mut store = locked(&store)?;
            let settings = Settings {
                account,
                model: choice.model.clone(),
                access: choice.access,
                effort: choice.effort.clone(),
                fast: choice.fast,
                new_worktree: choice.new_worktree,
                worktree_base: choice.worktree_base.clone(),
                worktree_cwd: choice.worktree_cwd.clone(),
                ..Default::default()
            };
            let (summary, attachments) = prepare_launch(
                &mut store,
                &choice,
                &settings,
                &crate::quick_composer::paste_staging_dir(),
            )?;
            Ok::<_, String>((summary, settings, attachments))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, settings, attachments)) => {
                    this.quick.last = Some(Launch {
                        prompt: String::new(),
                        attachments: Vec::new(),
                        staged_attachments: Vec::new(),
                        ..launch.clone()
                    });
                    crate::conversation::remember_access(launch.access, cx);
                    crate::pickers::remember_model(launch.kind, launch.model.clone(), cx);
                    let originals: Vec<_> = launch
                        .attachments
                        .iter()
                        .zip(&attachments)
                        .filter(|(from, to)| from != to)
                        .map(|(from, _)| from.clone())
                        .collect();
                    let id = summary.id;
                    if !this.workspace.projects.contains(&launch.cwd) {
                        this.workspace.projects.push(launch.cwd.clone());
                    }
                    this.add(summary, cx);
                    this.sessions[&id].update(cx, |v, cx| {
                        v.quick_attach(attachments, cx);
                        v.quick_submit(launch.prompt.clone(), settings, cx)
                    });
                    let cleared = handle
                        .update(cx, |view, window, cx| {
                            view.finish_launch(&launch, Ok(()), window, cx)
                        })
                        .unwrap_or(false);
                    if cleared && !originals.is_empty() {
                        cx.background_executor()
                            .spawn(async move {
                                for path in originals {
                                    let _ = std::fs::remove_file(path);
                                }
                            })
                            .detach();
                    }
                    this.order.retain(|i| *i != id);
                    this.order.insert(0, id);
                    if launch.foreground {
                        this.workspace.project = launch.cwd;
                        this.close_settings(window, cx);
                        this.activate_session(id, window, cx);
                        window.activate_window();
                        cx.activate(true);
                    }
                    this.invalidate_chrome(cx);
                    this.persist(cx);
                    cx.notify();
                }
                Err(e) => {
                    let _ = handle.update(cx, |view, window, cx| {
                        view.finish_launch(&launch, Err(e.clone()), window, cx)
                    });
                    this.error = Some(e);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_creation_settings_and_first_or_last_copy_leave_a_retryable_launch() {
        let root = std::env::temp_dir().join(monocode_core::mono::new_id());
        let staging = root.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let db = root.join("launch_test.db");
        let mut store = Store::open(&db).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        let settings = Settings::default();
        let mut launch = Launch::choice(
            root.to_string_lossy().into_owned(),
            Kind::Codex,
            None,
            settings.access,
        );
        launch.prompt = "retry this".into();
        let first = staging.join("first.png");
        let last = staging.join("last.png");
        let external = root.join("user.txt");
        launch.attachments = vec![first.clone(), external.clone(), last.clone()];
        launch.staged_attachments = vec![first.clone(), last.clone()];
        for (index, path) in launch.attachments.iter().enumerate() {
            std::fs::write(path, [index as u8]).unwrap();
        }
        for table in ["native_sessions", "native_settings"] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER fail BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT,'injected'); END;"
            ))
            .unwrap();
            let result = prepare_launch(&mut store, &launch, &settings, &staging);
            assert!(matches!(result, Err(e) if e.contains("injected")));
            conn.execute_batch("DROP TRIGGER fail").unwrap();
            assert!(store.sessions().unwrap().is_empty());
        }
        for path in [&first, &last] {
            let hidden = root.join("unavailable");
            std::fs::rename(path, &hidden).unwrap();
            assert!(prepare_launch(&mut store, &launch, &settings, &staging).is_err());
            std::fs::rename(&hidden, path).unwrap();
            assert!(store.sessions().unwrap().is_empty());
        }
        let (session, files) = prepare_launch(&mut store, &launch, &settings, &staging).unwrap();
        let dir = store.thread_attachments_dir(session.id).unwrap().unwrap();
        assert_eq!(
            files,
            vec![dir.join("first.png"), external, dir.join("last.png")]
        );
        for (index, path) in files.iter().enumerate() {
            assert_eq!(std::fs::read(path).unwrap(), [index as u8]);
            assert_eq!(
                std::fs::read(&launch.attachments[index]).unwrap(),
                [index as u8]
            );
        }
        drop(conn);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
