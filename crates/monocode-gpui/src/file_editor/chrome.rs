use super::FileEditor;
use crate::{
    file_icons::file_type_icon,
    notifications::surface::glass_frame,
    right_panel::{icon_action, stroke, tabular},
    theme::*,
};
use gpui::{AnyElement, App, Context, MouseButton, Role, div, prelude::*, px};
use std::path::{Component, Path};

const HEADER_HEIGHT: f32 = 30.;
const CONTROL_HEIGHT: f32 = 20.;
const CONTROL_INSET: f32 = (HEADER_HEIGHT - 1. - CONTROL_HEIGHT) / 2.;

impl FileEditor {
    pub(super) fn path_header(&self, controls: Option<AnyElement>, cx: &App) -> AnyElement {
        let path = Path::new(&self.path);
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let git = self.git.read(cx);
        let root = [git.root.as_str(), self.cwd.as_str()]
            .into_iter()
            .filter(|root| !root.is_empty() && *root != "~")
            .map(Path::new)
            .filter(|root| path.strip_prefix(root).is_ok())
            .max_by_key(|root| root.as_os_str().len());
        let relative = root
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        let folders = relative
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" › ");
        let folders = if folders.is_empty() {
            root.and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            folders
        };
        div()
            .id("file-breadcrumbs")
            .debug_selector(|| "file-breadcrumbs".into())
            .role(Role::Navigation)
            .aria_label(crate::i18n::t("docs.file_path"))
            .aria_description(self.path.clone())
            .h(px(HEADER_HEIGHT))
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .pl_3()
            .pr(px(CONTROL_INSET))
            .border_b_1()
            .border_color(stroke())
            .text_size(px(11.))
            .line_height(px(16.))
            .child(file_type_icon(&name, false, false, 16.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(!folders.is_empty(), |d| {
                        d.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(content(0.45))
                                .child(folders),
                        )
                        .child(icon("chevron-right", 12.).text_color(content(0.3)))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_shrink(0.1)
                            .truncate()
                            .text_color(content(0.85))
                            .child(name.into_owned()),
                    ),
            )
            .children(controls)
            .into_any_element()
    }

    pub(super) fn word_wrap_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let wrap = self.input.read(cx).word_wrap();
        div()
            .id("file-word-wrap")
            .debug_selector(|| "file-word-wrap".into())
            .role(Role::Button)
            .aria_label(crate::i18n::t("docs.word_wrap"))
            .aria_description(crate::i18n::t("docs.toggle_word_wrap"))
            .aria_toggled(if wrap {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .cursor_pointer()
            .flex_shrink_0()
            .h(px(CONTROL_HEIGHT))
            .px_2()
            .flex()
            .items_center()
            .rounded_md()
            .text_size(px(11.))
            .line_height(px(14.))
            .text_color(content(if wrap { 1. } else { 0.45 }))
            .when(wrap, |d| d.bg(content(0.15)))
            .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
            .child(crate::i18n::t("docs.wrap"))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_word_wrap(cx)))
            .into_any_element()
    }

    pub(super) fn view_mode_control(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("file-mode")
            .role(Role::TabList)
            .aria_label(crate::i18n::t("docs.file_view"))
            .h(px(CONTROL_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .rounded_md()
            .bg(content(0.1))
            .p(px(2.))
            .children(
                [("Preview", true), ("Source", false)]
                    .into_iter()
                    .map(|(label, preview)| {
                        div()
                            .id(label)
                            .role(Role::Tab)
                            .aria_label(crate::i18n::t(if preview {
                                "docs.preview"
                            } else {
                                "docs.source"
                            }))
                            .aria_selected(self.preview == preview)
                            .cursor_pointer()
                            .h_full()
                            .flex()
                            .items_center()
                            .px_2()
                            .rounded(px(4.))
                            .text_size(px(11.))
                            .line_height(px(14.))
                            .text_color(content(if self.preview == preview { 1. } else { 0.45 }))
                            .when(self.preview == preview, |d| d.bg(content(0.15)))
                            .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                            .child(crate::i18n::t(if preview {
                                "docs.preview"
                            } else {
                                "docs.source"
                            }))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.preview != preview {
                                    this.toggle_preview(window, cx);
                                }
                            }))
                    }),
            )
            .into_any_element()
    }

    pub(super) fn status_footer(&self, cx: &App) -> AnyElement {
        let input = self.input.read(cx);
        let (line, column) = input.cursor_location();
        let lines = input.editor_line_count();
        let document = self.document.as_ref();
        let ending = match document {
            Some(document) if document.crlf => "CRLF",
            Some(document) if document.cr => "CR",
            _ => "LF",
        };
        let encoding = if document.is_some_and(|document| document.bom) {
            "UTF-8 BOM"
        } else {
            "UTF-8"
        };
        let position = crate::i18n::tf(
            "docs.cursor_position",
            &[("line", &line.to_string()), ("column", &column.to_string())],
        );
        let details = format!(
            "{} · {encoding} · {ending}",
            crate::i18n::tf(
                if lines == 1 {
                    "docs.line_one"
                } else {
                    "docs.line_many"
                },
                &[("count", &lines.to_string())],
            )
        );
        div()
            .id("file-editor-status")
            .debug_selector(|| "file-editor-status".into())
            .role(Role::Status)
            .aria_label(format!("{position} · {details}"))
            .h(px(24.))
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .border_t_1()
            .border_color(stroke())
            .font_features(tabular())
            .text_size(px(10.))
            .line_height(px(16.))
            .text_color(content(0.45))
            .child(div().flex_shrink_0().child(position))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    .child(details),
            )
            .into_any_element()
    }

    pub(super) fn docx_header_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let dirty = self.dirty;
        let saving = self.saving;
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1p5()
            .when(self.disk_changed, |d| {
                d.child(
                    div()
                        .id("docx-show-conflict")
                        .debug_selector(|| "docx-show-conflict".into())
                        .role(Role::Button)
                        .aria_label("定位冲突")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .h(px(CONTROL_HEIGHT))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .text_color(gpui::rgb(0xfbbf24))
                        .hover(|s| s.bg(content(0.1)))
                        .child("定位冲突")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(view) = this.docx.clone() {
                                view.update(cx, |view, cx| view.show_conflict(window, cx));
                            }
                        })),
                )
                .child(
                    div()
                        .id("docx-save-draft-copy")
                        .debug_selector(|| "docx-save-draft-copy".into())
                        .role(Role::Button)
                        .aria_label("另存草稿并载入磁盘版")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .h(px(CONTROL_HEIGHT))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .bg(gpui::rgb(0xfbbf24).opacity(0.18))
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .text_color(gpui::rgb(0xfbbf24))
                        .hover(|s| s.bg(gpui::rgb(0xfbbf24).opacity(0.28)))
                        .child("另存草稿并载入磁盘版")
                        .on_click(cx.listener(|this, _, _, cx| this.keep_docx_copy(cx))),
                )
            })
            .child(
                div()
                    .id("docx-save-file")
                    .debug_selector(|| "docx-save-file".into())
                    .role(Role::Button)
                    .aria_label(crate::i18n::t("common.save"))
                    .cursor_pointer()
                    .flex_shrink_0()
                    .h(px(CONTROL_HEIGHT))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded_md()
                    .text_size(px(11.))
                    .line_height(px(14.))
                    .map(|d| {
                        if dirty {
                            d.bg(accent_color().opacity(0.22))
                                .text_color(content(1.))
                                .hover(|s| s.bg(accent_color().opacity(0.32)))
                        } else {
                            d.text_color(content(0.45))
                                .hover(|s| s.bg(content(0.1)).text_color(content(0.9)))
                        }
                    })
                    .child(if saving {
                        crate::i18n::t("docs.docx.saving")
                    } else if dirty {
                        crate::i18n::t("docs.docx.save_unsaved")
                    } else {
                        crate::i18n::t("common.save")
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .into_any_element()
    }

    /// Floats over the document, which keeps its place when this comes and
    /// goes. Clicking it leaves the caret and any composition alone.
    pub(super) fn draft_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let text = self.docx_sync.notice.as_ref()?.text.clone();
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(12.))
                .px_3()
                .flex()
                .justify_center()
                .child(
                    glass_frame()
                        .id("docx-draft-notice")
                        .debug_selector(|| "docx-draft-notice".into())
                        .role(Role::Status)
                        .aria_label(text.clone())
                        .block_mouse_except_scroll()
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .gap_2()
                                .px_3()
                                .py_2()
                                .text_size(px(12.))
                                .line_height(px(20.))
                                .child(div().flex_1().min_w_0().child(text))
                                .child(
                                    icon_action(
                                        "docx-dismiss-notice",
                                        crate::i18n::t("common.close"),
                                        "x",
                                        true,
                                    )
                                    .debug_selector(|| "docx-dismiss-notice".into())
                                    .cursor_pointer()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.dismiss_draft_notice(cx)),
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn docx_status_footer(&self, cx: &App) -> AnyElement {
        let Some(docx) = &self.docx else {
            return div().into_any_element();
        };
        let view = docx.read(cx);
        let chars = view.char_count(cx);
        let summary = &view.document.summary;
        let left = if self.saving {
            crate::i18n::t("docs.docx.saving").to_owned()
        } else if self.dirty {
            crate::i18n::tf("docs.docx.status_dirty", &[("chars", &chars.to_string())])
        } else {
            crate::i18n::tf("docs.docx.status_clean", &[("chars", &chars.to_string())])
        };
        let mut right_parts = vec![crate::i18n::t("docs.docx.format_preserved").to_owned()];
        if summary.table_count > 0 {
            right_parts.push(crate::i18n::tf(
                "docs.docx.table_count",
                &[("count", &summary.table_count.to_string())],
            ));
        }
        if summary.protected_block_count > 0 {
            right_parts.push(crate::i18n::tf(
                "docs.docx.protected_count",
                &[("count", &summary.protected_block_count.to_string())],
            ));
        }
        let details = right_parts.join(" · ");
        div()
            .id("file-editor-status")
            .debug_selector(|| "file-editor-status".into())
            .role(Role::Status)
            .aria_label(format!("{left} · {details}"))
            .h(px(24.))
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .border_t_1()
            .border_color(stroke())
            .font_features(tabular())
            .text_size(px(10.))
            .line_height(px(16.))
            .text_color(content(0.45))
            .child(div().flex_shrink_0().child(left))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    .child(details),
            )
            .into_any_element()
    }
}
