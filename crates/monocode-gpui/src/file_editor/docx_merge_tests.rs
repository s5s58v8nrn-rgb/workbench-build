//! Unsaved text and versions other programs write at the same time, through
//! real packages on disk. Everything here is synthetic and has no `paraId`, as
//! in files written by scripts, so paragraphs are identified by content only.
use super::*;
use gpui::{VisualTestContext, WindowHandle};
use monocode_core::files::docx::{DocxDocument, parse_docx};
use std::{fs, path::Path};

fn paragraph(text: &str) -> String {
    format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>")
}

fn package(body: &str, header: &str) -> Vec<u8> {
    let document = format!(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}<w:sectPr/></w:body></w:document>"#
    );
    let header = format!(
        r#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">{}</w:hdr>"#,
        paragraph(header)
    );
    build_stored_zip(&[
        ("word/header1.xml", header.as_bytes()),
        ("word/media/image1.png", b"\x89PNG synthetic"),
        ("word/document.xml", document.as_bytes()),
    ])
}

fn rows(texts: &[&str]) -> Vec<u8> {
    let body: String = texts.iter().map(|text| paragraph(text)).collect();
    package(&body, "版一")
}

struct Case {
    root: PathBuf,
    path: PathBuf,
    window: WindowHandle<FileEditor>,
    visual: VisualTestContext,
}

impl Case {
    fn open(name: &str, bytes: Vec<u8>, cx: &mut TestAppContext) -> Self {
        let root =
            std::env::temp_dir().join(format!("monocode-docx-{name}-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("合成 文書.docx");
        fs::write(&path, bytes).unwrap();
        let window = cx.update(|cx| {
            input::bind(cx);
            bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(root.to_string_lossy().into_owned(), cx));
                cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
            })
            .unwrap()
        });
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        Self {
            root,
            path,
            window,
            visual,
        }
    }

    fn edit<R>(
        &mut self,
        change: impl FnOnce(&mut FileEditor, &mut Window, &mut Context<FileEditor>) -> R,
    ) -> R {
        let result = self.window.update(&mut self.visual, change).unwrap();
        self.visual.run_until_parked();
        result
    }

    fn type_after(&mut self, slot: usize, after: &str, text: &str) {
        self.edit(|e, w, cx| type_after(e, slot, after, text, w, cx));
    }

    fn poll(&mut self) {
        self.edit(|e, _, cx| e.poll_disk(cx));
    }

    fn undo(&mut self) {
        self.edit(|e, w, cx| {
            let view = e.docx.clone().unwrap();
            view.update(cx, |v, cx| v.undo(w, cx));
        });
    }

    fn redo(&mut self) {
        self.edit(|e, w, cx| {
            let view = e.docx.clone().unwrap();
            view.update(cx, |v, cx| v.redo(w, cx));
        });
    }

    fn texts(&mut self) -> Vec<String> {
        self.edit(|e, _, cx| e.docx_texts_for_test(cx))
    }

    /// No conflict, no notice and no draft beside the file.
    fn assert_quiet(&mut self, dirty: bool) {
        self.edit(|e, _, _| {
            assert_eq!(e.dirty, dirty);
            assert!(!e.disk_changed && !e.saving);
            assert_eq!(e.error, None);
            assert_eq!(e.docx_sync.draft_copy, None);
            assert!(e.docx_sync.notice.is_none());
        });
        self.assert_single_file();
    }

    /// The user and another program both write `mark`s at the same place.
    fn conflict(&mut self, mark: &str) -> Vec<String> {
        let mut external = self.texts();
        external[1] = external[1].replacen("乙", &format!("乙{mark}"), 1);
        self.type_after(1, "乙", "私");
        let texts: Vec<_> = external.iter().map(String::as_str).collect();
        replace(&self.path, &rows(&texts));
        self.poll();
        self.edit(|e, _, _| assert!(e.dirty && e.disk_changed && e.error.is_none()));
        external
    }

    /// Settle a conflict with the header button. Returns the copy's name.
    fn keep_draft(&mut self, mark: &str) -> String {
        let external = self.conflict(mark);
        self.edit(|e, _, cx| e.keep_docx_copy(cx));
        assert_eq!(self.texts(), external);
        let name = self.edit(|e, _, _| {
            assert!(!e.dirty && !e.disk_changed && !e.saving && e.error.is_none());
            e.docx_sync.draft_copy.clone().unwrap()
        });
        assert!(self.notice().unwrap().contains(&name));
        let copy = parse_docx(fs::read(self.root.join(&name)).unwrap()).unwrap();
        assert!(copy.original_slot_texts()[1].starts_with("乙私"));
        name
    }

    fn type_all(&mut self, slot: usize, text: &str) {
        self.edit(|e, _, cx| {
            let input = e.docx.as_ref().unwrap().read(cx).inputs[slot].clone();
            input.update(cx, |input, cx| input.set_text(text.into(), cx));
        });
    }

    fn conflicts(&mut self) -> Vec<(usize, docx::Reason)> {
        self.edit(|e, _, cx| {
            let view = e.docx.as_ref().unwrap().read(cx);
            assert_eq!(e.disk_changed, !view.conflicts.is_empty());
            assert_eq!(e.conflict_message(cx).is_some(), e.disk_changed);
            view.conflicts.iter().map(|c| (c.slot, c.reason)).collect()
        })
    }

    fn files(&self) -> usize {
        fs::read_dir(&self.root).unwrap().count()
    }

    fn notice(&mut self) -> Option<String> {
        self.edit(|e, _, _| e.docx_sync.notice.as_ref().map(|n| n.text.to_string()))
    }

    fn wait(&mut self, time: Duration) {
        self.visual.executor().advance_clock(time);
        self.visual.run_until_parked();
    }

    fn painted(&mut self, selector: &'static str) -> Option<gpui::Bounds<gpui::Pixels>> {
        self.visual.refresh().unwrap();
        self.visual.run_until_parked();
        self.visual.debug_bounds(selector)
    }

    fn assert_single_file(&self) {
        let names: Vec<_> = fs::read_dir(&self.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [self.path.file_name().unwrap()]);
    }

    fn disk(&self) -> DocxDocument {
        parse_docx(fs::read(&self.path).unwrap()).unwrap()
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn type_after(
    e: &mut FileEditor,
    slot: usize,
    after: &str,
    text: &str,
    w: &mut Window,
    cx: &mut Context<FileEditor>,
) {
    let input = e.docx.as_ref().unwrap().read(cx).inputs[slot].clone();
    input.update(cx, |input, cx| {
        let at = input.content.find(after).unwrap() + after.len();
        input.select_range(at..at, cx);
        input.replace_text_in_range(None, text, w, cx);
    });
}

/// Another program replaces the file the usual atomic way.
fn replace(path: &Path, bytes: &[u8]) {
    let temporary = std::env::temp_dir().join(format!(
        "monocode-docx-external-{}-{}",
        std::process::id(),
        path.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
    ));
    fs::write(&temporary, bytes).unwrap();
    fs::rename(temporary, path).unwrap();
}

#[gpui::test]
fn docx_merge_keeps_unsaved_and_repeated_external_edits_until_one_save(cx: &mut TestAppContext) {
    let body = |first: &str, place: &str, address: &str, last: &str| {
        let cell = |text: &str| format!("<w:tc>{}</w:tc>", paragraph(text));
        format!(
            concat!(
                "{first}{intro}",
                "<w:p><w:r><w:t>私は日本の{place}で</w:t></w:r>",
                "<w:r><w:rPr><w:b/></w:rPr><w:t>経済学</w:t></w:r>",
                "<w:r><w:t>を学びたい。将来は研究者になる。</w:t></w:r></w:p>",
                "<w:tbl><w:tr>{name}{blank}</w:tr><w:tr>{label}{address}</w:tr></w:tbl>",
                r#"<w:p><w:hyperlink w:anchor="a"><w:r><w:t>保護</w:t></w:r></w:hyperlink></w:p>"#,
                "{last}"
            ),
            first = first,
            intro = paragraph("一、はじめに"),
            place = place,
            name = cell("氏名"),
            blank = cell(""),
            label = cell("住所"),
            address = cell(address),
            last = paragraph(last),
        )
    };
    let mut case = Case::open(
        "merge",
        package(&body("", "大学", "", "二、おわりに"), "版一"),
        cx,
    );
    case.type_after(1, "将来は", "必ず");
    case.type_after(3, "", "合成 太郎");
    let fields = case.edit(|e, _, cx| e.docx.as_ref().unwrap().read(cx).inputs.clone());

    // Same paragraph elsewhere, another cell, a new paragraph and the header.
    let inserted = paragraph("外部の新段落");
    let external = package(
        &body(&inserted, "国立大学", "東京都", "二、おわりに"),
        "版二",
    );
    replace(&case.path, &external);
    case.poll();
    case.assert_quiet(true);
    let merged = [
        "外部の新段落",
        "一、はじめに",
        "私は日本の国立大学で経済学を学びたい。将来は必ず研究者になる。",
        "氏名",
        "合成 太郎",
        "住所",
        "東京都",
        "二、おわりに",
    ];
    assert_eq!(case.texts(), merged);
    assert_eq!(
        fs::read(&case.path).unwrap(),
        external,
        "a merge is not a save"
    );
    case.edit(|e, _, cx| {
        let view = e.docx.as_ref().unwrap().read(cx);
        assert_eq!(view.inputs[1..], fields[..]);
        let essay = view.inputs[2].read(cx);
        let caret = essay.selection_range();
        assert!(caret.is_empty() && essay.content[..caret.start].ends_with("必ず"));
    });

    // Undo takes back the user's edits only, and lands on the external version.
    case.undo();
    case.undo();
    case.assert_quiet(false);
    assert_eq!(
        case.texts()[2],
        "私は日本の国立大学で経済学を学びたい。将来は研究者になる。"
    );
    assert_eq!(case.texts()[4], "");
    case.redo();
    case.redo();
    assert_eq!(case.texts(), merged);

    replace(
        &case.path,
        &package(
            &body(&inserted, "国立大学", "東京都", "二、おわりに（外部）"),
            "版三",
        ),
    );
    case.poll();
    case.assert_quiet(true);
    let mut merged = merged;
    merged[7] = "二、おわりに（外部）";
    assert_eq!(case.texts(), merged);

    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(case.disk().original_slot_texts(), merged);
    assert_eq!(case.disk().summary.protected_block_count, 1);
    // The parts are stored uncompressed, so the XML is readable in the file.
    let bytes = fs::read(&case.path).unwrap();
    let raw = String::from_utf8_lossy(&bytes);
    assert!(raw.contains("<w:r><w:rPr><w:b/></w:rPr><w:t>経済学</w:t></w:r>"));
    assert!(raw.contains(r#"<w:hyperlink w:anchor="a">"#));
    assert!(raw.contains("版三") && raw.contains("PNG synthetic"));
}

#[gpui::test]
fn docx_save_before_the_poll_merges_the_same_paragraph(cx: &mut TestAppContext) {
    let mut case = Case::open("save-first", rows(&["甲の段落です", "乙の段落です"]), cx);
    case.type_after(1, "乙", "（私）");
    replace(&case.path, &rows(&["甲の段落です", "乙の段落でした"]));
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    let merged = ["甲の段落です", "乙（私）の段落でした"];
    assert_eq!(case.texts(), merged);
    assert_eq!(case.disk().original_slot_texts(), merged);

    // The same edit on both sides is one edit, and nothing is left to save.
    case.type_after(0, "甲", "追記");
    replace(
        &case.path,
        &rows(&["甲追記の段落です", "乙（私）の段落でした"]),
    );
    case.poll();
    case.assert_quiet(false);
    assert_eq!(case.texts(), ["甲追記の段落です", "乙（私）の段落でした"]);
}

#[gpui::test]
fn docx_new_lines_stay_in_their_field_across_saves_and_external_edits(cx: &mut TestAppContext) {
    let mut case = Case::open("lines", rows(&["前", "本文の段落です", "後"]), cx);
    let field = case.edit(|e, _, cx| e.docx.as_ref().unwrap().read(cx).inputs[1].clone());
    case.type_after(1, "です", "\n追加した段落");
    case.edit(|e, _, cx| e.save(cx));
    assert_eq!(
        case.disk().original_slot_texts(),
        ["前", "本文の段落です", "追加した段落", "後"]
    );
    case.type_after(1, "追加した", "二つ目の");
    replace(
        &case.path,
        &rows(&[
            "前",
            "外部の新しい段落",
            "本文の段落です。",
            "追加した段落",
            "後",
        ]),
    );
    case.poll();
    case.assert_quiet(true);
    assert_eq!(
        case.texts(),
        [
            "前",
            "外部の新しい段落",
            "本文の段落です。\n追加した二つ目の段落",
            "後"
        ]
    );
    case.edit(|e, _, cx| {
        assert_eq!(e.docx.as_ref().unwrap().read(cx).inputs[2], field);
        e.save(cx);
    });
    case.assert_quiet(false);
    assert_eq!(
        case.disk().original_slot_texts(),
        [
            "前",
            "外部の新しい段落",
            "本文の段落です。",
            "追加した二つ目の段落",
            "後"
        ]
    );
}

#[gpui::test]
fn docx_save_follows_typing_and_an_external_write_while_it_runs(cx: &mut TestAppContext) {
    let mut case = Case::open("mid-save", rows(&["一の文", "二の文", "三の文"]), cx);
    case.type_after(0, "一", "甲");
    let path = case.path.clone();
    case.edit(|e, w, cx| {
        e.save(cx);
        assert!(e.saving);
        type_after(e, 2, "三", "丙", w, cx);
        replace(&path, &rows(&["一の文", "二外の文", "三の文"]));
        // A second click while the first save runs is not lost.
        e.save(cx);
    });
    case.assert_quiet(false);
    let merged = ["一甲の文", "二外の文", "三丙の文"];
    assert_eq!(case.texts(), merged);
    assert_eq!(case.disk().original_slot_texts(), merged);
}

#[gpui::test]
fn docx_overlap_keeps_both_versions_until_the_user_undoes(cx: &mut TestAppContext) {
    let mut case = Case::open("overlap", rows(&["甲の段落", "乙の段落"]), cx);
    case.type_after(1, "乙", "私");
    let external = rows(&["甲の段落", "乙外の段落"]);
    replace(&case.path, &external);
    case.poll();
    for _ in 0..2 {
        case.edit(|e, _, _| {
            assert!(e.dirty && e.disk_changed && e.error.is_none());
        });
        assert_eq!(case.texts(), ["甲の段落", "乙私の段落"]);
        assert_eq!(fs::read(&case.path).unwrap(), external);
        // Only the user's own choice may write a draft copy.
        case.assert_single_file();
        case.edit(|e, _, cx| e.save(cx));
    }
    case.undo();
    case.assert_quiet(false);
    assert_eq!(case.texts(), ["甲の段落", "乙外の段落"]);
    // The conflicting text cannot come back over the external one.
    case.redo();
    case.assert_quiet(false);
    assert_eq!(case.texts(), ["甲の段落", "乙外の段落"]);
}

#[gpui::test]
fn docx_composition_ends_before_its_paragraph_is_merged(cx: &mut TestAppContext) {
    let mut case = Case::open("ime", rows(&["甲の段落です"]), cx);
    let field = case.edit(|e, w, cx| {
        let field = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
        field.update(cx, |input, cx| {
            input.select_range("甲".len().."甲".len(), cx);
            input.replace_and_mark_text_in_range(None, "にほん", None, w, cx);
        });
        field
    });
    replace(&case.path, &rows(&["甲の段落でした"]));
    case.poll();
    case.edit(|e, w, cx| {
        assert!(e.is_composing(cx) && !e.disk_changed);
        assert_eq!(field.read(cx).content.as_ref(), "甲にほんの段落です");
        field.update(cx, |input, cx| {
            input.replace_text_in_range(None, "日本", w, cx);
        });
    });
    case.poll();
    case.assert_quiet(true);
    assert_eq!(case.texts(), ["甲日本の段落でした"]);
}

/// The system reports a change once. If a composition or a save is in the way
/// then, the editor has to look again on its own.
#[gpui::test]
fn docx_change_reported_while_busy_is_merged_afterwards(cx: &mut TestAppContext) {
    let mut case = Case::open("busy", rows(&["甲の段落です", "乙"]), cx);
    let field = case.edit(|e, w, cx| {
        // Visible, but without the fallback poll of `set_visible`.
        e.visible = true;
        let field = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
        field.update(cx, |input, cx| {
            input.select_range("甲".len().."甲".len(), cx);
            input.replace_and_mark_text_in_range(None, "にほん", None, w, cx);
        });
        field
    });
    replace(&case.path, &rows(&["甲の段落でした", "乙"]));
    case.poll();
    for _ in 0..2 {
        case.wait(Duration::from_secs(2));
    }
    case.edit(|e, w, cx| {
        assert!(e.is_composing(cx) && !e.disk_changed);
        field.update(cx, |input, cx| {
            input.replace_text_in_range(None, "日本", w, cx);
        });
    });
    for _ in 0..2 {
        case.wait(Duration::from_secs(2));
    }
    case.assert_quiet(true);
    assert_eq!(case.texts(), ["甲日本の段落でした", "乙"]);

    replace(&case.path, &rows(&["甲の段落でした", "乙の外部変更"]));
    case.edit(|e, _, cx| {
        e.saving = true;
        e.poll_disk(cx);
    });
    case.wait(Duration::from_secs(1));
    assert_eq!(case.texts()[1], "乙");
    case.edit(|e, _, _| e.saving = false);
    for _ in 0..2 {
        case.wait(Duration::from_secs(1));
    }
    case.assert_quiet(true);
    assert_eq!(case.texts(), ["甲日本の段落でした", "乙の外部変更"]);
}

#[gpui::test]
fn docx_blank_paragraphs_merge_only_where_their_place_is_certain(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let document = |texts: &[&str]| parse_docx(rows(texts)).unwrap();
        let view =
            cx.new(|cx| docx::DocxEditorView::new(document(&["見出し", "", "", "結び"]), cx));
        view.update(cx, |v, cx| {
            let merge =
                |v: &mut docx::DocxEditorView, next, cx: &mut Context<docx::DocxEditorView>| {
                    let ours = v.current_texts(cx);
                    let plan = docx::Alignment::new(&v.document, &v.original_texts, ours, next);
                    v.reconcile(plan, false, cx)
                };
            v.inputs[1].update(cx, |i, cx| i.set_text("私の文".into(), cx));
            assert!(merge(v, document(&["見出し", "", "外部の文", "結び"]), cx));
            let merged = ["見出し", "私の文", "外部の文", "結び"];
            assert_eq!(v.current_texts(cx), merged);
            // The paragraph the draft is in was deleted: change nothing at all.
            assert!(!merge(v, document(&["見出し", "結び（外部）"]), cx));
            assert_eq!(v.current_texts(cx), merged);
            assert!(v.is_dirty(cx));
        });
    });
}

const ALMOST: Duration = Duration::from_millis(4900);
const REST: Duration = Duration::from_millis(200);

#[gpui::test]
fn docx_draft_notice_leaves_by_itself_and_moves_nothing(cx: &mut TestAppContext) {
    let mut case = Case::open("notice", rows(&["甲の段落", "乙の段落"]), cx);
    let name = case.keep_draft("東");
    let field = case.edit(|e, w, cx| {
        let field = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
        w.focus(&field.focus_handle(cx), cx);
        field.update(cx, |input, cx| {
            input.select_range("甲".len().."甲".len(), cx);
            input.replace_and_mark_text_in_range(None, "にほん", None, w, cx);
        });
        field
    });
    let editor = case.painted("docx-editor").unwrap();
    let paragraph = case.painted("docx-slot-0").unwrap();
    assert!(case.painted("docx-draft-notice").is_some());
    assert_eq!(case.painted("file-editor-problem"), None);
    let selection = case.edit(|_, _, cx| field.read(cx).selection_range());

    case.wait(ALMOST);
    assert!(case.notice().is_some());
    case.wait(REST);
    assert_eq!(case.notice(), None);
    assert_eq!(case.painted("docx-draft-notice"), None);
    assert_eq!(case.painted("docx-editor"), Some(editor));
    assert_eq!(case.painted("docx-slot-0"), Some(paragraph));
    case.edit(|e, w, cx| {
        assert!(e.is_composing(cx) && field.focus_handle(cx).is_focused(w));
        assert_eq!(field.read(cx).content.as_ref(), "甲にほんの段落");
        assert_eq!(field.read(cx).selection_range(), selection);
        field.update(cx, |input, cx| {
            input.replace_text_in_range(None, "日本", w, cx);
        });
    });
    // Neither the disk check nor time brings it back, and the copy is kept.
    case.poll();
    case.wait(ALMOST);
    assert_eq!(case.notice(), None);
    assert!(case.root.join(&name).is_file());
    case.edit(|e, _, _| assert_eq!(e.docx_sync.draft_copy.as_ref(), Some(&name)));
}

#[gpui::test]
fn docx_draft_notice_timers_never_reach_another_notice(cx: &mut TestAppContext) {
    let mut case = Case::open("timers", rows(&["甲の段落", "乙の段落"]), cx);
    let mut other = Case::open("timers-other", rows(&["甲の段落", "乙の段落"]), cx);
    let first = case.keep_draft("東");
    case.wait(Duration::from_secs(2));
    // Replaced while showing: the first timer has three seconds left.
    let second = case.keep_draft("西");
    assert_ne!(first, second);
    other.keep_draft("東");
    case.wait(Duration::from_secs(2));

    // Closed by hand, with the caret where it was.
    let field = case.edit(|e, w, cx| {
        let field = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
        w.focus(&field.focus_handle(cx), cx);
        field.update(cx, |input, cx| input.select_range(0.."甲".len(), cx));
        field
    });
    let close = case.painted("docx-dismiss-notice").unwrap().center();
    case.visual.simulate_click(close, Default::default());
    case.visual.run_until_parked();
    assert_eq!(case.notice(), None);
    assert!(other.notice().is_some(), "each document has its own notice");
    case.edit(|e, w, cx| {
        assert!(field.focus_handle(cx).is_focused(w));
        assert_eq!(field.read(cx).selection_range(), 0.."甲".len());
        assert_eq!(e.docx_sync.draft_copy.as_ref(), Some(&second));
    });

    // Past the deadlines of both earlier notices, short of the third.
    let third = case.keep_draft("南");
    case.wait(ALMOST);
    assert!(case.notice().unwrap().contains(&third));
    assert_eq!(other.notice(), None);
    case.wait(REST);
    assert_eq!(case.notice(), None);
    for name in [first, second, third] {
        assert!(case.root.join(name).is_file());
    }
}

#[gpui::test]
fn docx_draft_notice_goes_with_the_state_it_described(cx: &mut TestAppContext) {
    let mut case = Case::open("stale", rows(&["甲の段落", "乙の段落"]), cx);
    let saved = case.keep_draft("東");
    case.type_after(0, "甲", "追");
    case.edit(|e, _, cx| e.save(cx));
    assert_eq!(case.notice(), None);

    let merged = case.keep_draft("西");
    let mut external = case.texts();
    external[0].push_str("（外部）");
    let texts: Vec<_> = external.iter().map(String::as_str).collect();
    replace(&case.path, &rows(&texts));
    case.poll();
    assert_eq!(case.texts(), external);
    assert_eq!(case.notice(), None);

    let reloaded = case.keep_draft("南");
    case.edit(|e, w, cx| e.reload(w, cx));
    assert_eq!(case.notice(), None);

    case.edit(|e, _, cx| e.set_visible(true, cx));
    let hidden = case.keep_draft("北");
    case.edit(|e, _, cx| e.set_visible(false, cx));
    assert_eq!(case.notice(), None);
    case.edit(|e, _, cx| e.set_visible(true, cx));
    assert_eq!(case.notice(), None);

    case.edit(|e, _, _| {
        assert!(!e.dirty && !e.disk_changed && e.error.is_none());
        assert_eq!(e.docx_sync.draft_copy.as_ref(), Some(&hidden));
    });
    for name in [saved, merged, reloaded, hidden] {
        assert!(case.root.join(name).is_file());
    }
}

#[gpui::test]
fn docx_draft_notice_never_hides_an_open_conflict_or_error(cx: &mut TestAppContext) {
    let mut case = Case::open("open-conflict", rows(&["甲の段落", "乙の段落"]), cx);
    case.conflict("東");
    let external = fs::read(&case.path).unwrap();
    // Typing while the copy is written keeps the draft, and so the conflict.
    case.edit(|e, w, cx| {
        e.write_docx_copy(cx);
        assert!(e.saving);
        type_after(e, 0, "甲", "追", w, cx);
    });
    assert!(case.notice().unwrap().contains("新输入"));
    assert_eq!(case.texts(), ["甲追の段落", "乙私の段落"]);
    case.wait(ALMOST + REST);
    assert_eq!(case.notice(), None);
    assert!(case.painted("file-editor-problem").is_some());
    let name = case.edit(|e, _, _| {
        assert!(e.dirty && e.disk_changed && e.error.is_none());
        let name = e.docx_sync.draft_copy.clone().unwrap();
        assert!(e.draft_copy_hint().unwrap().contains(&name));
        name
    });
    assert_eq!(fs::read(&case.path).unwrap(), external);

    // The copy is written, but the version on disk cannot be loaded.
    let path = case.path.clone();
    case.edit(|e, _, cx| {
        e.write_docx_copy(cx);
        fs::write(&path, b"PK").unwrap();
    });
    assert!(case.notice().is_some());
    case.wait(ALMOST + REST);
    assert_eq!(case.notice(), None);
    assert!(case.painted("file-editor-problem").is_some());
    assert_eq!(case.texts(), ["甲追の段落", "乙私の段落"]);
    case.edit(|e, _, _| {
        assert!(e.dirty && e.disk_changed && e.error.is_some());
        let latest = e.docx_sync.draft_copy.as_ref().unwrap();
        assert_ne!(latest, &name);
        assert!(e.draft_copy_hint().unwrap().contains(latest));
    });
}

#[gpui::test]
fn docx_draft_copy_needs_a_conflict_that_is_still_there(cx: &mut TestAppContext) {
    let mut case = Case::open("no-conflict", rows(&["甲の段落", "乙の段落"]), cx);
    case.edit(|e, _, cx| e.keep_docx_copy(cx));
    case.assert_quiet(false);

    case.type_after(0, "甲", "追");
    case.type_after(1, "乙", "私");
    let external = rows(&["甲の段落", "乙外の段落"]);
    replace(&case.path, &external);
    case.poll();
    case.undo();
    // The conflicting edit is gone, but no disk check has run since.
    case.edit(|e, _, cx| {
        assert!(e.dirty && e.disk_changed);
        e.keep_docx_copy(cx);
    });
    case.assert_quiet(true);
    assert_eq!(case.texts(), ["甲追の段落", "乙外の段落"]);
    assert_eq!(fs::read(&case.path).unwrap(), external);
}

/// Unsaved text, an external change to the same paragraph, one save, another
/// external change, and one more save that beats the disk check.
#[gpui::test]
fn docx_same_paragraph_survives_rounds_of_external_edits_and_saves(cx: &mut TestAppContext) {
    let body = |text: &str| {
        let bold = "<w:r><w:rPr><w:b/></w:rPr><w:t>志望理由：</w:t></w:r>";
        package(
            &format!("<w:p>{bold}<w:r><w:t>{text}</w:t></w:r></w:p>"),
            "版一",
        )
    };
    let mut case = Case::open("rounds", body("私は経済を学ぶ。"), cx);
    // The new sentence opens like the one the other program edits, which was
    // reported as the same place although neither touched the other's text.
    case.type_after(0, "志望理由：", "私は努力する。");
    let external = body("私は必ず経済を学ぶ。");
    replace(&case.path, &external);
    case.poll();
    case.assert_quiet(true);
    assert_eq!(
        case.texts(),
        ["志望理由：私は努力する。私は必ず経済を学ぶ。"]
    );
    assert_eq!(fs::read(&case.path).unwrap(), external);
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);

    case.type_after(0, "学ぶ。", "以上です。");
    replace(&case.path, &body("私は努力する。私は必ず経済学を学ぶ。"));
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    let both = "志望理由：私は努力する。私は必ず経済学を学ぶ。以上です。";
    assert_eq!(case.texts(), [both]);
    assert_eq!(case.disk().original_slot_texts(), [both]);
    let bytes = fs::read(&case.path).unwrap();
    let raw = String::from_utf8_lossy(&bytes);
    assert!(raw.contains("<w:r><w:rPr><w:b/></w:rPr><w:t>志望理由：</w:t></w:r>"));
    assert_eq!(raw.matches("<w:b/>").count(), 1);
    case.undo();
    assert_eq!(
        case.texts(),
        ["志望理由：私は努力する。私は必ず経済学を学ぶ。"]
    );
}

/// Unpacking and packing a file again with a script often numbers `paraId`
/// afresh: an id then belongs to the paragraph before or after.
#[gpui::test]
fn docx_renumbered_paragraph_ids_do_not_move_an_edit(cx: &mut TestAppContext) {
    let numbered = |texts: &[&str]| {
        let body: String = texts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                format!(
                    r#"<w:p xmlns:w14="http://schemas.microsoft.com/office/word/2010/wordml" w14:paraId="{:08X}"><w:r><w:t>{text}</w:t></w:r></w:p>"#,
                    i + 1
                )
            })
            .collect();
        package(&body, "版一")
    };
    let first = numbered(&["見出し", "", "本文の段落です", "", "結び"]);
    let mut case = Case::open("ids", first, cx);
    case.type_after(1, "", "私の文");
    case.type_after(2, "本文", "（私）");
    replace(
        &case.path,
        &numbered(&["見出し", "新しい導入", "", "本文の段落でした", "", "結び"]),
    );
    case.poll();
    case.assert_quiet(true);
    let merged = [
        "見出し",
        "新しい導入",
        "私の文",
        "本文（私）の段落でした",
        "",
        "結び",
    ];
    assert_eq!(case.texts(), merged);
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(case.disk().original_slot_texts(), merged);
}

#[gpui::test]
fn docx_split_and_joined_paragraphs_keep_unsaved_edits(cx: &mut TestAppContext) {
    let base = "第一の文です。第二の文です。第三の文です。";
    let mut case = Case::open("split", rows(&["前", base, "後"]), cx);
    case.type_after(1, "第一の", "新しい");
    case.type_after(1, "第三の文です", "よ");
    let centered = "<w:p><w:pPr><w:jc w:val=\"center\"/></w:pPr><w:r><w:t>第二の文です。第三の文でした。</w:t></w:r></w:p>";
    let body = [
        paragraph("前"),
        paragraph("第一の文です。"),
        centered.into(),
        paragraph("後"),
    ];
    replace(&case.path, &package(&body.concat(), "版二"));
    case.poll();
    case.assert_quiet(true);
    let merged = "第一の新しい文です。\n第二の文です。第三の文でしたよ。";
    assert_eq!(case.texts(), ["前", merged, "後"]);
    case.undo();
    case.undo();
    case.assert_quiet(false);
    assert_eq!(
        case.texts()[1],
        "第一の文です。\n第二の文です。第三の文でした。"
    );
    case.redo();
    case.redo();
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(
        case.disk().original_slot_texts(),
        [
            "前",
            "第一の新しい文です。",
            "第二の文です。第三の文でしたよ。",
            "後"
        ]
    );
    let bytes = fs::read(&case.path).unwrap();
    let raw = String::from_utf8_lossy(&bytes);
    assert_eq!(raw.matches("w:val=\"center\"").count(), 1);

    let two = rows(&["前", "一つ目の段落です。", "二つ目の段落です。", "後"]);
    let mut case = Case::open("join", two, cx);
    case.type_after(2, "二つ目の", "大事な");
    replace(
        &case.path,
        &rows(&["前", "一つ目の段落です。二つ目の段落でした。", "後"]),
    );
    case.poll();
    case.assert_quiet(true);
    let merged = ["前", "一つ目の段落です。二つ目の大事な段落でした。", "後"];
    assert_eq!(case.texts(), merged);
    case.undo();
    case.assert_quiet(false);
    assert_eq!(case.texts()[1], "一つ目の段落です。二つ目の段落でした。");
    case.redo();
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(case.disk().original_slot_texts(), merged);
}

#[gpui::test]
fn docx_blanks_and_long_rewrites_are_placed_by_their_neighbours(cx: &mut TestAppContext) {
    let mut case = Case::open(
        "neighbours",
        rows(&[
            "見出し",
            "",
            "前半の説明を書きます",
            "",
            "後半の考察を書きます",
            "",
        ]),
        cx,
    );
    case.type_after(3, "", "私の文");
    replace(
        &case.path,
        &rows(&[
            "見出し",
            "",
            "前半の説明を詳しく書きました",
            "",
            "後半の考察を詳しく書きました",
            "",
            "追加の節",
        ]),
    );
    case.poll();
    case.assert_quiet(true);
    assert_eq!(
        case.texts(),
        [
            "見出し",
            "",
            "前半の説明を詳しく書きました",
            "私の文",
            "後半の考察を詳しく書きました",
            "",
            "追加の節"
        ]
    );

    // Every paragraph rewritten, more of them than are compared in pairs.
    let text = |n: usize, end: &str| format!("topic{n} alpha{n} beta{n} gamma{n} {end}");
    let owned: Vec<_> = (0..30).map(|n| text(n, "を学ぶ")).collect();
    let texts: Vec<_> = owned.iter().map(String::as_str).collect();
    let mut case = Case::open("rewrite", rows(&texts), cx);
    case.type_after(17, "alpha17", "加筆");
    let mut external = vec!["新しい導入の段落".to_owned()];
    external.extend((0..30).map(|n| text(n, "を調べる")));
    let texts: Vec<_> = external.iter().map(String::as_str).collect();
    replace(&case.path, &rows(&texts));
    case.poll();
    case.assert_quiet(true);
    external[18] = external[18].replace("alpha17", "alpha17加筆");
    assert_eq!(case.texts(), external);

    // A row added between two others of a form.
    let table = |fields: &[&str]| {
        let row = |name: &&str| {
            let name = paragraph(name);
            format!("<w:tr><w:tc>{name}</w:tc><w:tc><w:p/></w:tc></w:tr>")
        };
        let rows: String = fields.iter().map(row).collect();
        package(&format!("<w:tbl>{rows}</w:tbl>"), "版一")
    };
    let mut case = Case::open("row", table(&["氏名", "住所"]), cx);
    case.type_after(3, "", "東京都");
    replace(&case.path, &table(&["氏名", "電話", "住所"]));
    case.poll();
    case.assert_quiet(true);
    assert_eq!(case.texts(), ["氏名", "", "電話", "", "住所", "東京都"]);
}

#[gpui::test]
fn docx_conflicts_name_their_reason_and_place(cx: &mut TestAppContext) {
    use docx::Reason;
    let mut case = Case::open("reason", rows(&["前文。", "甲。乙丙丁"]), cx);
    case.type_all(1, "甲。乙私丁");
    let external = rows(&["前文。", "甲。乙外丁"]);
    replace(&case.path, &external);
    case.poll();
    assert_eq!(case.conflicts(), [(1, Reason::SameText)]);
    let message = case.edit(|e, _, cx| e.conflict_message(cx).unwrap());
    assert!(message.contains("第 2 段") && message.contains(Reason::SameText.label()));
    assert!(!message.contains('乙'), "a notice must not quote the text");
    let button = case.painted("docx-show-conflict").unwrap().center();
    case.visual.simulate_click(button, Default::default());
    case.visual.run_until_parked();
    case.edit(|e, w, cx| {
        let field = e.docx.as_ref().unwrap().read(cx).inputs[1].clone();
        assert!(field.focus_handle(cx).is_focused(w));
        let field = field.read(cx);
        assert_eq!(&field.content[field.selection_range()], "私");
    });
    // The same version again, or a save, neither writes nor reports anew.
    replace(&case.path, &external);
    case.poll();
    case.edit(|e, _, cx| e.save(cx));
    assert_eq!(case.conflicts(), [(1, Reason::SameText)]);
    assert_eq!(case.texts()[1], "甲。乙私丁");
    assert_eq!(fs::read(&case.path).unwrap(), external);
    case.assert_single_file();
    // Settled by hand.
    case.type_all(1, "甲。乙外丁");
    case.poll();
    assert!(case.conflicts().is_empty());
    case.assert_quiet(false);

    let link = format!(
        r#"<w:p><w:hyperlink w:anchor="a"><w:r><w:t>{}</w:t></w:r></w:hyperlink></w:p>"#,
        "本文の段落です"
    );
    let broken = "<w:p><w:r><w:t>本文の段落です</w:t><w:br/><w:t>外</w:t></w:r></w:p>";
    let around = |body: &str| {
        let body = format!("{}{body}{}", paragraph("前"), paragraph("後"));
        package(&body, "版一")
    };
    for (name, ours, theirs, reason) in [
        (
            "place",
            "本文の段落です私",
            paragraph("本文の段落です外"),
            Reason::SamePlace,
        ),
        ("gone", "本文の段落です私", String::new(), Reason::Missing),
        ("link", "本文の段落です私", link, Reason::Protected),
        (
            "breaks",
            "本文の段落です\n私",
            broken.to_owned(),
            Reason::LineBreaks,
        ),
    ] {
        let mut case = Case::open(name, rows(&["前", "本文の段落です", "後"]), cx);
        case.type_all(1, ours);
        let external = around(&theirs);
        replace(&case.path, &external);
        case.poll();
        assert_eq!(case.conflicts(), [(1, reason)], "{name}");
        assert_eq!(case.texts(), ["前", ours, "後"]);
        assert_eq!(fs::read(&case.path).unwrap(), external);
        case.assert_single_file();
    }
}

/// Another program may write what it made from a version older than the last
/// save. Nothing tells that from a deletion on purpose, so nothing is undone
/// for the user, and nothing they saved is gone either.
#[gpui::test]
fn docx_saved_text_missing_from_an_external_version_can_be_restored(cx: &mut TestAppContext) {
    let mut case = Case::open("older", rows(&["山を歩いた。", "海の段落です。"]), cx);
    case.type_after(0, "た。", "追記です。");
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    let older = rows(&["山を歩いた。", "海の段落でした。"]);
    replace(&case.path, &older);
    case.poll();
    assert_eq!(case.texts(), ["山を歩いた。", "海の段落でした。"]);
    assert!(case.notice().unwrap().contains("撤销"));
    case.edit(|e, _, _| assert!(!e.dirty && !e.disk_changed && e.error.is_none()));
    case.undo();
    let both = ["山を歩いた。追記です。", "海の段落でした。"];
    assert_eq!(case.texts(), both);
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(case.disk().original_slot_texts(), both);

    // While it is still being written, a merge would keep half of it.
    case.type_after(0, "追記です。", "続きです。");
    replace(&case.path, &older);
    case.poll();
    assert_eq!(case.conflicts(), [(0, docx::Reason::Reverted)]);
    assert_eq!(case.texts()[0], "山を歩いた。追記です。続きです。");
    assert_eq!(fs::read(&case.path).unwrap(), older);
}

/// While a sync client replaces a file it can have no name for a moment. One
/// save is enough even then.
#[gpui::test]
fn docx_save_goes_on_after_the_file_was_out_of_reach(cx: &mut TestAppContext) {
    let mut case = Case::open("gap", rows(&["甲の段落です", "乙の段落です"]), cx);
    case.edit(|e, _, _| e.visible = true);
    case.type_after(0, "甲", "（私）");
    fs::remove_file(&case.path).unwrap();
    case.edit(|e, _, cx| e.save(cx));
    case.edit(|e, _, _| {
        assert!(e.dirty && !e.saving && !e.loading && e.error.is_some());
    });
    assert_eq!(case.files(), 0);
    replace(&case.path, &rows(&["甲の段落でした", "乙の段落です"]));
    for _ in 0..3 {
        case.wait(Duration::from_secs(2));
    }
    case.assert_quiet(false);
    let merged = ["甲（私）の段落でした", "乙の段落です"];
    assert_eq!(case.texts(), merged);
    assert_eq!(case.disk().original_slot_texts(), merged);
}

#[gpui::test]
fn docx_draft_copy_is_written_once_whatever_the_disk_does(cx: &mut TestAppContext) {
    let mut case = Case::open("once", rows(&["甲の段落", "乙の段落"]), cx);
    case.conflict("東");
    // A double click.
    case.edit(|e, _, cx| {
        e.keep_docx_copy(cx);
        e.keep_docx_copy(cx);
    });
    assert_eq!(case.files(), 2);
    assert_eq!(case.texts()[1], "乙東の段落");

    // The file changes again while the copy is written.
    case.conflict("西");
    let path = case.path.clone();
    let latest = ["甲外の段落", "乙西東の段落"];
    case.edit(|e, _, cx| {
        e.write_docx_copy(cx);
        assert!(e.saving);
        replace(&path, &rows(&latest));
    });
    assert_eq!(case.files(), 3);
    assert_eq!(case.texts(), latest);
    let name = case.edit(|e, _, _| {
        assert!(!e.dirty && !e.disk_changed && e.error.is_none());
        e.docx_sync.draft_copy.clone().unwrap()
    });
    let copy = parse_docx(fs::read(case.root.join(name)).unwrap()).unwrap();
    assert_eq!(copy.original_slot_texts(), ["甲の段落", "乙私東の段落"]);

    // Clicked again and again while the file cannot be read.
    case.conflict("南");
    let draft = case.texts();
    fs::write(&case.path, b"PK").unwrap();
    for _ in 0..3 {
        case.edit(|e, _, cx| e.keep_docx_copy(cx));
        assert_eq!(case.texts(), draft);
        assert_eq!(case.files(), 4);
    }
    case.edit(|e, _, _| assert!(e.dirty && e.disk_changed && e.error.is_some()));
    // As soon as it can be, the version on disk is loaded as asked.
    let latest = ["甲外の段落", "乙北の段落"];
    replace(&case.path, &rows(&latest));
    case.poll();
    assert_eq!(case.texts(), latest);
    case.edit(|e, _, _| assert!(!e.dirty && !e.disk_changed && e.error.is_none()));
    assert_eq!(case.files(), 4);
}

/// Pasted text can have characters a save leaves out. The paragraph on disk is
/// still the one in the editor, for this change and the next.
#[gpui::test]
fn docx_characters_a_file_cannot_hold_leave_the_paragraph_mergeable(cx: &mut TestAppContext) {
    let mut case = Case::open("controls", rows(&["前", "本文の段落です", "後"]), cx);
    case.type_after(1, "です", "。\u{b}GDP\u{c}値\r\n次の行");
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(
        case.disk().original_slot_texts(),
        ["前", "本文の段落です。GDP値", "次の行", "後"]
    );
    case.type_after(1, "次の", "大事な");
    replace(
        &case.path,
        &rows(&["前", "本文の段落でした。GDP値", "次の行", "後"]),
    );
    case.poll();
    case.assert_quiet(true);
    let merged = ["前", "本文の段落でした。GDP値\n次の大事な行", "後"];
    assert_eq!(case.texts(), merged);
    case.edit(|e, _, cx| {
        let field = e.docx.as_ref().unwrap().read(cx).inputs[1].read(cx);
        let caret = field.selection_range();
        assert!(caret.is_empty() && field.content[..caret.start].ends_with("大事な"));
    });
    case.undo();
    case.assert_quiet(false);
    assert_eq!(case.texts()[1], "本文の段落でした。GDP値\n次の行");
    case.redo();
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(
        case.disk().original_slot_texts(),
        ["前", "本文の段落でした。GDP値", "次の大事な行", "後"]
    );
}

/// The copy was written, the version on disk could not be read yet, and the
/// user went on. That version must not replace a draft it was not meant for.
#[gpui::test]
fn docx_a_later_edit_withdraws_the_load_a_draft_copy_waits_for(cx: &mut TestAppContext) {
    let mut case = Case::open("withdraw", rows(&["甲の段落", "乙の段落"]), cx);
    case.conflict("東");
    fs::write(&case.path, b"PK").unwrap();
    case.edit(|e, _, cx| e.keep_docx_copy(cx));
    assert_eq!(case.files(), 2);
    case.type_after(0, "甲", "追");
    case.undo();
    let latest = ["甲の段落", "乙北の段落"];
    let external = rows(&latest);
    replace(&case.path, &external);
    case.poll();
    assert_eq!(case.texts(), ["甲の段落", "乙私の段落"]);
    assert_eq!(case.conflicts(), [(1, docx::Reason::SamePlace)]);
    case.edit(|e, _, _| assert!(e.dirty && e.error.is_none()));

    // Asked again, the same draft needs no second copy.
    case.edit(|e, _, cx| e.keep_docx_copy(cx));
    assert_eq!(case.texts(), latest);
    assert_eq!(case.files(), 2);
    assert_eq!(fs::read(&case.path).unwrap(), external);
    case.edit(|e, _, _| assert!(!e.dirty && !e.disk_changed && e.error.is_none()));
}

#[gpui::test]
fn docx_conflict_undone_while_a_copy_is_written_does_not_stay_on_screen(cx: &mut TestAppContext) {
    let mut case = Case::open("undone", rows(&["甲の段落", "乙の段落"]), cx);
    case.edit(|e, _, _| e.visible = true);
    let external = case.conflict("東");
    case.edit(|e, w, cx| {
        e.write_docx_copy(cx);
        assert!(e.saving);
        let view = e.docx.clone().unwrap();
        view.update(cx, |v, cx| v.undo(w, cx));
    });
    // No file event follows: the editor has to look again by itself.
    for _ in 0..3 {
        case.wait(Duration::from_secs(2));
    }
    assert_eq!(case.texts(), external);
    assert!(case.conflicts().is_empty());
    assert_eq!(case.painted("file-editor-problem"), None);
    case.edit(|e, _, _| assert!(!e.dirty && !e.saving && e.error.is_none()));
}

#[gpui::test]
fn docx_save_asked_for_in_a_composition_runs_once_it_ends(cx: &mut TestAppContext) {
    let mut case = Case::open("ime-save", rows(&["甲の段落です", "乙"]), cx);
    let compose = |case: &mut Case| {
        case.edit(|e, w, cx| {
            e.visible = true;
            let field = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
            field.update(cx, |input, cx| {
                input.select_range("甲".len().."甲".len(), cx);
                input.replace_and_mark_text_in_range(None, "にほん", None, w, cx);
            });
            e.save(cx);
            assert!(!e.saving, "a composition is never saved half way");
        });
    };
    let commit = |case: &mut Case| {
        case.edit(|e, w, cx| {
            let field = e.docx.as_ref().unwrap().read(cx).inputs[0].clone();
            field.update(cx, |input, cx| {
                input.replace_text_in_range(None, "日本", w, cx);
            });
        });
    };
    compose(&mut case);
    case.wait(Duration::from_secs(2));
    case.edit(|e, _, cx| assert!(e.is_composing(cx) && e.dirty));
    assert_eq!(case.disk().original_slot_texts(), ["甲の段落です", "乙"]);
    commit(&mut case);
    for _ in 0..2 {
        case.wait(Duration::from_secs(2));
    }
    case.assert_quiet(false);
    let saved = ["甲日本の段落です", "乙"];
    assert_eq!(case.disk().original_slot_texts(), saved);

    // Saved by hand meanwhile: nothing typed after that is saved unasked.
    compose(&mut case);
    commit(&mut case);
    case.edit(|e, _, cx| e.save(cx));
    case.type_after(1, "乙", "未保存");
    for _ in 0..2 {
        case.wait(Duration::from_secs(2));
    }
    case.assert_quiet(true);
    assert_eq!(
        case.disk().original_slot_texts(),
        ["甲日本日本の段落です", "乙"]
    );
}

#[gpui::test]
fn docx_notice_of_lost_text_outlives_the_save_it_was_found_in(cx: &mut TestAppContext) {
    let mut case = Case::open("lost", rows(&["山を歩いた。", "海の段落です。"]), cx);
    case.type_after(0, "た。", "追記です。");
    case.edit(|e, _, cx| e.save(cx));
    case.type_after(1, "海の", "青い");
    replace(&case.path, &rows(&["山を歩いた。", "海の段落でした。"]));
    case.edit(|e, _, cx| e.save(cx));
    let merged = ["山を歩いた。", "海の青い段落でした。"];
    assert_eq!(case.disk().original_slot_texts(), merged);
    assert_eq!(case.texts(), merged);
    assert!(case.notice().unwrap().contains("撤销"));
    case.undo();
    assert_eq!(
        case.texts(),
        ["山を歩いた。追記です。", "海の青い段落でした。"]
    );
    case.wait(ALMOST + REST);
    assert_eq!(case.notice(), None);
}

/// Every paragraph of a document without ids polished at once, while the user
/// wrote in a few of them.
#[gpui::test]
fn docx_polishing_every_paragraph_merges_with_a_few_local_edits(cx: &mut TestAppContext) {
    let texts = [
        "地元の商店街で育ちました",
        "祖父の店を手伝い始めた",
        "帳簿の数字に興味を持った",
        "高校では統計の本を読んだ",
        "友人と模擬店を開いた",
        "売上を毎日記録した",
        "価格を変えると客が増えた",
        "その理由を先生に尋ねた",
        "需要という言葉を知った",
        "図書館で論文を探した",
        "分析の方法を学びたい",
        "貴学の講義は実践的だ",
        "少人数の演習に魅力がある",
        "留学生の支援も手厚い",
        "入学後は計量を中心に学ぶ",
        "二年次に調査へ参加する",
        "三年次に論文を準備する",
        "語学の訓練も続ける",
        "卒業後は大学院へ進む",
        "将来は故郷に戻りたい",
        "商店街の再生に取り組む",
        "以上が私の志望理由です",
    ];
    let mut case = Case::open("polish", rows(&texts), cx);
    let edits = [
        (0, "地元", "町"),
        (5, "売上", "高"),
        (12, "少人数", "制"),
        (21, "以上", "三点"),
    ];
    for (slot, after, text) in edits {
        case.type_after(slot, after, text);
    }
    let mut polished: Vec<String> = texts
        .iter()
        .map(|text| {
            let (at, _) = text.char_indices().next_back().unwrap();
            format!("{}、さらに{}", &text[..at], &text[at..])
        })
        .collect();
    let external: Vec<&str> = polished.iter().map(String::as_str).collect();
    let external = rows(&external);
    replace(&case.path, &external);
    case.poll();
    case.assert_quiet(true);
    for (slot, after, text) in edits {
        polished[slot] = polished[slot].replacen(after, &format!("{after}{text}"), 1);
    }
    assert_eq!(case.texts(), polished);
    assert_eq!(fs::read(&case.path).unwrap(), external);
    case.edit(|e, _, cx| e.save(cx));
    case.assert_quiet(false);
    assert_eq!(case.disk().original_slot_texts(), polished);
}
