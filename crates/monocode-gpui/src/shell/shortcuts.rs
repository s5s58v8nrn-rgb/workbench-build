//! Workspace fallback for orphaned GPUI focus and embedded AppKit previews.
//! Normal focused inputs keep the keymap's context ordering. Resolve from the
//! live keymap, including user overrides, rather than maintaining another list
//! of physical shortcuts.
use super::*;
use gpui::{Action, KeyContext, Keystroke, WeakEntity};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
mod macos;

#[derive(Default)]
struct Forwarding {
    native: Cell<bool>,
    handled: Cell<bool>,
    chord_deadline: Cell<Option<Instant>>,
}
pub(super) struct Shortcuts {
    _keys: Subscription,
    #[cfg(target_os = "macos")]
    _native: Option<macos::NativeKeys>,
}

fn workspace_action(action: &dyn Action) -> bool {
    let name = action.name();
    (name.starts_with("workspace::")
        && !matches!(
            name,
            "workspace::FocusNext" | "workspace::FocusPrevious" | "workspace::DismissMenu"
        ))
        || name == "application::Quit"
}

/// Keymap owns precedence, disabled bindings, physical-key matching and chords.
fn candidates(keys: &[Keystroke], cx: &App) -> Vec<KeyBinding> {
    let context = KeyContext::parse("Workspace").expect("static workspace key context");
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let contexts = [context];
    let (complete, _) = keymap.bindings_for_input(keys, &contexts);
    complete
        .into_iter()
        .chain(keymap.possible_next_bindings_for_input(keys, &contexts))
        .filter(|binding| workspace_action(binding.action()))
        .collect()
}

pub(super) fn install(owner: WeakEntity<Shell>, window: &Window, cx: &mut App) -> Shortcuts {
    let window_id = window.window_handle().window_id();
    let forwarding = Rc::new(Forwarding::default());
    #[cfg(target_os = "macos")]
    let native = macos::NativeKeys::new(window, forwarding.clone());
    let pending = RefCell::new(Vec::<Keystroke>::new());
    let keys = cx.intercept_keystrokes(move |event, window, cx| {
        if window.window_handle().window_id() != window_id {
            return;
        }
        let Some(owner) = owner.upgrade() else {
            return;
        };
        let root = owner.read(cx).focus.clone();
        let native = forwarding.native.get();
        let now = Instant::now();
        if forwarding
            .chord_deadline
            .get()
            .is_some_and(|until| now >= until)
        {
            pending.borrow_mut().clear();
            forwarding.chord_deadline.set(None);
        }
        if !native && root.contains_focused(window, cx) && pending.borrow().is_empty() {
            return;
        }
        // Modifier release observations are not strokes in a shortcut chord.
        if matches!(
            event.keystroke.key.as_str(),
            "control" | "platform" | "alt" | "shift" | "function"
        ) {
            return;
        }
        let mut sequence = pending.borrow_mut();
        sequence.push(event.keystroke.clone());
        let mut matches = candidates(&sequence, cx);
        if matches.is_empty() && sequence.len() > 1 {
            sequence.clear();
            sequence.push(event.keystroke.clone());
            matches = candidates(&sequence, cx);
        }
        let action = matches
            .iter()
            .find(|binding| binding.match_keystrokes(sequence.as_slice()) == Some(false))
            .map(|binding| binding.action().boxed_clone());
        let partial = action.is_none() && !matches.is_empty();
        if !partial {
            sequence.clear();
        }
        drop(sequence);
        forwarding
            .chord_deadline
            .set(partial.then(|| now + Duration::from_secs(1)));
        if let Some(action) = action {
            if !native && !root.contains_focused(window, cx) {
                // Repair lost GPUI focus without disturbing an embedded native
                // view's selection or its first-responder ownership.
                owner.update(cx, |shell, cx| shell.focus_workspace(window, cx));
            }
            root.dispatch_action(action.as_ref(), window, cx);
            forwarding.handled.set(true);
            cx.stop_propagation();
        } else if partial {
            forwarding.handled.set(true);
            cx.stop_propagation();
        } else if native {
            // The monitor re-delivers the original event to AppKit. Prevent
            // the stale GPUI input from processing Copy, typing, IME, etc.
            cx.stop_propagation();
        }
    });
    Shortcuts {
        _keys: keys,
        #[cfg(target_os = "macos")]
        _native: native,
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn command_l_focuses_the_active_session_prompt(cx: &mut TestAppContext) {
        use gpui::Focusable;

        cx.update(|cx| {
            crate::input::bind(cx);
            super::super::bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, first_session, second_session) = super::super::tests::window(cx);
        for session_id in [first_session, second_session] {
            for orphaned_focus in [false, true] {
                let source_focus = window
                    .update(cx, |shell, window, cx| {
                        shell.open(session_id, window, cx);
                        let source_focus = if orphaned_focus {
                            cx.focus_handle()
                        } else {
                            shell.sidebar_focus.clone()
                        };
                        window.focus(&source_focus, cx);
                        source_focus
                    })
                    .unwrap();
                cx.refresh().unwrap();
                cx.simulate_keystrokes(window.into(), "cmd-l");
                cx.run_until_parked();
                window
                    .update(cx, |shell, window, cx| {
                        assert_eq!(shell.workspace.active, Some(session_id));
                        assert!(
                            shell.sessions[&session_id]
                                .read(cx)
                                .input
                                .focus_handle(cx)
                                .is_focused(window)
                        );
                        assert!(!source_focus.is_focused(window));
                    })
                    .unwrap();
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn command_l_settings_support_remapping_disabling_and_reset(cx: &mut TestAppContext) {
        cx.update(|cx| {
            super::super::bind_keys(cx);
            let mut preferences = crate::settings::Preferences::default();
            for (override_keys, expected_label) in [
                (None, Some("⌘L")),
                (Some(Some("cmd-alt-l")), Some("⌘⌥L")),
                (Some(None), None),
                (None, Some("⌘L")),
            ] {
                match override_keys {
                    Some(shortcut) => {
                        preferences
                            .keybindings
                            .insert("App: Focus Prompt".into(), shortcut.map(str::to_owned));
                    }
                    None => {
                        preferences.keybindings.remove("App: Focus Prompt");
                    }
                }
                crate::settings::apply_keybindings(&preferences, cx);
                assert_eq!(
                    crate::settings::command_shortcut(&preferences, "App: Focus Prompt").as_deref(),
                    expected_label
                );
                let expected_shortcut = override_keys.unwrap_or(Some("cmd-l"));
                for shortcut in ["cmd-l", "cmd-alt-l"] {
                    let keys = [gpui::Keystroke::parse(shortcut).unwrap()];
                    let bound = super::candidates(&keys, cx)
                        .iter()
                        .any(|binding| binding.action().name() == "workspace::FocusPrompt");
                    assert_eq!(bound, Some(shortcut) == expected_shortcut);
                }
            }
        });
    }

    #[gpui::test]
    fn lost_focus_shortcuts_follow_live_remaps_and_disabled_bindings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::input::bind(cx);
            super::super::bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, _, _) = super::super::tests::window(cx);
        cx.refresh().unwrap();
        let orphan = window
            .update(cx, |_, window, cx| {
                let orphan = cx.focus_handle();
                window.focus(&orphan, cx);
                orphan
            })
            .unwrap();
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        cx.simulate_keystrokes(window.into(), &format!("{modifier}-b"));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(!shell.workspace.sidebar_visible))
            .unwrap();
        for (binding, stroke, expected) in [
            (None, format!("{modifier}-b"), false),
            (
                Some(format!("{modifier}-alt-b")),
                format!("{modifier}-b"),
                false,
            ),
            (
                Some(format!("{modifier}-alt-b")),
                format!("{modifier}-alt-b"),
                true,
            ),
            (
                Some(format!("{modifier}-alt-y {modifier}-alt-b")),
                format!("{modifier}-alt-y {modifier}-alt-b"),
                false,
            ),
        ] {
            window
                .update(cx, |shell, window, cx| {
                    shell
                        .workspace
                        .preferences
                        .keybindings
                        .insert("App: Toggle Sidebar".into(), binding);
                    crate::settings::apply_keybindings(&shell.workspace.preferences, cx);
                    window.focus(&orphan, cx);
                })
                .unwrap();
            cx.simulate_keystrokes(window.into(), &stroke);
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.workspace.sidebar_visible, expected)
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn project_switch_custom_punctuation_shortcuts_cycle_from_all_surfaces(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            crate::input::bind(cx);
            crate::terminal::bind(cx);
            crate::file_editor::bind(cx);
            crate::popover::bind(cx);
            super::super::bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, _, second) = super::super::tests::window(cx);
        let temp_file =
            std::env::temp_dir().join(format!("monocode-u1-preview-{}.txt", std::process::id()));
        std::fs::write(&temp_file, "preview content").unwrap();
        let temp_path = temp_file.to_string_lossy().into_owned();

        window
            .update(cx, |shell, window, cx| {
                shell.workspace.add_project("/work/empty-project");
                shell
                    .workspace
                    .preferences
                    .keybindings
                    .insert("Project: Previous".into(), Some("cmd-;".into()));
                shell
                    .workspace
                    .preferences
                    .keybindings
                    .insert("Project: Next".into(), Some("cmd-'".into()));
                crate::settings::apply_keybindings(&shell.workspace.preferences, cx);
                shell.open(second, window, cx);
                assert_eq!(
                    shell.workspace.visible_project_order(),
                    vec![
                        "/work/another-project",
                        "/work/monocode",
                        "/work/empty-project"
                    ]
                );
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();
        cx.refresh().unwrap();

        // Forward wrap-around from session -> empty project -> another-project -> monocode.
        for expected in [
            "/work/empty-project",
            "/work/another-project",
            "/work/monocode",
        ] {
            cx.simulate_keystrokes(window.into(), "cmd-'");
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.workspace.project, expected);
                })
                .unwrap();
        }
        // Backward wrap-around with rapid consecutive presses.
        cx.simulate_keystrokes(window.into(), "cmd-; cmd-;");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/empty-project");
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-;");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();

        // Chinese IME fullwidth punctuation shortcuts work in both directions.
        cx.dispatch_keystroke(window.into(), gpui::Keystroke::parse("cmd-’").unwrap());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/empty-project");
            })
            .unwrap();
        cx.dispatch_keystroke(window.into(), gpui::Keystroke::parse("cmd-；").unwrap());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();

        // Plain punctuation never switches projects.
        for plain in [";", "'", "；", "’"] {
            cx.dispatch_keystroke(
                window.into(),
                gpui::Keystroke::parse(plain).unwrap().with_simulated_ime(),
            );
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.workspace.project, "/work/monocode");
                })
                .unwrap();
        }

        // Open shell menu: shortcut dismisses menu and switches.
        window
            .update(cx, |shell, window, cx| {
                shell.open_menu(
                    super::super::MenuTarget::Header,
                    super::super::Anchor::Point(gpui::point(gpui::px(40.), gpui::px(40.))),
                    window,
                    cx,
                );
                assert!(shell.menu.is_some());
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-'");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.menu.is_none());
                assert_eq!(shell.workspace.project, "/work/empty-project");
            })
            .unwrap();

        // Settings view: shortcut closes settings and switches.
        window
            .update(cx, |shell, window, cx| {
                shell.open_settings(crate::settings::Section::General, window, cx);
                assert!(shell.settings.is_some());
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-;");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.settings.is_none());
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();

        // App view (Notes): shortcut leaves app view and switches.
        window
            .update(cx, |shell, window, cx| {
                shell.open_notes(window, cx);
                assert!(shell.app_view_open());
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-;");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/another-project");
            })
            .unwrap();

        // File preview pane: shortcut switches cleanly.
        window
            .update(cx, |shell, window, cx| {
                shell.open_path_in_app(&temp_path, window, cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-'");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();

        // Terminal dock focused: shortcut switches cleanly.
        window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(super::super::ToggleTerminal), cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-'");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/empty-project");
            })
            .unwrap();

        // Mono chat: shortcut leaves Mono and switches cleanly.
        window
            .update(cx, |shell, window, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.dismiss_settings(window, cx));
                assert!(shell.mono_active(cx));
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-;");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();

        // Single-project workspace stays quiet on both directions.
        window
            .update(cx, |shell, _, _| {
                shell.workspace.projects = vec!["/work/monocode".into()];
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "cmd-' cmd-;");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();

        let _ = std::fs::remove_file(&temp_file);
    }

    #[gpui::test]
    fn project_switch_does_not_revert_on_cross_project_split_or_mono_tab(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::input::bind(cx);
            super::super::bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, first, second) = super::super::tests::window(cx);
        window
            .update(cx, |shell, window, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let mono_id = window
            .update(cx, |shell, window, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.dismiss_settings(window, cx));
                let crate::workspace::TitleTab::Mono { id, .. } =
                    shell.active_title_tab(cx).unwrap()
                else {
                    panic!("expected Mono tab");
                };
                id
            })
            .unwrap();
        window
            .update(cx, |shell, window, cx| {
                shell
                    .workspace
                    .preferences
                    .keybindings
                    .insert("Project: Previous".into(), Some("cmd-;".into()));
                shell
                    .workspace
                    .preferences
                    .keybindings
                    .insert("Project: Next".into(), Some("cmd-'".into()));
                crate::settings::apply_keybindings(&shell.workspace.preferences, cx);

                // Create a split tab keyed by `first` (/work/another-project)
                // beside a Mono pane owned by /work/monocode, with focus on the
                // cross-project Mono pane, and remember it as scope_focus for
                // /work/another-project.
                shell.open(first, window, cx);
                let mono_pane = shell.workspace.next_pane_id();
                shell.workspace.mono_panes.insert(
                    mono_pane,
                    crate::workspace::TitleTab::Mono {
                        id: mono_id.clone(),
                        project: "/work/monocode".into(),
                        worktree: "/work/monocode".into(),
                    },
                );
                shell
                    .workspace
                    .split(mono_pane, crate::pane_layout::SplitDir::Right);
                let tab = shell.workspace.tab_of(first).unwrap();
                shell.workspace.focused.insert(tab, mono_pane);
                let scope_a = format!(
                    "{}\0{}",
                    monocode_core::files::path_key("/work/another-project"),
                    monocode_core::files::path_key("/work/another-project")
                );
                shell
                    .workspace
                    .scope_focus
                    .insert(scope_a, crate::workspace::TitleTab::Session(tab));

                // Start on /work/monocode and switch to /work/another-project.
                shell.open(second, window, cx);
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();
        cx.refresh().unwrap();

        cx.simulate_keystrokes(window.into(), "cmd-'");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/another-project");
                assert_eq!(shell.workspace.active, Some(first));
            })
            .unwrap();

        // Also guard against a Mono remembered in /work/another-project while
        // that Mono is docked in a split pane belonging to /work/monocode.
        window
            .update(cx, |shell, window, cx| {
                let mono_tab = crate::workspace::TitleTab::Mono {
                    id: mono_id.clone(),
                    project: "/work/another-project".into(),
                    worktree: "/work/another-project".into(),
                };
                if !shell.workspace.title_order.contains(&mono_tab) {
                    shell.workspace.title_order.push(mono_tab.clone());
                }
                let scope_a = format!(
                    "{}\0{}",
                    monocode_core::files::path_key("/work/another-project"),
                    monocode_core::files::path_key("/work/another-project")
                );
                shell.workspace.scope_focus.insert(scope_a, mono_tab);
                shell.open(second, window, cx);
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();
        cx.refresh().unwrap();

        cx.simulate_keystrokes(window.into(), "cmd-'");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.project, "/work/another-project");
                assert_eq!(shell.workspace.active, Some(first));
            })
            .unwrap();
    }
}
