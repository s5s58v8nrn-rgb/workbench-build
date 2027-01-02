//! FileTypeIcon.tsx's Material Icon Theme lookup, from the same
//! react-material-icon-theme 1.2.0 tables (scripts/generate-material-icons.mjs).
//! Tables are stored as read-only static slices so startup
//! never parses 1.1 MB of JSON or retains heap-allocated maps.
use gpui::{AnyElement, img, prelude::*, px};

include!("material_icons.rs");

fn lookup(table: &'static [(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table
        .binary_search_by(|(k, _)| (*k).cmp(key))
        .ok()
        .map(|idx| table[idx].1)
}

/// The package matches the whole lowercased name, then each compound suffix
/// (`d.ts`, then `ts`).
pub(crate) fn file_icon_name(name: &str) -> &'static str {
    let key = name.to_lowercase();
    if let Some(icon) = lookup(FILES, &key) {
        return icon;
    }
    let search = key.strip_prefix('.').unwrap_or(&key);
    let mut rest = search;
    while let Some(dot) = rest.find('.') {
        rest = &rest[dot + 1..];
        if let Some(icon) = lookup(EXTS, rest) {
            return icon;
        }
    }
    "file"
}
/// `getFolderIcon` with the specific theme, never as a root.
pub(crate) fn folder_icon_name(name: &str, open: bool) -> String {
    let base = lookup(FOLDERS, name).unwrap_or("folder");
    if open {
        format!("{base}-open")
    } else {
        base.to_owned()
    }
}
/// `mi/<icon>.svg` asset bytes.
pub(crate) fn svg(asset: &str) -> Option<&'static [u8]> {
    let name = asset.strip_prefix("mi/")?.strip_suffix(".svg")?;
    lookup(SVGS, name).map(str::as_bytes)
}
/// Colored, so drawn as an image rather than a monochrome SVG mask.
/// A file's type icon as a one-colour shape in `color`, for a tile.
pub(crate) fn file_type_glyph(name: &str, side: f32, color: gpui::Hsla) -> AnyElement {
    gpui::svg()
        .path(format!("mi/{}.svg", file_icon_name(name)))
        .size(px(side))
        .flex_shrink_0()
        .text_color(color)
        .into_any_element()
}
pub(crate) fn file_type_icon(name: &str, is_dir: bool, open: bool, side: f32) -> AnyElement {
    let icon = if is_dir {
        folder_icon_name(name, open)
    } else {
        file_icon_name(name).to_owned()
    };
    img(format!("mi/{icon}.svg"))
        .size(px(side))
        .flex_shrink_0()
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::collections::HashMap;

    #[derive(Deserialize)]
    struct JsonTable {
        files: HashMap<String, String>,
        exts: HashMap<String, String>,
        folders: HashMap<String, String>,
        svgs: HashMap<String, String>,
    }

    #[test]
    fn names_then_compound_extensions_then_folders() {
        assert_eq!(
            file_icon_name("Package.JSON"),
            lookup(FILES, "package.json").unwrap()
        );
        assert_eq!(file_icon_name("Cargo.toml"), "toml");
        assert_eq!(file_icon_name("main.rs"), "rust");
        assert_eq!(file_icon_name("index.d.ts"), lookup(EXTS, "d.ts").unwrap());
        assert_eq!(file_icon_name("no-extension"), "file");
        assert_eq!(folder_icon_name("src", false), "folder-src");
        assert_eq!(folder_icon_name("src", true), "folder-src-open");
        assert_eq!(folder_icon_name("zzz-unknown", true), "folder-open");
        for icon in ["rust", "file", "folder", "folder-open", "folder-src-open"] {
            assert!(svg(&format!("mi/{icon}.svg")).is_some(), "{icon}");
        }
    }

    #[test]
    fn compile_time_tables_match_source_json_and_stay_sorted() {
        let json: JsonTable =
            serde_json::from_str(include_str!("../assets/material-icons.json")).unwrap();
        for (static_table, expected) in [
            (FILES, &json.files),
            (EXTS, &json.exts),
            (FOLDERS, &json.folders),
            (SVGS, &json.svgs),
        ] {
            assert_eq!(static_table.len(), expected.len());
            for pair in static_table.windows(2) {
                assert!(pair[0].0 < pair[1].0, "table not strictly sorted");
            }
            for (k, v) in expected {
                assert_eq!(lookup(static_table, k), Some(v.as_str()));
            }
        }
    }
}
