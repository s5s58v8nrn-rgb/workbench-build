use super::*;
use std::fs;

fn replace(path: &std::path::Path, rows: &[(usize, String)]) {
    let mut body = String::from(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:w14="http://schemas.microsoft.com/office/word/2010/wordml"><w:body>"#,
    );
    for (id, text) in rows {
        body.push_str(&format!(
            r#"<w:p w14:paraId="{id:08X}"><w:r><w:rPr><w:b/></w:rPr><w:t>{text}</w:t></w:r></w:p>"#
        ));
    }
    body.push_str("</w:body></w:document>");
    let bytes = build_stored_zip(&[("word/document.xml", body.as_bytes())]);
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).unwrap();
    fs::rename(tmp, path).unwrap();
}

fn read_rows(path: &std::path::Path) -> Vec<String> {
    let Document::Docx(doc) = document::read_document(path).unwrap() else {
        panic!("invalid package")
    };
    assert!(doc.editable_slots()[0].style.bold);
    doc.original_slot_texts()
}

#[gpui::test]
fn live_docx_tracks_scrolled_anchor_selection_ime_and_merge(cx: &mut TestAppContext) {
    let root = std::env::temp_dir().join(format!("monocode-live-docx-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("合成 テスト.docx");
    let mut rows: Vec<_> = (1..=180)
        .map(|i| (i, format!("中文日本語の段落 {i}")))
        .collect();
    replace(&path, &rows);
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
                let git = cx.new(|cx| ProjectGit::new(root.to_string_lossy().into_owned(), cx));
                cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
            },
        )
        .unwrap()
    });
    let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let position = visual.debug_bounds("docx-editor").unwrap().center();
    visual.simulate_event(gpui::ScrollWheelEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-4317.))),
        modifiers: Default::default(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    let (view, field, top, offset) = window
        .update(visual, |e, w, cx| {
            let view = e.docx.clone().unwrap();
            let (top, offset) = view.read(cx).scroll.logical_scroll_top();
            assert!(top > 60 && top < 170, "actual long-document scroll: {top}");
            let field = view.read(cx).inputs[top].clone();
            w.focus(&field.focus_handle(cx), cx);
            field.update(cx, |i, cx| i.select_range(6..15, cx));
            (view, field, top, offset)
        })
        .unwrap();
    // Measure the painted row as well as the scroll handle. A merely queued
    // logical anchor is not proof that GPUI actually laid it out in place.
    let before_id: &'static str = Box::leak(format!("docx-slot-{top}").into_boxed_str());
    let shifted_id: &'static str = Box::leak(format!("docx-slot-{}", top + 1).into_boxed_str());
    let painted_top = visual.debug_bounds(before_id).unwrap().top();
    let sync = |visual: &mut gpui::VisualTestContext| {
        window.update(visual, |e, _, cx| e.poll_disk(cx)).unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
    };
    let check = |visual: &mut gpui::VisualTestContext, shift: usize| {
        let row = visual
            .debug_bounds(if shift == 1 { shifted_id } else { before_id })
            .unwrap();
        assert!(
            (row.top() - painted_top).abs() <= px(1.),
            "painted paragraph moved"
        );
        window
            .update(visual, |e, w, cx| {
                assert_eq!(e.docx.as_ref(), Some(&view));
                let v = view.read(cx);
                let (now, y) = v.scroll.logical_scroll_top();
                assert_eq!(now, top + shift);
                assert!((y - offset).abs() <= px(1.));
                assert_eq!(v.inputs[top + shift], field);
                assert!(field.focus_handle(cx).is_focused(w));
                let i = field.read(cx);
                assert_eq!(&i.content[i.selection_range()], "日本語");
                assert!(!e.disk_changed && e.error.is_none());
            })
            .unwrap();
    };
    // Same bytes, new inode: no new entity, selection change or notice.
    replace(&path, &rows);
    sync(visual);
    check(visual, 0);
    rows[1].1 = "行高の変化".repeat(150);
    rows[top].1.insert_str(0, "追加🙂");
    rows[top].1.push_str("末尾も変更");
    rows.insert(0, (501, "挿入".into()));
    replace(&path, &rows);
    sync(visual);
    check(visual, 1);
    for step in 0..3 {
        rows[175].1 = format!("連続保存 {step}");
        replace(&path, &rows);
        sync(visual);
        check(visual, 1);
    }
    // An identical replacement and a truncated write must not reset the view.
    replace(&path, &rows);
    sync(visual);
    fs::write(&path, b"PK").unwrap();
    sync(visual);
    check(visual, 1);
    rows.remove(top); // delete the first visible paragraph, not the caret
    replace(&path, &rows);
    sync(visual);
    window
        .update(visual, |e, w, cx| {
            assert_eq!(view.read(cx).scroll.logical_scroll_top().0, top + 1);
            assert_eq!(view.read(cx).inputs[top], field);
            field.update(cx, |i, cx| {
                i.replace_and_mark_text_in_range(None, "にほん", None, w, cx)
            });
            e.load(false, cx);
            assert!(e.is_composing(cx));
        })
        .unwrap();
    rows[3].1 = "外部修正".into();
    replace(&path, &rows);
    sync(visual);
    window
        .update(visual, |e, w, cx| {
            assert!(e.is_composing(cx));
            field.update(cx, |i, cx| {
                i.replace_text_in_range(None, "日本語入力", w, cx)
            });
        })
        .unwrap();
    visual.run_until_parked();
    sync(visual);
    window
        .update(visual, |e, w, cx| {
            assert!(e.dirty && !e.disk_changed && e.error.is_none());
            assert!(field.read(cx).content.contains("日本語入力"));
            assert_eq!(
                view.read(cx).inputs[3].read(cx).content.as_ref(),
                "外部修正"
            );
            view.update(cx, |v, cx| v.undo(w, cx));
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |e, w, cx| {
            assert!(!e.dirty);
            view.update(cx, |v, cx| v.redo(w, cx));
        })
        .unwrap();
    visual.run_until_parked();
    // Save beats the poll: core CAS must trigger the same merge and retry.
    rows[5].1 = "保存直前の変更".into();
    replace(&path, &rows);
    window.update(visual, |e, _, cx| e.save(cx)).unwrap();
    visual.run_until_parked();
    sync(visual);
    let reopened = read_rows(&path);
    assert_eq!(reopened[3], "外部修正");
    assert_eq!(reopened[5], "保存直前の変更");
    assert!(reopened[top].contains("日本語入力"));
    window
        .update(visual, |e, w, cx| {
            assert!(!e.dirty && !e.disk_changed && e.error.is_none());
            assert!(field.focus_handle(cx).is_focused(w));
            field.update(cx, |i, cx| i.replace_text_in_range(None, "手元", w, cx));
        })
        .unwrap();
    visual.run_until_parked();
    rows[top].1 = "同じ段落の外部編集".into();
    replace(&path, &rows);
    sync(visual);
    sync(visual);
    assert!(visual.debug_bounds("docx-save-draft-copy").is_some());
    window
        .update(visual, |e, _, cx| {
            assert!(e.dirty && e.disk_changed && e.error.is_none());
            assert!(field.read(cx).content.contains("手元"));
            e.keep_docx_copy(cx);
        })
        .unwrap();
    visual.run_until_parked();
    let copy = window
        .update(visual, |e, _, cx| {
            assert!(!e.dirty && !e.disk_changed && e.error.is_none());
            assert_eq!(field.read(cx).content.as_ref(), "同じ段落の外部編集");
            root.join(e.docx_sync.draft_copy.as_ref().unwrap())
        })
        .unwrap();
    assert!(read_rows(&copy)[top].contains("手元"));
    assert_eq!(read_rows(&path)[top], "同じ段落の外部編集");
    fs::remove_dir_all(root).unwrap();
}

fn idless(rows: &[&str]) -> monocode_core::files::docx::DocxDocument {
    idless_package(rows, false)
}

fn idless_package(rows: &[&str], header: bool) -> monocode_core::files::docx::DocxDocument {
    let mut xml = String::from(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
    );
    for text in rows {
        xml.push_str(&format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>"));
    }
    xml.push_str("</w:body></w:document>");
    let mut parts = vec![("word/document.xml", xml.as_bytes())];
    if header {
        parts.push((
            "word/header1.xml",
            br#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"/>"#,
        ));
    }
    monocode_core::files::docx::parse_docx(build_stored_zip(&parts)).unwrap()
}

#[gpui::test]
fn idless_rewrite_next_to_insertion_and_duplicate_drafts(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let original = idless(&["甲", "日本語の段落", "乙", "同文", "同文"]);
        let view = cx.new(|cx| docx::DocxEditorView::new(original, cx));
        let selected = view.read(cx).inputs[1].clone();
        let moved = view.read(cx).inputs[2].clone();
        moved.update(cx, |i, cx| i.set_text("乙の下書き".into(), cx));
        let rows = [
            "乙",
            "甲",
            "新しい行",
            "日本語の段落（変更）",
            "同文",
            "同文",
        ];
        let next = idless(&rows);
        view.update(cx, |v, cx| {
            let ours = v.current_texts(cx);
            let plan = docx::Alignment::new(&v.document, &v.original_texts, ours, next);
            assert!(v.reconcile(plan, false, cx));
            assert_eq!(v.inputs[3], selected);
            assert_eq!(v.inputs[0], moved);
            assert_eq!(v.current_texts(cx)[0], "乙の下書き");
            assert!(v.is_dirty(cx));
            v.inputs[4].update(cx, |i, cx| i.set_text("同文の草稿".into(), cx));
            let before = v.current_texts(cx);
            let repacked = idless_package(&rows, true);
            let ours = v.current_texts(cx);
            let plan = docx::Alignment::new(&v.document, &v.original_texts, ours, repacked);
            assert!(v.reconcile(plan, false, cx));
            assert_eq!(v.current_texts(cx), before);
            let saved = v.document.encode_with_edits(&before).unwrap();
            let reopened = monocode_core::files::docx::parse_docx(saved).unwrap();
            assert!(reopened.summary.has_headers);
            assert_eq!(reopened.original_slot_texts(), before);
            let ambiguous = idless(&["乙", "甲", "変更", "日本語の段落（変更）", "同文"]);
            let ours = v.current_texts(cx);
            let plan = docx::Alignment::new(&v.document, &v.original_texts, ours, ambiguous);
            assert!(!v.reconcile(plan, false, cx));
            assert_eq!(
                v.current_texts(cx),
                before,
                "ambiguous deletion must be all-or-nothing"
            );
        });
    });
}
