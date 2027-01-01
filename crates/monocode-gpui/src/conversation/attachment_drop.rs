use super::*;
use crate::{explorer::DraggedFile, pane_layout::Edge};
use gpui::{Bounds, ExternalPaths, Pixels, Point};

/// Dropped editable file(s) onto a chat pane edge to open in a split editor.
#[derive(Clone, Debug)]
pub(crate) struct SplitFileDrop {
    pub(crate) paths: Vec<std::path::PathBuf>,
    pub(crate) edge: Edge,
}
impl EventEmitter<SplitFileDrop> for Conversation {}

/// Returns the split edge when `position` sits inside the outer edge band of
/// `bounds`, or `None` when in the central attachment-drop region.
pub(crate) fn split_edge_for_drop(position: Point<Pixels>, bounds: Bounds<Pixels>) -> Option<Edge> {
    if !bounds.contains(&position) {
        return None;
    }
    let width = bounds.size.width.as_f32();
    let height = bounds.size.height.as_f32();
    if width <= 1. || height <= 1. {
        return None;
    }
    let band_x = (width * 0.22).clamp(48., 140.).min(width * 0.38);
    let band_y = (height * 0.22).clamp(48., 120.).min(height * 0.38);
    let dl = (position.x - bounds.left()).as_f32().max(0.);
    let dr = (bounds.right() - position.x).as_f32().max(0.);
    let dt = (position.y - bounds.top()).as_f32().max(0.);
    let db = (bounds.bottom() - position.y).as_f32().max(0.);
    let candidates = [
        (dl <= band_x).then_some((Edge::Left, dl / band_x.max(1.))),
        (dr <= band_x).then_some((Edge::Right, dr / band_x.max(1.))),
        (dt <= band_y).then_some((Edge::Top, dt / band_y.max(1.))),
        (db <= band_y).then_some((Edge::Bottom, db / band_y.max(1.))),
    ];
    candidates
        .into_iter()
        .flatten()
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(edge, _)| edge)
}

fn has_editable_file(paths: &[std::path::PathBuf]) -> bool {
    paths
        .iter()
        .any(|path| crate::file_editor::supports_in_app_split_edit(path))
}

impl Conversation {
    /// Like the session drop region, accepts files over the transcript as well
    /// as the input. Dropping editable files onto the outer edges splits them
    /// beside the chat; dropping in the center attaches them to the prompt.
    pub(super) fn attachment_drop_target(
        &mut self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        if !cx.has_active_drag() {
            self.file_drag = false;
            self.file_drop_edge = None;
        }
        div()
            .id(id)
            .debug_selector(move || id.into())
            .key_context("Session")
            .relative()
            .child(self.completion.read(cx).container_probe())
            .on_drag_move::<ExternalPaths>(cx.listener(
                |this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                    let over = event.bounds.contains(&event.event.position);
                    let edge = if over && has_editable_file(event.drag(cx).paths()) {
                        split_edge_for_drop(event.event.position, event.bounds)
                    } else {
                        None
                    };
                    this.set_file_drag(over, edge, cx);
                },
            ))
            .on_drag_move::<DraggedFile>(cx.listener(
                |this, event: &gpui::DragMoveEvent<DraggedFile>, _, cx| {
                    let over = event.bounds.contains(&event.event.position);
                    let edge = if over
                        && crate::file_editor::supports_in_app_split_edit(&event.drag(cx).0)
                    {
                        split_edge_for_drop(event.event.position, event.bounds)
                    } else {
                        None
                    };
                    this.set_file_drag(over, edge, cx);
                },
            ))
            .on_file_drop_exit(cx.listener(|this, _, _, cx| this.set_file_drag(false, None, cx)))
            .on_mouse_exit(cx.listener(|this, _, _, cx| this.set_file_drag(false, None, cx)))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.set_file_drag(false, None, cx)),
            )
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && this.file_drag {
                    cx.stop_active_drag(window);
                    this.set_file_drag(false, None, cx);
                    cx.stop_propagation();
                }
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                let edge = this.file_drop_edge.take();
                this.set_file_drag(false, None, cx);
                if paths.paths().is_empty() {
                    this.attachment_error =
                        Some("未收到文件。请先保存图片，再将文件拖到这里。".into());
                    cx.notify();
                    window.focus(&this.input.focus_handle(cx), cx);
                    return;
                }
                if let Some(edge) = edge {
                    let (editable, other): (Vec<_>, Vec<_>) = paths
                        .paths()
                        .iter()
                        .cloned()
                        .partition(|path| crate::file_editor::supports_in_app_split_edit(path));
                    if !editable.is_empty() {
                        cx.emit(SplitFileDrop {
                            paths: editable,
                            edge,
                        });
                        if !other.is_empty() {
                            this.add_attachments(other, cx);
                        }
                        return;
                    }
                }
                this.add_attachments(paths.paths().to_vec(), cx);
                window.focus(&this.input.focus_handle(cx), cx);
            }))
            .on_drop(cx.listener(|this, file: &DraggedFile, window, cx| {
                let edge = this.file_drop_edge.take();
                this.set_file_drag(false, None, cx);
                if let Some(edge) = edge
                    && crate::file_editor::supports_in_app_split_edit(&file.0)
                {
                    cx.emit(SplitFileDrop {
                        paths: vec![file.0.clone()],
                        edge,
                    });
                    return;
                }
                this.add_attachments(vec![file.0.clone()], cx);
                window.focus(&this.input.focus_handle(cx), cx);
            }))
    }

    fn set_file_drag(&mut self, over: bool, edge: Option<Edge>, cx: &mut Context<Self>) {
        if self.file_drag != over || self.file_drop_edge != edge {
            self.file_drag = over;
            self.file_drop_edge = edge;
            cx.notify();
        }
    }

    pub(super) fn attachment_drop_overlay(&self, radius: f32) -> Option<AnyElement> {
        if !self.file_drag {
            return None;
        }
        if let Some(edge) = self.file_drop_edge {
            let label = match edge {
                Edge::Left => crate::i18n::t("docs.drop_split_left"),
                Edge::Right => crate::i18n::t("docs.drop_split_right"),
                Edge::Top => crate::i18n::t("docs.drop_split_top"),
                Edge::Bottom => crate::i18n::t("docs.drop_split_bottom"),
            };
            let wash = div()
                .absolute()
                .bg(accent_color().opacity(0.14))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .bg(pane_fill())
                        .border_1()
                        .border_color(accent_color().opacity(0.5))
                        .text_size(px(12.))
                        .text_color(content(0.95))
                        .child(label),
                );
            let line = div().absolute().bg(accent_color());
            let (wash, line) = match edge {
                Edge::Left => (
                    wash.top_0().bottom_0().left_0().w_1_2(),
                    line.top_0().bottom_0().left_0().w(px(2.)),
                ),
                Edge::Right => (
                    wash.top_0().bottom_0().right_0().w_1_2(),
                    line.top_0().bottom_0().right_0().w(px(2.)),
                ),
                Edge::Top => (
                    wash.left_0().right_0().top_0().h_1_2(),
                    line.left_0().right_0().top_0().h(px(2.)),
                ),
                Edge::Bottom => (
                    wash.left_0().right_0().bottom_0().h_1_2(),
                    line.left_0().right_0().bottom_0().h(px(2.)),
                ),
            };
            return Some(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(radius))
                    .overflow_hidden()
                    .child(wash)
                    .child(line)
                    .into_any_element(),
            );
        }
        Some(
            div()
                .absolute()
                .inset_0()
                .rounded(px(radius))
                .bg(accent_color().opacity(0.08))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(content(0.7))
                .child(crate::i18n::t("run.drop_files"))
                .into_any_element(),
        )
    }
}
