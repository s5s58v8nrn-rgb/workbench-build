//! Native local DOCX structured editor view.
//!
//! Renders editable body paragraphs and visual table grids using GPUI `Input`
//! fields (preserving macOS Chinese/Japanese IME composition, selection, and
//! clipboard operations), provides document-wide undo/redo across all slots,
//! and clearly displays protected non-text OOXML regions that are preserved
//! verbatim on save.

use crate::{
    i18n::{t, tf},
    input::{self, Input},
    right_panel::stroke,
    theme::*,
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, Role,
    ScrollHandle, SharedString, Subscription, Window, div, prelude::*, px, rgb,
};
use monocode_core::files::docx::{
    DocxAlignment, DocxBlock, DocxCellItem, DocxDocument, DocxEditableSlot, DocxProtectedBlock,
    DocxTable, ProtectionReason,
};

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
mod reconcile;
#[cfg(test)]
pub(super) use reconcile::Reason;
pub(super) use reconcile::{Alignment, Conflict};

const MAX_UNDO_ENTRIES: usize = 200;
/// Earlier texts remembered for each paragraph saved from here.
const MAX_SAVED_FROM: usize = 8;

pub(super) struct DocxChanged;

struct UndoEntry {
    slot_id: usize,
    before: String,
    after: String,
}

const WINDOW_THRESHOLD: usize = 192;
fn count_chars(text: &str) -> usize {
    text.chars()
        .filter(|ch| !matches!(*ch, '\n' | '\r'))
        .count()
}

#[derive(Default)]
struct Slots {
    active: HashMap<usize, (Entity<Input>, Subscription)>,
    seen: HashSet<usize>,
    rows: Vec<(usize, Option<usize>)>,
    row_for: Vec<usize>,
    dirty: HashSet<usize>,
    chars: usize,
    list: Option<gpui::ListState>,
}
impl Slots {
    fn index(
        document: &DocxDocument,
        snapshots: &[String],
        originals: &[String],
        already_windowed: bool,
    ) -> Self {
        let mut slots = Self::default();
        // A shorter external revision must not materialize the hidden slots.
        if !already_windowed && snapshots.len().max(document.blocks.len()) <= WINDOW_THRESHOLD {
            return slots;
        }
        slots.row_for.resize(snapshots.len(), 0);
        for (ix, block) in document.blocks.iter().enumerate() {
            if let DocxBlock::Table(table) = block {
                for (row_ix, row) in table.rows.iter().enumerate() {
                    slots.rows.push((ix, Some(row_ix)));
                    for item in row.cells.iter().flat_map(|cell| &cell.items) {
                        if let DocxCellItem::Editable(slot) = item {
                            slots.row_for[slot.id] = slots.rows.len();
                        }
                    }
                }
            } else {
                slots.rows.push((ix, None));
                if let DocxBlock::Editable(slot) = block {
                    slots.row_for[slot.id] = slots.rows.len();
                }
            }
        }
        for (id, text) in snapshots.iter().enumerate() {
            slots.chars += count_chars(text);
            if text != &originals[id] {
                slots.dirty.insert(id);
            }
        }
        slots.list = Some(gpui::ListState::new(
            slots.rows.len() + 1,
            gpui::ListAlignment::Top,
            px(100.),
        ));
        slots
    }
}

pub(super) struct DocxEditorView {
    slots: Slots,
    pub(super) document: Arc<DocxDocument>,
    pub(super) original_texts: Arc<[String]>,
    retired: Vec<FocusHandle>,
    snapshots: Vec<String>,
    /// By slot: the texts that saves from here replaced on disk, oldest first.
    pub(super) saved_from: Vec<Vec<String>>,
    /// Why the version on disk could not be merged, if it could not.
    pub(super) conflicts: Vec<Conflict>,
    next_conflict: usize,
    /// How many saved edits the last merged version lacked; undo has them.
    pub(super) restorable: usize,
    pub(super) inputs: Vec<Entity<Input>>,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    applying_history: bool,
    /// The slot typed in last, where the caret returns with the focus.
    last_slot: usize,
    focus: FocusHandle,
    pub(super) scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DocxChanged> for DocxEditorView {}

impl Focusable for DocxEditorView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DocxEditorView {
    fn style_input(field: &mut Input, slot: &DocxEditableSlot) {
        let size = font_size_for_slot(slot);
        let height = (size * 1.65).round();
        field.set_font_size(size);
        field.set_line_height(height);
        field.set_min_height(height);
        field.set_max_height(f32::MAX);
        field.set_centered(slot.style.alignment == DocxAlignment::Center);
    }

    fn build_input(
        slot: &DocxEditableSlot,
        cx: &mut Context<Self>,
    ) -> (Entity<Input>, Subscription) {
        let input = cx.new(|cx| {
            let mut field = Input::commit_message(cx);
            field.set_placeholder(
                t(if slot.in_table_cell {
                    "docs.docx.cell_placeholder"
                } else {
                    "docs.docx.paragraph_placeholder"
                }),
                cx,
            );
            Self::style_input(&mut field, slot);
            field.sync_paragraph(&slot.original_text, cx);
            field.set_read_only(crate::shell::exit::editing_frozen(cx));
            field
        });
        // Slot numbers are ordinal, not identities. A retained input may move.
        let sub = cx.subscribe(&input, |this, input, _: &input::Changed, cx| {
            let id = this
                .slots
                .active
                .iter()
                .find_map(|(&id, (field, _))| (field == &input).then_some(id))
                .or_else(|| this.inputs.iter().position(|field| field == &input));
            if let Some(i) = id {
                this.slot_edited(i, cx);
            }
        });
        (input, sub)
    }

    pub(super) fn new(document: DocxDocument, cx: &mut Context<Self>) -> Self {
        let original_texts = document.original_slot_texts();
        let slots = Slots::index(&document, &original_texts, &original_texts, false);
        let (inputs, subscriptions) = if slots.list.is_none() {
            document
                .editable_slots()
                .into_iter()
                .map(|slot| Self::build_input(slot, cx))
                .unzip()
        } else {
            (Vec::new(), Vec::new())
        };

        let mut view = Self {
            slots,
            snapshots: original_texts.clone(),
            saved_from: vec![Vec::new(); original_texts.len()],
            conflicts: Vec::new(),
            next_conflict: 0,
            restorable: 0,
            original_texts: original_texts.into(),
            retired: Vec::new(),
            document: document.into(),
            inputs,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            applying_history: false,
            last_slot: 0,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        if view.slots.list.is_some() && !view.snapshots.is_empty() {
            let doc = view.document.clone();
            view.mount(doc.editable_slots()[0], cx);
        }
        view
    }

    fn field(&self, id: usize) -> Option<&Entity<Input>> {
        self.inputs
            .get(id)
            .or_else(|| self.slots.active.get(&id).map(|pair| &pair.0))
    }
    fn mount(&mut self, slot: &DocxEditableSlot, cx: &mut Context<Self>) {
        let id = slot.id;
        self.slots.seen.insert(id);
        self.slots.active.entry(id).or_insert_with(|| {
            let pair = Self::build_input(slot, cx);
            if self.snapshots[id] != slot.original_text {
                pair.0
                    .update(cx, |i, cx| i.sync_paragraph(&self.snapshots[id], cx));
            }
            pair
        });
    }
    fn ensure_slot(&mut self, id: usize, cx: &mut Context<Self>) -> Option<Entity<Input>> {
        if let Some(list) = &self.slots.list {
            let row = *self.slots.row_for.get(id)?;
            if list.bounds_for_item(row).is_none() {
                list.scroll_to(gpui::ListOffset {
                    item_ix: row,
                    offset_in_item: px(0.),
                });
            } else {
                list.scroll_to_reveal_item(row);
            }
            if !self.slots.active.contains_key(&id) {
                let doc = self.document.clone();
                self.mount(doc.editable_slots().get(id)?, cx);
            }
        }
        self.field(id).cloned()
    }
    fn update_stats(&mut self, id: usize, before: &str, after: &str) {
        if let Some(list) = &self.slots.list {
            self.slots.chars = self.slots.chars - count_chars(before) + count_chars(after);
            if self.original_texts[id] == after {
                self.slots.dirty.remove(&id);
            } else {
                self.slots.dirty.insert(id);
            }
            let row = self.slots.row_for[id];
            list.remeasure_items(row..row + 1);
        }
    }

    fn slot_edited(&mut self, slot_id: usize, cx: &mut Context<Self>) {
        let Some(input) = self.field(slot_id) else {
            return;
        };
        if self.applying_history || input.read(cx).is_composing() {
            cx.emit(DocxChanged);
            cx.notify();
            return;
        }
        let next = input.read(cx).content.to_string();
        if let Some(prev) = self.snapshots.get_mut(slot_id)
            && *prev != next
        {
            let before = std::mem::replace(prev, next.clone());
            self.update_stats(slot_id, &before, &next);
            self.undo_stack.push(UndoEntry {
                slot_id,
                before,
                after: next,
            });
            if self.undo_stack.len() > MAX_UNDO_ENTRIES {
                let drop_count = self.undo_stack.len() - MAX_UNDO_ENTRIES;
                self.undo_stack.drain(..drop_count);
            }
            self.redo_stack.clear();
        }
        cx.emit(DocxChanged);
        cx.notify();
    }

    pub(super) fn freeze_inputs(&self, frozen: bool, cx: &mut Context<Self>) {
        for input in self
            .inputs
            .iter()
            .chain(self.slots.active.values().map(|pair| &pair.0))
        {
            input.update(cx, |field, _| field.set_read_only(frozen));
        }
    }

    pub(super) fn is_composing(&self, cx: &App) -> bool {
        self.inputs
            .iter()
            .chain(self.slots.active.values().map(|pair| &pair.0))
            .any(|input| input.read(cx).is_composing())
    }

    pub(super) fn current_texts(&self, cx: &App) -> Vec<String> {
        if self.slots.list.is_some() {
            let mut texts = self.snapshots.clone();
            for (&id, (input, _)) in &self.slots.active {
                texts[id] = input.read(cx).content.to_string();
            }
            return texts;
        }
        self.inputs
            .iter()
            .map(|input| input.read(cx).content.to_string())
            .collect()
    }

    pub(super) fn is_dirty(&self, cx: &App) -> bool {
        if self.slots.list.is_some() {
            return !self.slots.dirty.is_empty()
                || self.slots.active.iter().any(|(&id, (input, _))| {
                    input.read(cx).content.as_ref() != self.original_texts[id]
                });
        }
        self.inputs
            .iter()
            .zip(self.original_texts.iter())
            .any(|(input, original)| input.read(cx).content.as_ref() != original.as_str())
    }

    pub(super) fn char_count(&self, cx: &App) -> usize {
        if self.slots.list.is_some() {
            return self.slots.chars;
        }
        self.inputs
            .iter()
            .map(|input| {
                input
                    .read(cx)
                    .content
                    .chars()
                    .filter(|ch| *ch != '\n' && *ch != '\r')
                    .count()
            })
            .sum()
    }

    /// Records an atomic save of `submitted`, the texts captured when it began.
    ///
    /// The document parsed on open stays the base of every later save: each one
    /// patches it with the current texts, so only the bytes expected on disk
    /// change here. The live inputs are never rebuilt, even when a new line became
    /// a paragraph of its own, which keeps focus, IME composition, undo and
    /// anything typed while the save ran; that text differs from `submitted` and
    /// stays dirty.
    pub(super) fn mark_saved(
        &mut self,
        saved: DocxDocument,
        submitted: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        Arc::make_mut(&mut self.document).disk = saved.disk;
        for ((before, text), kept) in self
            .original_texts
            .iter()
            .zip(&submitted)
            .zip(&mut self.saved_from)
        {
            if before != text && !kept.contains(before) {
                if kept.len() == MAX_SAVED_FROM {
                    kept.remove(1);
                }
                kept.push(before.clone());
            }
        }
        if self.slots.list.is_some() {
            self.slots.dirty = self
                .snapshots
                .iter()
                .zip(&submitted)
                .enumerate()
                .filter_map(|(id, (a, b))| (a != b).then_some(id))
                .collect();
        }
        self.original_texts = submitted.into();
        cx.notify();
    }

    pub(super) fn body_focus_handle(&self, cx: &App) -> FocusHandle {
        self.field(self.last_slot)
            .or_else(|| self.field(0))
            .map(|input| input.focus_handle(cx))
            .unwrap_or_else(|| self.focus.clone())
    }

    pub(super) fn undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if crate::shell::exit::editing_frozen(cx) || self.is_composing(cx) {
            return;
        }
        let Some(entry) = self.undo_stack.pop() else {
            return;
        };
        let Some(input) = self.ensure_slot(entry.slot_id, cx) else {
            return;
        };
        self.applying_history = true;
        if let Some(slot) = self.snapshots.get_mut(entry.slot_id) {
            let old = std::mem::replace(slot, entry.before.clone());
            self.update_stats(entry.slot_id, &old, &entry.before);
        }
        input.update(cx, |field, cx| field.set_text(entry.before.clone(), cx));
        self.applying_history = false;
        self.redo_stack.push(entry);
        window.focus(&input.focus_handle(cx), cx);
        cx.emit(DocxChanged);
        cx.notify();
    }

    pub(super) fn redo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if crate::shell::exit::editing_frozen(cx) || self.is_composing(cx) {
            return;
        }
        let Some(entry) = self.redo_stack.pop() else {
            return;
        };
        let Some(input) = self.ensure_slot(entry.slot_id, cx) else {
            return;
        };
        self.applying_history = true;
        if let Some(slot) = self.snapshots.get_mut(entry.slot_id) {
            let old = std::mem::replace(slot, entry.after.clone());
            self.update_stats(entry.slot_id, &old, &entry.after);
        }
        input.update(cx, |field, cx| field.set_text(entry.after.clone(), cx));
        self.applying_history = false;
        self.undo_stack.push(entry);
        window.focus(&input.focus_handle(cx), cx);
        cx.emit(DocxChanged);
        cx.notify();
    }

    /// Where a paragraph is, in words the user can follow without its text.
    fn place(&self, slot: usize) -> String {
        let (mut paragraph, mut tables) = (0, 0);
        for block in &self.document.blocks {
            match block {
                DocxBlock::Editable(found) => {
                    paragraph += 1;
                    if found.id == slot {
                        return format!("第 {paragraph} 段");
                    }
                }
                DocxBlock::Protected(_) => paragraph += 1,
                DocxBlock::Table(table) => {
                    tables += 1;
                    for (row, cells) in table.rows.iter().enumerate() {
                        for (column, cell) in cells.cells.iter().enumerate() {
                            if cell.items.iter().any(
                                |item| matches!(item, DocxCellItem::Editable(s) if s.id == slot),
                            ) {
                                return format!(
                                    "表格 {tables} 第 {} 行第 {} 格",
                                    row + 1,
                                    column + 1
                                );
                            }
                        }
                    }
                }
            }
        }
        String::new()
    }

    /// What is in the way of the merge, and where.
    pub(super) fn conflict_message(&self) -> String {
        const SHOWN: usize = 3;
        let mut message = format!(
            "有 {} 处无法安全合并，保存已暂停，两份内容都已保留。",
            self.conflicts.len()
        );
        for conflict in self.conflicts.iter().take(SHOWN) {
            message.push_str(&format!(
                "{}：{}。",
                self.place(conflict.slot),
                conflict.reason.label()
            ));
        }
        if self.conflicts.len() > SHOWN {
            message.push_str("其余可逐个定位。");
        }
        message.push_str(
            "可点“定位冲突”跳到该处，撤销或改写后会重新合并；也可将草稿另存到同一目录后载入磁盘版本。",
        );
        message
    }

    pub(super) fn settle_conflicts(&mut self, cx: &mut Context<Self>) {
        if !self.conflicts.is_empty() {
            self.conflicts.clear();
            cx.notify();
        }
    }

    /// Put the caret on one conflict after the other.
    pub(super) fn show_conflict(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_composing(cx) || self.conflicts.is_empty() {
            return;
        }
        let conflict = self.conflicts[self.next_conflict % self.conflicts.len()].clone();
        self.next_conflict = (self.next_conflict + 1) % self.conflicts.len();
        let Some(input) = self.ensure_slot(conflict.slot, cx) else {
            return;
        };
        window.focus(&input.focus_handle(cx), cx);
        input.update(cx, |field, cx| field.select_range(conflict.range, cx));
        cx.notify();
    }

    fn summary_banner(&self) -> Option<AnyElement> {
        let s = &self.document.summary;
        let mut preserved: Vec<&'static str> = Vec::new();
        if s.has_headers || s.has_footers {
            preserved.push(t("docs.docx.asset_headers_footers"));
        }
        if s.table_count > 0 {
            preserved.push(t("docs.docx.asset_tables"));
        }
        if s.has_media {
            preserved.push(t("docs.docx.asset_media"));
        }
        if s.has_embeddings {
            preserved.push(t("docs.docx.asset_embeddings"));
        }
        if s.has_comments {
            preserved.push(t("docs.docx.asset_comments"));
        }
        if s.has_footnotes {
            preserved.push(t("docs.docx.asset_footnotes"));
        }
        if preserved.is_empty() && s.protected_block_count == 0 {
            return None;
        }

        let mut parts = Vec::new();
        if !preserved.is_empty() {
            parts.push(tf(
                "docs.docx.preserved_assets",
                &[("items", &preserved.join("、"))],
            ));
        }
        if s.protected_block_count > 0 {
            parts.push(tf(
                "docs.docx.protected_count",
                &[("count", &s.protected_block_count.to_string())],
            ));
        }

        Some(
            div()
                .id("docx-protection-banner")
                .debug_selector(|| "docx-protection-banner".into())
                .role(Role::Status)
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(content(0.1))
                .bg(content(0.04))
                .text_size(px(11.))
                .line_height(px(16.))
                .text_color(content(0.65))
                .child(icon("check-circle", 13.).text_color(accent_color()))
                .child(div().flex_1().min_w_0().child(parts.join(" · ")))
                .into_any_element(),
        )
    }

    fn render_editable_slot(&self, slot: &DocxEditableSlot) -> AnyElement {
        let Some(input) = self.field(slot.id) else {
            return div().into_any_element();
        };
        let is_heading = slot.style.heading_level.is_some();
        let weight = if is_heading || slot.style.bold {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        };
        let mut row = div()
            .id(("docx-slot", slot.id))
            .debug_selector({
                let id = slot.id;
                move || format!("docx-slot-{id}")
            })
            .w_full()
            .min_w_0()
            .rounded_md()
            .px_2p5()
            .py_1p5()
            .font_weight(weight)
            .text_color(content(0.92))
            .hover(|s| s.bg(content(0.03)))
            .when(
                self.conflicts.iter().any(|found| found.slot == slot.id),
                |d| d.bg(rgb(0xfbbf24).opacity(0.10)),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_start()
                    .gap_2()
                    .when(slot.style.list_item, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .pt(px(2.))
                                .text_color(content(0.45))
                                .child("•"),
                        )
                    })
                    .child(div().flex_1().min_w_0().child(input.clone())),
            );
        if slot.style.mixed_runs {
            row = row.border_l_2().border_color(accent_color().opacity(0.35));
        }
        row.into_any_element()
    }

    fn render_protected_block(&self, block: &DocxProtectedBlock, ix: usize) -> AnyElement {
        let label = protection_label(&block.reason);
        let preview: SharedString = if block.preview_text.is_empty() {
            t("docs.docx.protected_preserved").into()
        } else {
            block.preview_text.clone().into()
        };
        div()
            .id(("docx-protected", ix))
            .debug_selector(move || format!("docx-protected-{ix}"))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(rgb(0xfbbf24).opacity(0.28))
            .bg(rgb(0xfbbf24).opacity(0.06))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(0xfbbf24))
                    .child(icon("square-lock", 12.))
                    .child(tf("docs.docx.protected_badge", &[("kind", label)])),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(content(0.65))
                    .child(preview),
            )
            .into_any_element()
    }

    fn render_table(
        &self,
        table: &DocxTable,
        table_ix: usize,
        protected_ix: &mut usize,
        cell_seq: &mut usize,
        only: Option<usize>,
    ) -> AnyElement {
        let mut rows = Vec::new();
        for (row_ix, row) in table
            .rows
            .iter()
            .enumerate()
            .skip(only.unwrap_or(0))
            .take(if only.is_some() { 1 } else { table.rows.len() })
        {
            let total_span: usize = row.cells.iter().map(|c| c.col_span.max(1)).sum();
            let mut cells = Vec::with_capacity(row.cells.len());
            for (cell_ix, cell) in row.cells.iter().enumerate() {
                let weight = cell.col_span.max(1) as f32 / total_span.max(1) as f32;
                let mut cell_items = Vec::with_capacity(cell.items.len());
                for item in &cell.items {
                    match item {
                        DocxCellItem::Editable(slot) => {
                            cell_items.push(self.render_editable_slot(slot));
                        }
                        DocxCellItem::Protected(block) => {
                            let ix = *protected_ix;
                            *protected_ix += 1;
                            cell_items.push(self.render_protected_block(block, ix));
                        }
                    }
                }
                let cell_id = *cell_seq;
                *cell_seq += 1;
                cells.push(
                    div()
                        .id(("docx-cell", cell_id))
                        .min_w_0()
                        .flex_grow(1.)
                        .flex_shrink(1.)
                        .flex_basis(gpui::relative(weight))
                        .p_1p5()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .when(cell_ix > 0, |d| d.border_l_1().border_color(stroke()))
                        .when(cell.v_merge_continue, |d| d.bg(content(0.02)))
                        .children(cell_items)
                        .into_any_element(),
                );
            }
            rows.push(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_stretch()
                    .when(row_ix > 0, |d| d.border_t_1().border_color(stroke()))
                    .children(cells)
                    .into_any_element(),
            );
        }

        div()
            .id(("docx-table", table_ix))
            .debug_selector(move || format!("docx-table-{table_ix}"))
            .w_full()
            .min_w_0()
            .rounded_md()
            .border_1()
            .border_color(stroke())
            .bg(content(0.02))
            .overflow_hidden()
            .flex()
            .flex_col()
            .children(rows)
            .into_any_element()
    }
}

impl DocxEditorView {
    fn render_row(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let outer = div().w_full().max_w(px(820.)).mx_auto().px_6().pb_2p5();
        if ix == 0 {
            return outer
                .pt_5()
                .children(self.summary_banner())
                .into_any_element();
        }
        let (block, row) = self.slots.rows[ix - 1];
        let doc = self.document.clone();
        let child = match &doc.blocks[block] {
            DocxBlock::Editable(slot) => {
                self.mount(slot, cx);
                self.render_editable_slot(slot)
            }
            DocxBlock::Protected(block) => self.render_protected_block(block, ix),
            DocxBlock::Table(table) => {
                for item in table.rows[row.unwrap()]
                    .cells
                    .iter()
                    .flat_map(|cell| &cell.items)
                {
                    if let DocxCellItem::Editable(slot) = item {
                        self.mount(slot, cx);
                    }
                }
                self.render_table(table, ix, &mut 0, &mut 0, row)
            }
        };
        outer.child(child).into_any_element()
    }
}

impl gpui::Render for DocxEditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self
            .retired
            .drain(..)
            .any(|handle| handle.is_focused(window))
        {
            if self.field(self.last_slot).is_none() {
                self.ensure_slot(self.last_slot, cx);
            }
            window.focus(&self.body_focus_handle(cx), cx);
        }
        if let Some(ix) = self
            .inputs
            .iter()
            .position(|input| input.focus_handle(cx).is_focused(window))
        {
            self.last_slot = ix;
        }
        if let Some(list) = self.slots.list.clone() {
            let seen = std::mem::take(&mut self.slots.seen);
            self.slots.active.retain(|&id, (input, _)| {
                if input.focus_handle(cx).is_focused(window) {
                    self.last_slot = id;
                }
                seen.contains(&id)
                    || id == self.last_slot
                    || input.read(cx).is_composing()
                    || input.read(cx).content.as_ref() != self.snapshots[id]
            });
            let view = cx.entity();
            return div()
                .id("docx-editor-scroll")
                .debug_selector(|| "docx-editor".into())
                .key_context("DocxEditor")
                .track_focus(&self.focus)
                .size_full()
                .min_h_0()
                .on_action(cx.listener(|this, _: &input::Undo, window, cx| this.undo(window, cx)))
                .on_action(cx.listener(|this, _: &input::Redo, window, cx| this.redo(window, cx)))
                .child(
                    gpui::list(list, move |ix, _, cx| {
                        view.update(cx, |v, cx| v.render_row(ix, cx))
                    })
                    .size_full(),
                );
        }
        let mut table_ix = 0usize;
        let mut protected_ix = 0usize;
        let mut cell_seq = 0usize;
        let blocks: Vec<AnyElement> = self
            .document
            .blocks
            .iter()
            .map(|block| match block {
                DocxBlock::Editable(slot) => self.render_editable_slot(slot),
                DocxBlock::Table(table) => {
                    let ix = table_ix;
                    table_ix += 1;
                    self.render_table(table, ix, &mut protected_ix, &mut cell_seq, None)
                }
                DocxBlock::Protected(protected) => {
                    let ix = protected_ix;
                    protected_ix += 1;
                    self.render_protected_block(protected, ix)
                }
            })
            .collect();

        div()
            .id("docx-editor-scroll")
            .debug_selector(|| "docx-editor".into())
            .key_context("DocxEditor")
            .track_focus(&self.focus)
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_action(cx.listener(|this, _: &input::Undo, window, cx| this.undo(window, cx)))
            .on_action(cx.listener(|this, _: &input::Redo, window, cx| this.redo(window, cx)))
            // The scroll handle needs a layout box for each block, not one
            // giant child. Restore the anchor in prepaint, not a frame later.
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .max_w(px(820.))
                    .mx_auto()
                    .px_6()
                    .pt_5()
                    .flex_shrink_0()
                    .children(self.summary_banner())
                    .when(blocks.is_empty(), |d| {
                        d.child(
                            div()
                                .py_8()
                                .text_size(px(13.))
                                .text_color(content(0.45))
                                .child(t("docs.docx.empty_document")),
                        )
                    }),
            )
            .children(blocks.into_iter().map(|block| {
                div()
                    .w_full()
                    .max_w(px(820.))
                    .mx_auto()
                    .flex_shrink_0()
                    .px_6()
                    .pb_2p5()
                    .child(block)
            }))
    }
}

#[cfg(test)]
#[gpui::test]
fn two_thousand_docx_slots_keep_only_viewport_inputs_and_retain_edits(
    cx: &mut gpui::TestAppContext,
) {
    use base64::Engine;
    // A stored ZIP containing a single editable paragraph with text "abc".
    let bytes = base64::engine::general_purpose::STANDARD.decode("UEsDBBQAAAAAAKmqIV5lV8dllQAAAJUAAAARAAAAd29yZC9kb2N1bWVudC54bWw8dzpkb2N1bWVudCB4bWxuczp3PSJodHRwOi8vc2NoZW1hcy5vcGVueG1sZm9ybWF0cy5vcmcvd29yZHByb2Nlc3NpbmdtbC8yMDA2L21haW4iPjx3OmJvZHk+PHc6cD48dzpyPjx3OnQ+YWJjPC93OnQ+PC93OnI+PC93OnA+PC93OmJvZHk+PC93OmRvY3VtZW50PlBLAQIUAxQAAAAAAKmqIV5lV8dllQAAAJUAAAARAAAAAAAAAAAAAACAAQAAAAB3b3JkL2RvY3VtZW50LnhtbFBLBQYAAAAAAQABAD8AAADEAAAAAAA=").unwrap();
    let mut doc = monocode_core::files::docx::parse_docx(bytes).unwrap();
    let template = doc.editable_slots()[0].clone();
    doc.blocks = (0..2000)
        .map(|id| {
            let mut slot = template.clone();
            slot.id = id;
            DocxBlock::Editable(slot)
        })
        .collect();
    doc.summary.editable_slot_count = 2000;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            cx.new(|cx| DocxEditorView::new(doc, cx))
        })
        .unwrap()
    });
    cx.refresh().unwrap();
    window
        .update(cx, |v, _, cx| {
            assert!(v.inputs.is_empty());
            assert!(v.slots.active.len() < 100);
            v.ensure_slot(1300, cx)
                .unwrap()
                .update(cx, |i, cx| i.set_text("日本語!".into(), cx));
        })
        .unwrap();
    for id in [100, 600, 1800] {
        window
            .update(cx, |v, _, cx| {
                v.ensure_slot(id, cx).unwrap();
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
    }
    window
        .update(cx, |v, w, cx| {
            assert!(v.slots.active.len() < 160);
            assert!(v.is_dirty(cx));
            assert_eq!(v.current_texts(cx)[1300], "日本語!");
            assert_eq!(v.char_count(cx), 6001);
            v.undo(w, cx);
            assert!(!v.is_dirty(cx));
            assert_eq!(v.current_texts(cx)[1300], "abc");
        })
        .unwrap();
}

fn font_size_for_slot(slot: &DocxEditableSlot) -> f32 {
    match slot.style.heading_level {
        Some(1) => 20.,
        Some(2) => 17.,
        Some(3) => 15.,
        _ if slot.in_table_cell => 13.,
        _ => 14.,
    }
}

fn protection_label(reason: &ProtectionReason) -> &'static str {
    match reason {
        ProtectionReason::EmbeddedObject => t("docs.docx.protected_embedded"),
        ProtectionReason::TrackedChanges => t("docs.docx.protected_tracked"),
        ProtectionReason::Field => t("docs.docx.protected_field"),
        ProtectionReason::Ruby => t("docs.docx.protected_ruby"),
        ProtectionReason::Equation => t("docs.docx.protected_equation"),
        ProtectionReason::Hyperlink => t("docs.docx.protected_hyperlink"),
        ProtectionReason::Comment => t("docs.docx.protected_comment"),
        ProtectionReason::Footnote => t("docs.docx.protected_footnote"),
        ProtectionReason::ContentControl => t("docs.docx.protected_control"),
        ProtectionReason::PageBreak => t("docs.docx.protected_page_break"),
        ProtectionReason::NestedTable => t("docs.docx.protected_nested_table"),
        ProtectionReason::UnsupportedElement(_) => t("docs.docx.protected_other"),
    }
}
