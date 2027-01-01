//! Rebuild overrides from the original native keymap, preserving each action's
//! focus predicate. Resetting restores defaults without accumulating bindings.
use super::Preferences;
use gpui::{App, Global, KeyBinding, Keystroke};
use std::collections::{HashMap, HashSet};
struct Defaults {
    bindings: Vec<KeyBinding>,
    applied: HashMap<String, Option<String>>,
    layout_id: String,
    initialized: bool,
}
impl Global for Defaults {}
pub(crate) fn apply(prefs: &Preferences, cx: &mut App) {
    let layout_id = cx.keyboard_layout().id().to_owned();
    if !cx.has_global::<Defaults>() {
        let bindings = cx.key_bindings().borrow().bindings().cloned().collect();
        cx.set_global(Defaults {
            bindings,
            applied: HashMap::new(),
            layout_id: String::new(),
            initialized: false,
        });
    }
    if cx.global::<Defaults>().initialized
        && cx.global::<Defaults>().applied == prefs.keybindings
        && cx.global::<Defaults>().layout_id == layout_id
    {
        return;
    }
    let baseline = cx.global::<Defaults>().bindings.clone();
    let mapper = cx.keyboard_mapper().clone();
    let mut bindings = Vec::new();
    let mut rebound = HashSet::new();
    for binding in baseline {
        let Some(command) = command(&binding) else {
            push_with_ime_aliases(&mut bindings, binding, mapper.as_ref());
            continue;
        };
        let Some(override_) = prefs.keybindings.get(command) else {
            push_with_ime_aliases(&mut bindings, binding, mapper.as_ref());
            continue;
        };
        if let Some(shortcut) = override_
            && rebound.insert((command, binding.action().name()))
            && let Some(canonical) = canonical_shortcut(shortcut)
            && let Ok(custom) = KeyBinding::load(
                &canonical,
                binding.action().boxed_clone(),
                binding.predicate(),
                false,
                binding.action_input(),
                mapper.as_ref(),
            )
        {
            push_with_ime_aliases(&mut bindings, custom, mapper.as_ref());
        }
    }
    cx.clear_key_bindings();
    cx.bind_keys(bindings);
    {
        let defaults = cx.global_mut::<Defaults>();
        defaults.applied = prefs.keybindings.clone();
        defaults.layout_id = layout_id;
        defaults.initialized = true;
    }
    crate::app_menu::install(prefs, cx);
}

fn has_shortcut_modifier(stroke: &Keystroke) -> bool {
    stroke.modifiers.platform || stroke.modifiers.control || stroke.modifiers.alt
}

fn ascii_punctuation_key(key: &str) -> Option<&'static str> {
    match key {
        "；" => Some(";"),
        "’" | "‘" | "＇" => Some("'"),
        "，" => Some(","),
        "。" | "．" => Some("."),
        "／" => Some("/"),
        "＼" | "、" => Some("\\"),
        "【" | "「" | "［" => Some("["),
        "】" | "」" | "］" => Some("]"),
        "－" => Some("-"),
        "＝" => Some("="),
        "｀" | "·" => Some("`"),
        "：" => Some(":"),
        "“" | "”" | "＂" => Some("\""),
        _ => None,
    }
}

fn ime_punctuation_aliases(key: &str) -> &'static [&'static str] {
    match key {
        ";" => &["；"],
        "'" => &["’", "‘", "＇"],
        "," => &["，"],
        "." => &["。", "．"],
        "/" => &["／"],
        "\\" => &["＼", "、"],
        "[" => &["【", "「", "［"],
        "]" => &["】", "」", "］"],
        "-" => &["－"],
        "=" => &["＝"],
        "`" => &["｀", "·"],
        ":" => &["："],
        "\"" => &["“", "”", "＂"],
        _ => &[],
    }
}

fn canonical_shortcut(shortcut: &str) -> Option<String> {
    let mut parts = Vec::new();
    for token in shortcut.split_whitespace() {
        let mut stroke = Keystroke::parse(token).ok()?;
        if has_shortcut_modifier(&stroke)
            && let Some(ascii) = ascii_punctuation_key(&stroke.key)
        {
            stroke.key = ascii.to_owned();
        }
        parts.push(stroke.unparse());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn push_with_ime_aliases(
    bindings: &mut Vec<KeyBinding>,
    binding: KeyBinding,
    mapper: &dyn gpui::PlatformKeyboardMapper,
) {
    let aliases: Vec<String> = if binding.keystrokes().len() == 1 {
        let stroke = binding.keystrokes()[0].inner();
        if has_shortcut_modifier(stroke) {
            ime_punctuation_aliases(&stroke.key)
                .iter()
                .map(|alias| {
                    let mut variant = stroke.clone();
                    variant.key = (*alias).to_owned();
                    variant.unparse()
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let action = (!aliases.is_empty()).then(|| binding.action().boxed_clone());
    let predicate = binding.predicate();
    let action_input = binding.action_input();
    // Primary ASCII binding comes first so native menu equivalents display cleanly.
    bindings.push(binding);
    if let Some(action) = action {
        for alias in aliases {
            if let Ok(extra) = KeyBinding::load(
                &alias,
                action.boxed_clone(),
                predicate.clone(),
                false,
                action_input.clone(),
                mapper,
            ) {
                bindings.push(extra);
            }
        }
    }
}
fn command(binding: &KeyBinding) -> Option<&'static str> {
    let keys = binding.keystrokes().first()?.unparse();
    Some(match binding.action().name() {
        "workspace::GoToFile" => "App: Go to File",
        "workspace::OpenCommandPalette" => "App: Command Palette",
        "workspace::OpenSettings" => "App: Settings",
        "workspace::FocusSearch" => "App: Search",
        "workspace::FocusPrompt" => "App: Focus Prompt",
        "workspace::OpenProject" => "App: Open Project",
        "workspace::OpenLocalFile" => "App: Open File",
        "workspace::ToggleSidebar" => "App: Toggle Sidebar",
        "workspace::ToggleRightPanel" => "App: Toggle Session Sidebar",
        "workspace::SwitchModel" => "App: Switch Model",
        "workspace::NewCodex" if keys.ends_with("-t") => "Tab: New",
        "workspace::CloseOtherTabs" => "Tab: Close Others",
        "workspace::CloseAllTabs" => "Tab: Close All",
        "workspace::NextTab" if keys == "ctrl-tab" => "Tab: Cycle Next",
        "workspace::PreviousTab" if keys == "ctrl-shift-tab" => "Tab: Cycle Previous",
        "workspace::NextTab" => "Tab: Next",
        "workspace::PreviousTab" => "Tab: Previous",
        "workspace::VisitBack" => "Tab: Back",
        "workspace::VisitForward" => "Tab: Forward",
        "workspace::CloseTab" => "Pane: Close",
        "workspace::ArchiveSession" => "Session: Archive",
        "workspace::PreviousSession" => "Session: Previous",
        "workspace::NextSession" => "Session: Next",
        "workspace::PreviousSessionInTab" => "Session: Previous in Current Tab",
        "workspace::NextSessionInTab" => "Session: Next in Current Tab",
        "workspace::PreviousProject" => "Project: Previous",
        "workspace::NextProject" => "Project: Next",
        "workspace::MoveProjectBack" => "Project: Move Back",
        "workspace::MoveProjectForward" => "Project: Move Forward",
        "workspace::SplitRight" => "Pane: Split Right",
        "workspace::SplitDown" => "Pane: Split Down",
        "workspace::FocusPaneLeft" => "Pane: Focus Left",
        "workspace::FocusPaneRight" => "Pane: Focus Right",
        "workspace::FocusPaneUp" => "Pane: Focus Up",
        "workspace::FocusPaneDown" => "Pane: Focus Down",
        "workspace::NewTerminal" => "Terminal: New",
        "workspace::SplitTerminal" => "Terminal: Split Right",
        "workspace::ToggleTerminal" => "Terminal: Toggle Dock",
        "file_editor::Find" => "Editor: Find",
        "file_editor::Replace" => "Editor: Replace",
        "workspace::ZoomIn" | "image_lightbox::ZoomIn" => "View: Zoom In",
        "workspace::ZoomOut" | "image_lightbox::ZoomOut" => "View: Zoom Out",
        "workspace::ResetZoom" | "image_lightbox::ResetZoom" => "View: Reset Zoom",
        "workspace::Reload" => "View: Reload",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{KeyContext, TestAppContext};

    fn matches_action(cx: &App, stroke: &str, action_name: &str) -> bool {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let keys = [Keystroke::parse(stroke).unwrap()];
        let contexts = [KeyContext::parse("Workspace").unwrap()];
        let (bindings, _) = keymap.bindings_for_input(&keys, &contexts);
        bindings.iter().any(|b| b.action().name() == action_name)
    }

    #[gpui::test]
    fn punctuation_overrides_match_ascii_and_chinese_ime_without_affecting_typing(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            crate::shell::bind_keys(cx);
            let mut prefs = Preferences::default();
            prefs
                .keybindings
                .insert("Project: Previous".into(), Some("cmd-;".into()));
            prefs
                .keybindings
                .insert("Project: Next".into(), Some("cmd-'".into()));
            cx.set_global(prefs.clone());
            crate::app_menu::ready(cx);
            apply(&prefs, cx);

            assert!(matches_action(cx, "cmd-;", "workspace::PreviousProject"));
            assert!(matches_action(cx, "cmd-；", "workspace::PreviousProject"));
            assert!(matches_action(cx, "cmd-'", "workspace::NextProject"));
            assert!(matches_action(cx, "cmd-’", "workspace::NextProject"));
            assert!(matches_action(cx, "cmd-‘", "workspace::NextProject"));
            assert!(matches_action(cx, "cmd-＇", "workspace::NextProject"));

            // Primary binding stays ASCII so native menu equivalents display cleanly.
            {
                let keymap = cx.key_bindings();
                let keymap = keymap.borrow();
                let prev = keymap
                    .bindings_for_action(&crate::shell::PreviousProject)
                    .next()
                    .unwrap();
                let next = keymap
                    .bindings_for_action(&crate::shell::NextProject)
                    .next()
                    .unwrap();
                assert_eq!(prev.keystrokes()[0].inner().key, ";");
                assert_eq!(next.keystrokes()[0].inner().key, "'");
            }
            assert!(cx.get_menus().is_some());

            // Plain punctuation typing is never intercepted.
            for plain in [";", "'", "；", "’", "‘", "＇"] {
                assert!(!matches_action(cx, plain, "workspace::PreviousProject"));
                assert!(!matches_action(cx, plain, "workspace::NextProject"));
            }

            // Fullwidth recorded overrides normalize back to ASCII + IME aliases.
            prefs
                .keybindings
                .insert("Project: Previous".into(), Some("cmd-；".into()));
            prefs
                .keybindings
                .insert("Project: Next".into(), Some("cmd-’".into()));
            apply(&prefs, cx);
            assert!(matches_action(cx, "cmd-;", "workspace::PreviousProject"));
            assert!(matches_action(cx, "cmd-；", "workspace::PreviousProject"));
            assert!(matches_action(cx, "cmd-'", "workspace::NextProject"));
            assert!(matches_action(cx, "cmd-’", "workspace::NextProject"));
        });
    }
}
