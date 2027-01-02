use super::*;
use gpui::{EntityInputHandler, TestAppContext};

#[gpui::test]
fn replace_is_one_undo_and_autosave_formats_with_original_encoding(cx: &mut TestAppContext) {
    let path = std::env::temp_dir().join(format!(
        "monocode-editor-parity-{}.json",
        std::process::id()
    ));
    let original = "\u{feff}{\"word\":\"hello\",\"other\":\"hello\"}\r\n";
    std::fs::write(&path, original).unwrap();
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx
                .new(|cx| ProjectGit::new(std::env::temp_dir().to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            e.open_search(w, cx);
            e.replace_open = true;
            e.search.update(cx, |i, cx| i.set_text("hello".into(), cx));
            e.replacement
                .update(cx, |i, cx| i.set_text("world".into(), cx));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, _, cx| {
            assert_eq!(e.matches.len(), 2);
            e.replace_matches(true, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    window
        .update(cx, |e, w, cx| {
            assert!(e.dirty);
            e.dismiss_search(w, cx);
            w.dispatch_action(Box::new(input::Undo), cx);
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            assert!(!e.dirty);
            e.open_search(w, cx);
            e.find_matches(cx);
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, _, cx| {
            assert_eq!(e.matches.len(), 2);
            e.replace_matches(true, cx);
        })
        .unwrap();
    cx.run_until_parked();
    cx.update(|cx| cx.update_global::<crate::settings::Preferences, _>(|p, _| p.autosave = true));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(999));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}{ \"word\": \"world\", \"other\": \"world\" }\r\n"
    );
    window
        .update(cx, |e, _, _| assert!(!e.dirty && !e.saving))
        .unwrap();
    std::fs::remove_file(path).unwrap();
}

#[gpui::test]
fn autosave_refuses_external_edits_even_before_the_file_poll(cx: &mut TestAppContext) {
    let path = std::env::temp_dir().join(format!(
        "monocode-autosave-conflict-{}.txt",
        std::process::id()
    ));
    std::fs::write(&path, "original\n").unwrap();
    cx.update(|cx| {
        cx.set_global(crate::settings::Preferences {
            autosave: true,
            ..Default::default()
        })
    });
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx
                .new(|cx| ProjectGit::new(std::env::temp_dir().to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            e.input
                .update(cx, |i, cx| i.replace_text_in_range(None, "draft ", w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    std::fs::write(&path, "external\n").unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    window
        .update(cx, |e, _, _| {
            assert!(e.dirty);
            assert!(e.error.as_ref().unwrap().contains("changed on disk"));
        })
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "external\n");
    std::fs::remove_file(path).unwrap();
}

#[gpui::test]
fn saving_a_clean_file_still_applies_the_format_on_save_preference(cx: &mut TestAppContext) {
    let path =
        std::env::temp_dir().join(format!("monocode-clean-format-{}.json", std::process::id()));
    std::fs::write(&path, "{\"value\":1}").unwrap();
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx
                .new(|cx| ProjectGit::new(std::env::temp_dir().to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    window
        .update(cx, |e, _, cx| {
            assert!(!e.dirty);
            e.save(cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{ \"value\": 1 }\n"
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn spotlight_query_escapes_quotes_and_wildcards() {
    assert_eq!(spotlight_query("a.txt"), "kMDItemFSName == \"a.txt\"");
    assert_eq!(
        spotlight_query("x\"*\\.md"),
        "kMDItemFSName == \"x\\\"\\*\\\\.md\""
    );
}

#[test]
fn spotlight_ranking_prefers_exact_visible_home_files() {
    let home = PathBuf::from("/Homes/me");
    let older = std::time::SystemTime::UNIX_EPOCH;
    let newer = older + std::time::Duration::from_secs(60);
    let pick = |candidates: Vec<(&str, Option<std::time::SystemTime>)>| {
        rank_spotlight_matches(
            "plan.md",
            Some(&home),
            candidates
                .into_iter()
                .map(|(path, time)| (PathBuf::from(path), time))
                .collect(),
        )
    };
    // Trash, hidden folders and relative paths never win.
    assert_eq!(
        pick(vec![
            ("/Homes/me/.Trash/plan.md", Some(newer)),
            ("/Homes/me/.cache/plan.md", Some(newer)),
            ("plan.md", Some(newer)),
        ]),
        None
    );
    // Exact name beats tier; iCloud beats home; home beats Library and others.
    assert_eq!(
        pick(vec![
            (
                concat!("/Homes/me/Library/Mobile Documents/", "com", "~", "apple", "~", "CloudDocs", "/Plan.MD"),
                None
            ),
            ("/opt/plan.md", None),
        ]),
        Some(PathBuf::from("/opt/plan.md"))
    );
    assert_eq!(
        pick(vec![
            ("/opt/plan.md", Some(newer)),
            ("/Homes/me/Library/App/plan.md", Some(newer)),
            ("/Homes/me/docs/plan.md", Some(older)),
            (
                concat!("/Homes/me/Library/Mobile Documents/", "com", "~", "apple", "~", "CloudDocs", "/plan.md"),
                Some(older)
            ),
        ]),
        Some(PathBuf::from(
            concat!("/Homes/me/Library/Mobile Documents/", "com", "~", "apple", "~", "CloudDocs", "/plan.md")
        ))
    );
    // Within a tier the newest copy wins.
    assert_eq!(
        pick(vec![
            ("/Homes/me/a/plan.md", Some(older)),
            ("/Homes/me/b/plan.md", Some(newer)),
        ]),
        Some(PathBuf::from("/Homes/me/b/plan.md"))
    );
}

#[test]
fn disk_stamp_tracks_size_and_skips_what_it_cannot_stat() {
    let path = std::env::temp_dir().join(format!("monocode-disk-stamp-{}.txt", std::process::id()));
    std::fs::write(&path, "one\n").unwrap();
    let first = disk_stamp(&path).unwrap();
    assert_eq!(disk_stamp(&path), Some(first));
    std::fs::write(&path, "two lines\n").unwrap();
    assert_ne!(disk_stamp(&path), Some(first));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(disk_stamp(&path), None);
    assert_eq!(disk_stamp(&std::env::temp_dir()), None);
    assert_eq!(
        disk_stamp(std::path::Path::new("remote://env/file.txt")),
        None
    );
}

fn test_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = test_crc32(data);
        let len = data.len() as u32;
        let name_bytes = name.as_bytes();
        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // Stored
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    // End of central directory
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

pub(crate) fn synthetic_sop_docx_bytes() -> Vec<u8> {
    let document_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">"#,
        r#"<w:body>"#,
        r#"<w:p><w:pPr><w:pStyle w:val="Title"/><w:jc w:val="center"/></w:pPr>"#,
        r#"<w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/><w:b/></w:rPr><w:t>サンプル文書</w:t></w:r></w:p>"#,
        r#"<w:tbl><w:tr>"#,
        r#"<w:tc><w:p><w:r><w:t>志望学部</w:t></w:r></w:p></w:tc>"#,
        r#"<w:tc><w:p><w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/></w:rPr><w:t>工学部</w:t></w:r></w:p></w:tc>"#,
        r#"</w:tr></w:tbl>"#,
        r#"<w:p><w:r><w:ruby><w:rt><w:r><w:t>しぼう</w:t></w:r></w:rt><w:rubyBase><w:r><w:t>志望</w:t></w:r></w:rubyBase></w:ruby></w:r></w:p>"#,
        r#"<w:sectPr><w:docGrid w:type="linesAndChars" w:linePitch="360"/></w:sectPr>"#,
        r#"</w:body></w:document>"#,
    );
    let header_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>外国人留学生入試</w:t></w:r></w:p></w:hdr>"#;
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/></Types>"#;
    build_stored_zip(&[
        ("[Content_Types].xml", content_types.as_bytes()),
        ("word/header1.xml", header_xml.as_bytes()),
        ("word/document.xml", document_xml.as_bytes()),
    ])
}

#[gpui::test]
fn docx_editor_supports_japanese_ime_undo_redo_save_conflict_and_write_failure(
    cx: &mut TestAppContext,
) {
    let dir = std::env::temp_dir().join(format!("monocode-docx-ui-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sample-document.docx");
    let original_bytes = synthetic_sop_docx_bytes();
    std::fs::write(&path, &original_bytes).unwrap();
    let file = path.to_string_lossy().into_owned();

    let window = cx.update(|cx| {
        input::bind(cx);
        bind(cx);
        cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                    gpui::point(px(0.), px(0.)),
                    gpui::size(px(720.), px(520.)),
                ))),
                ..Default::default()
            },
            |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(dir.to_string_lossy().into_owned(), cx));
                cx.new(|cx| FileEditor::new(file, git, cx))
            },
        )
        .unwrap()
    });
    let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();

    assert!(visual.debug_bounds("docx-editor").is_some());
    assert!(visual.debug_bounds("docx-protection-banner").is_some());
    assert!(visual.debug_bounds("docx-table-0").is_some());
    assert!(visual.debug_bounds("docx-protected-0").is_some());

    // Simulate Japanese IME composition inside the table cell slot; save must wait while composing.
    window
        .update(visual, |e, w, cx| {
            assert!(e.document.is_none());
            let docx = e.docx.clone().expect("docx editor mounted");
            let cell_input = docx.read(cx).inputs[2].clone();
            assert_eq!(cell_input.read(cx).content.as_ref(), "工学部");
            cell_input.update(cx, |input, cx| {
                input.select_range(0..input.content.len(), cx);
                input.replace_and_mark_text_in_range(None, "じょうほう", None, w, cx);
            });
            assert!(e.is_composing(cx));
            e.save(cx);
            assert!(!e.saving, "save must not run mid-IME composition");

            cell_input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "情報工学科", w, cx);
            });
            assert!(!e.is_composing(cx));
        })
        .unwrap();
    visual.run_until_parked();

    // Input and DOCX notifications reach the parent after the update returns.
    // Exercise undo, redo and save in separate turns, as actual commands do.
    window
        .update(visual, |e, w, cx| {
            assert!(e.dirty);
            let docx = e.docx.clone().unwrap();
            docx.update(cx, |view, cx| view.undo(w, cx));
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, w, cx| {
            let docx = e.docx.clone().unwrap();
            assert!(!e.dirty);
            assert_eq!(docx.read(cx).inputs[2].read(cx).content.as_ref(), "工学部");
            docx.update(cx, |view, cx| view.redo(w, cx));
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            let docx = e.docx.clone().unwrap();
            assert!(e.dirty);
            assert_eq!(
                docx.read(cx).inputs[2].read(cx).content.as_ref(),
                "情報工学科"
            );
            e.save(cx);
        })
        .unwrap();
    visual.run_until_parked();

    // Verify saved .docx reopens cleanly with Japanese edit and preserved layout/ruby/header.
    window
        .update(visual, |e, _, _| {
            assert!(!e.dirty);
            assert!(e.error.is_none());
        })
        .unwrap();
    let Document::Docx(reopened) = document::read_document(&path).unwrap() else {
        panic!("saved file must remain a valid DOCX");
    };
    assert_eq!(reopened.original_slot_texts()[2], "情報工学科");
    assert!(reopened.summary.has_headers);
    assert_eq!(reopened.summary.protected_block_count, 1);

    // A newline makes the title two paragraphs in the file. The live inputs stay as they are,
    // so later edits and saves never hit a slot-count mismatch.
    window
        .update(visual, |e, w, cx| {
            let title_input = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
            title_input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "\n副題：研究計画", w, cx);
            });
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            assert!(e.dirty);
            e.save(cx);
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, w, cx| {
            assert!(!e.dirty);
            assert!(e.error.is_none());
            let docx = e.docx.as_ref().unwrap().read(cx);
            assert_eq!(docx.inputs.len(), 3);
            assert_eq!(
                docx.inputs[0].read(cx).content.as_ref(),
                "サンプル文書\n副題：研究計画"
            );
            let title_input = docx.inputs[0].clone();
            title_input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "（改訂）", w, cx);
            });
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            assert!(e.dirty);
            e.save(cx);
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            assert!(!e.dirty);
            assert!(e.error.is_none());
            assert_eq!(
                e.docx.as_ref().unwrap().read(cx).inputs[0]
                    .read(cx)
                    .content
                    .as_ref(),
                "サンプル文書\n副題：研究計画（改訂）"
            );
        })
        .unwrap();
    let Document::Docx(reopened) = document::read_document(&path).unwrap() else {
        panic!("saved file must remain a valid DOCX");
    };
    assert_eq!(
        reopened.original_slot_texts(),
        [
            "サンプル文書",
            "副題：研究計画（改訂）",
            "志望学部",
            "情報工学科"
        ]
    );

    // Edit again, then simulate an external modification on disk: draft is preserved and save refuses overwrite.
    window
        .update(visual, |e, w, cx| {
            let cell_input = e.docx.as_ref().unwrap().read(cx).inputs[2].clone();
            cell_input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "（未保存草稿）", w, cx);
            });
        })
        .unwrap();
    visual.run_until_parked();
    window.update(visual, |e, _, _| assert!(e.dirty)).unwrap();

    std::fs::write(&path, &original_bytes).unwrap();
    window.update(visual, |e, _, cx| e.load(false, cx)).unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            assert!(e.disk_changed);
            assert!(e.dirty);
            assert!(
                e.docx.as_ref().unwrap().read(cx).inputs[2]
                    .read(cx)
                    .content
                    .contains("未保存草稿")
            );
            e.save(cx);
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            assert!(e.dirty);
            assert!(
                e.disk_changed && e.error.is_none(),
                "one persistent conflict notice, not a second error"
            );
            assert!(
                e.docx.as_ref().unwrap().read(cx).inputs[2]
                    .read(cx)
                    .content
                    .contains("未保存草稿"),
                "failed save must keep unsaved edits in memory"
            );
        })
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original_bytes);

    // Simulate write failure (missing file): draft stays intact and error is reported.
    std::fs::remove_file(&path).unwrap();
    window.update(visual, |e, _, cx| e.save(cx)).unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            assert!(e.dirty);
            assert!(e.error.is_some());
            assert!(
                e.docx.as_ref().unwrap().read(cx).inputs[2]
                    .read(cx)
                    .content
                    .contains("未保存草稿")
            );
        })
        .unwrap();

    std::fs::remove_dir_all(&dir).unwrap();
}

#[path = "docx_merge_tests.rs"]
mod docx_merge;
#[path = "live_docx.rs"]
mod live_docx;

#[gpui::test]
fn docx_save_keeps_focus_undo_and_text_typed_while_it_runs(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("monocode-docx-midsave-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("保存中 入力.docx");
    std::fs::write(&path, synthetic_sop_docx_bytes()).unwrap();
    let file = path.to_string_lossy().into_owned();
    let window = cx.update(|cx| {
        input::bind(cx);
        bind(cx);
        cx.open_window(Default::default(), |_, cx| {
            let git = cx.new(|cx| ProjectGit::new(dir.to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(file, git, cx))
        })
        .unwrap()
    });
    let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let title_on_disk = || {
        let Document::Docx(doc) = document::read_document(&path).unwrap() else {
            panic!("saved file must remain a valid DOCX");
        };
        doc.original_slot_texts()[..2].join("\n")
    };

    // Enter splits the paragraph, so the saved file has one more than the editor.
    let title = window
        .update(visual, |e, w, cx| {
            let title = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
            w.focus(&title.focus_handle(cx), cx);
            title.update(cx, |input, cx| {
                input.replace_text_in_range(None, "\n副題", w, cx);
            });
            e.save(cx);
            assert!(e.saving);
            // The save already took its snapshot; this lands while it runs.
            title.update(cx, |input, cx| {
                input.replace_text_in_range(None, "追記", w, cx);
            });
            title
        })
        .unwrap();
    visual.run_until_parked();
    assert_eq!(title_on_disk(), "サンプル文書\n副題");
    window
        .update(visual, |e, w, cx| {
            assert!(!e.saving && e.error.is_none());
            assert!(e.dirty, "text typed during the save is still unsaved");
            assert_eq!(e.docx.as_ref().unwrap().read(cx).inputs[0], title);
            assert_eq!(title.read(cx).content.as_ref(), "サンプル文書\n副題追記");
            assert!(title.focus_handle(cx).is_focused(w));
            e.save(cx);
        })
        .unwrap();
    visual.run_until_parked();
    assert_eq!(title_on_disk(), "サンプル文書\n副題追記");

    // Undo reaches past a save.
    window
        .update(visual, |e, w, cx| {
            assert!(!e.dirty);
            let docx = e.docx.clone().unwrap();
            docx.update(cx, |view, cx| view.undo(w, cx));
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, _, cx| {
            assert!(e.dirty);
            assert_ne!(title.read(cx).content.as_ref(), "サンプル文書\n副題追記");
        })
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
