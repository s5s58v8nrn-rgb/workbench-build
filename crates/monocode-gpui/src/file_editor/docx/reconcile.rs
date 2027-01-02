//! Combine the editor's unsaved paragraphs with a version another program
//! wrote, off the UI thread up to the last step.
//!
//! Three versions take part: the last one both sides had on disk, the texts in
//! the editor, and the incoming file. The incoming file is always the document
//! that is kept, so its formatting, protected content and package parts survive;
//! only the text of paragraphs the user changed is carried over to it. That
//! needs certainty about *which* paragraph is which. A plausible display match
//! is NOT sufficient evidence to move a local edit to another slot.
//!
//! The evidence, strongest first: the paragraph's id, its text if no other has
//! the same, its cell in a table of the same shape, and its place and what it
//! kept of its text between paragraphs already known. One paragraph that became
//! several, or several that became one, are compared as one text. Whatever
//! cannot be combined is reported as a [`Conflict`], with the place and why.
use super::*;
use monocode_core::files::{
    docx::{SlotMode, clean_text, parse_docx},
    text_merge::{self, Clash, Merged, Rebase},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ops::Range,
    time::{Duration, Instant},
};

/// Below this, two paragraphs in the same place are different paragraphs.
const SAME_PARAGRAPH: f32 = 0.5;
/// Do not compare every pair of a larger rewritten region, only the paragraphs
/// the user edited, and no more than this many of them.
const MAX_COMPARED_PAIRS: usize = 400;
const MAX_COMPARED_EDITS: usize = 16;
/// A paragraph is a part of another if this much of it is there.
const PART_OF: f32 = 0.6;
/// The most paragraphs one is split into, or joined from.
const MAX_PARTS: usize = 8;
/// How long identifying the paragraphs, and merging one of them, may take on
/// the disk worker. Out of time a diff gets coarse and looks like a conflict.
const MATCH_TIME: Duration = Duration::from_secs(2);
const MERGE_TIME: Duration = Duration::from_secs(1);
const ALL_MERGES_TIME: Duration = Duration::from_secs(5);

/// Why an unsaved paragraph could not be combined with the version on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::file_editor) enum Reason {
    /// Both replaced the same text, differently.
    SameText,
    /// Both added text at one place, which leaves its order open.
    SamePlace,
    /// Text the user saved earlier, and is still editing, is gone.
    Reverted,
    /// No paragraph is certainly the edited one: deleted, rewritten, or one of
    /// several equal ones.
    Missing,
    /// The paragraph cannot be edited here any more.
    Protected,
    /// New lines mean paragraphs on one side and line breaks on the other.
    LineBreaks,
}

impl Reason {
    pub fn label(self) -> &'static str {
        match self {
            Self::SameText => "同一处文字，这里和磁盘上改成了不同内容",
            Self::SamePlace => "这里和磁盘上在同一位置加入了不同文字，无法判断先后",
            Self::Reverted => {
                "磁盘版去掉了你之前保存、现在仍在修改的文字，对方可能是按旧版本写入的"
            }
            Self::Missing => {
                "在磁盘版中找不到能确定对应的段落，可能已被删除、整段重写，或与其他段落内容相同"
            }
            Self::Protected => "磁盘版把这一段改成了此处不能编辑的内容，例如链接、批注或修订",
            Self::LineBreaks => "这里和磁盘上都改了这一段的换行方式",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::file_editor) struct Conflict {
    /// The editor slot, and the bytes of its text in question.
    pub slot: usize,
    pub range: Range<usize>,
    pub reason: Reason,
}

pub(in crate::file_editor) struct Alignment {
    /// The incoming version, laid out in the paragraphs the editor shows.
    incoming: DocxDocument,
    /// By editor slot: its slot in `incoming`, and whether an edit may follow.
    slots: Vec<Option<usize>>,
    trusted: Vec<bool>,
    /// The incoming paragraph writes a new line differently (`w:p`, `w:br`).
    reflowed: Vec<bool>,
    blocks: Vec<Option<usize>>,
    // Prepare both working copies on the disk worker, not in the paint loop.
    base: Arc<[String]>,
    merged: Vec<String>,
    /// The editor's texts this was prepared for, and the paragraphs both sides
    /// changed since. One typed in meanwhile is merged again on arrival.
    ours: Vec<String>,
    merges: HashMap<usize, Result<Merged, Clash>>,
    /// By editor slot: the slots whose texts, one per line, the incoming
    /// paragraph stands for, and the slot that does so for this one.
    sources: Vec<Range<usize>>,
    absorbed: Vec<Option<usize>>,
    /// The incoming text without something the user saved, next to the text
    /// with both.
    reverted: HashMap<usize, String>,
    /// Edited, but only found as something that cannot be edited.
    protected: HashSet<usize>,
}

/// Slots of the last common version in the incoming one.
struct Matches {
    slots: Vec<Option<usize>>,
    trusted: Vec<bool>,
    used: Vec<bool>,
    /// A paragraph that is several now; its slot is the first of them.
    splits: HashMap<usize, Range<usize>>,
    joins: Vec<Join>,
}

/// Several paragraphs that are one now, which `lead` is matched with.
struct Join {
    old: Range<usize>,
    lead: usize,
}

/// What the editor did with the paragraphs of the last common version.
struct Fields {
    edited: Vec<bool>,
    /// The only paragraph of its text field.
    alone: Vec<bool>,
}

impl Matches {
    fn new(old: usize, new: usize) -> Self {
        Self {
            slots: vec![None; old],
            trusted: vec![false; old],
            used: vec![false; new],
            splits: HashMap::new(),
            joins: Vec::new(),
        }
    }

    fn known(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    fn claim(&mut self, i: usize, j: usize, trusted: bool) {
        self.slots[i] = Some(j);
        self.trusted[i] = trusted;
        self.used[j] = true;
    }
}

fn unique<T: Eq + std::hash::Hash>(keys: impl Iterator<Item = T>) -> HashMap<T, Option<usize>> {
    let mut result = HashMap::new();
    for (i, key) in keys.enumerate() {
        result
            .entry(key)
            .and_modify(|v| *v = None)
            .or_insert(Some(i));
    }
    result
}

// A producer without paraId may insert a paragraph directly next to a
// rewritten one. A positional zip would attach the cursor to the insertion.
// Use this only for display, never as authority to move a draft.
fn shared_edges(left: &str, right: &str) -> usize {
    let prefix = left
        .chars()
        .zip(right.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    prefix
        + left[prefix..]
            .chars()
            .rev()
            .zip(right[prefix..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>()
}

/// Which paragraphs on disk each editor slot stands for: a paragraph with new
/// lines was saved as several. `None` if the file is not what the editor saved.
fn disk_paragraphs(disk: &[String], shown: &[String]) -> Option<Vec<Range<usize>>> {
    let mut at = 0;
    let mut ranges = Vec::with_capacity(shown.len());
    for text in shown {
        let start = at;
        // The save left out what the file cannot hold.
        let text = clean_text(text);
        let mut rest: &str = &text;
        loop {
            rest = rest.strip_prefix(&*clean_text(disk.get(at)?))?;
            at += 1;
            if rest.is_empty() {
                break;
            }
            rest = rest.strip_prefix('\n')?;
        }
        ranges.push(start..at);
    }
    (at == disk.len()).then_some(ranges)
}

/// By table: which items of each cell are editable, and their slots in order.
type TableShape = Vec<Vec<Vec<bool>>>;
fn tables(doc: &DocxDocument) -> Vec<(TableShape, Vec<usize>)> {
    doc.blocks
        .iter()
        .filter_map(|block| match block {
            DocxBlock::Table(table) => Some(table),
            _ => None,
        })
        .map(|table| {
            let mut slots = Vec::new();
            let shape = table
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| {
                            cell.items
                                .iter()
                                .map(|item| match item {
                                    DocxCellItem::Editable(slot) => {
                                        slots.push(slot.id);
                                        true
                                    }
                                    DocxCellItem::Protected(_) => false,
                                })
                                .collect()
                        })
                        .collect()
                })
                .collect();
            (shape, slots)
        })
        .collect()
}

/// The longest run of pairs in the same order on both sides. A moved paragraph
/// is still itself, but says nothing about the ones around it.
fn in_order(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut tails: Vec<usize> = Vec::new();
    let mut previous = vec![None; pairs.len()];
    for (at, &(_, j)) in pairs.iter().enumerate() {
        let length = tails.partition_point(|&tail| pairs[tail].1 < j);
        previous[at] = length.checked_sub(1).map(|before| tails[before]);
        if length == tails.len() {
            tails.push(at);
        } else {
            tails[length] = at;
        }
    }
    let mut run = Vec::with_capacity(tails.len());
    let mut next = tails.last().copied();
    while let Some(at) = next {
        run.push(pairs[at]);
        next = previous[at];
    }
    run.reverse();
    run
}

fn block_slots(doc: &DocxDocument) -> Vec<usize> {
    let mut result = Vec::with_capacity(doc.summary.editable_slot_count);
    for (i, block) in doc.blocks.iter().enumerate() {
        match block {
            DocxBlock::Editable(_) => result.push(i),
            DocxBlock::Table(table) => {
                for item in table
                    .rows
                    .iter()
                    .flat_map(|r| &r.cells)
                    .flat_map(|c| &c.items)
                {
                    if matches!(item, DocxCellItem::Editable(_)) {
                        result.push(i);
                    }
                }
            }
            DocxBlock::Protected(_) => {}
        }
    }
    result
}

fn nearest(mapping: &[Option<usize>], i: usize, len: usize) -> usize {
    // On deletion prefer the following paragraph at equal distance.
    let i = i.min(mapping.len().saturating_sub(1));
    (0..mapping.len())
        .find_map(|d| {
            mapping
                .get(i + d)
                .copied()
                .flatten()
                .or_else(|| i.checked_sub(d).and_then(|j| mapping[j]))
        })
        .unwrap_or_else(|| i.min(len.saturating_sub(1)))
}

/// Pair the paragraphs of two versions of the file. Returns whether the body
/// is byte for byte the same.
fn match_slots(
    common: &DocxDocument,
    texts: &[String],
    incoming: &DocxDocument,
    fields: &Fields,
    deadline: Option<Instant>,
) -> (Matches, bool) {
    let a = common.editable_slots();
    let b = incoming.editable_slots();
    let old_keys: Vec<_> = a
        .iter()
        .zip(texts)
        .map(|(s, t)| (s.in_table_cell, t.as_str()))
        .collect();
    let new_keys: Vec<_> = b
        .iter()
        .map(|s| (s.in_table_cell, s.original_text.as_str()))
        .collect();
    if old_keys == new_keys && common.same_body_xml(incoming) {
        // Layout identity is certain even for identical empty paragraphs.
        // Still adopt the new ZIP so a later save preserves external parts.
        let mut found = Matches::new(a.len(), b.len());
        for i in 0..a.len() {
            found.claim(i, i, true);
        }
        return (found, true);
    }
    let mut found = Matches::new(a.len(), b.len());
    let mut old_ids: Vec<_> = a.iter().map(|s| s.paragraph_id()).collect();
    let mut new_ids: Vec<_> = b.iter().map(|s| s.paragraph_id()).collect();
    // A producer that numbers its paragraphs afresh gives a paragraph the id
    // another one had. A text that is nowhere else and now has a different id,
    // while its own went to another text, gives that away.
    let old_texts = unique(old_keys.iter().copied());
    let new_texts = unique(new_keys.iter().copied());
    let renumbered = {
        let before = unique(old_ids.iter().copied());
        let after = unique(new_ids.iter().copied());
        old_ids.iter().enumerate().any(|(i, id)| {
            let key = &old_keys[i];
            id.is_some()
                && !key.1.is_empty()
                && before[id] == Some(i)
                && old_texts[key] == Some(i)
                && match (after.get(id), new_texts.get(key)) {
                    (Some(&Some(by_id)), Some(&Some(by_text))) => by_id != by_text,
                    _ => false,
                }
        })
    };
    if renumbered {
        old_ids.fill(None);
        new_ids.fill(None);
    }
    let before = unique(old_ids.iter().copied());
    let after = unique(new_ids.iter().copied());
    // Different ids mean different paragraphs only while one of them is known
    // to the other version. Some producers renumber the whole file.
    let compatible = |i: usize, j: usize| {
        a[i].in_table_cell == b[j].in_table_cell
            && !matches!((old_ids[i], new_ids[j]), (Some(x), Some(y))
                if x != y && (after.contains_key(&Some(x)) || before.contains_key(&Some(y))))
    };
    for (i, id) in old_ids.iter().enumerate() {
        if id.is_some()
            && before[id] == Some(i)
            && let Some(&Some(j)) = after.get(id)
            && compatible(i, j)
        {
            found.claim(i, j, true);
        }
    }
    // Patience represents a move as deletion + insertion. Preserve the
    // identity of a unique unchanged paragraph even across that boundary.
    for (i, key) in old_keys.iter().enumerate() {
        if found.slots[i].is_none()
            && old_texts[key] == Some(i)
            && let Some(&Some(j)) = new_texts.get(key)
            && !found.used[j]
            && compatible(i, j)
        {
            found.claim(i, j, true);
        }
    }
    // Forms are mostly blank or repeated cells. Their place in a table of the
    // same shape identifies them, unless something known has moved in it.
    let (old_tables, new_tables) = (tables(common), tables(incoming));
    if old_tables.len() == new_tables.len() {
        for ((old_shape, old_cells), (new_shape, new_cells)) in old_tables.iter().zip(&new_tables) {
            if old_shape != new_shape {
                continue;
            }
            let cells = || old_cells.iter().copied().zip(new_cells.iter().copied());
            let undisturbed =
                cells().all(|(i, j)| found.slots[i].map_or(!found.used[j], |known| known == j));
            let filled = cells().filter(|&(i, _)| !texts[i].is_empty()).count();
            let kept = cells()
                .filter(|&(i, j)| !texts[i].is_empty() && old_keys[i] == new_keys[j])
                .count();
            if undisturbed && kept * 2 >= filled {
                for (i, j) in cells() {
                    found.claim(i, j, true);
                }
            }
        }
    }
    // Each paragraph found this way is a neighbour that places others.
    loop {
        let known = found.known();
        match_gaps(
            &mut found,
            &old_keys,
            &new_keys,
            &compatible,
            fields,
            deadline,
        );
        if found.known() == known {
            break;
        }
    }
    let keys = Keys {
        old: &old_keys,
        new: &new_keys,
        fields,
        deadline,
    };
    for i in 0..a.len() {
        keys.regroup(&mut found, i, common, incoming);
    }
    match_for_display(&mut found, &old_keys, &new_keys, &compatible);
    (found, false)
}

/// Identify paragraphs between known neighbours: repeated and blank ones by
/// their place, rewritten ones by the text they kept.
fn match_gaps(
    found: &mut Matches,
    old_keys: &[(bool, &str)],
    new_keys: &[(bool, &str)],
    compatible: &impl Fn(usize, usize) -> bool,
    fields: &Fields,
    deadline: Option<Instant>,
) {
    let known: Vec<_> = found
        .slots
        .iter()
        .enumerate()
        .filter_map(|(i, j)| j.map(|j| (i, j)))
        .collect();
    let mut start = (0, 0);
    for end in in_order(&known)
        .into_iter()
        .chain([(old_keys.len(), new_keys.len())])
    {
        let old: Vec<_> = (start.0..end.0)
            .filter(|&i| found.slots[i].is_none())
            .collect();
        let new: Vec<_> = (start.1..end.1).filter(|&j| !found.used[j]).collect();
        start = (end.0 + 1, end.1 + 1);
        if old.is_empty() || new.is_empty() {
            continue;
        }
        // If one of several equal paragraphs is gone, nothing tells which.
        let mut surplus: HashMap<(bool, &str), isize> = HashMap::new();
        for &j in &new {
            *surplus.entry(new_keys[j]).or_default() += 1;
        }
        for &i in &old {
            *surplus.entry(old_keys[i]).or_default() -= 1;
        }
        let parallel = old.len() == new.len();
        let same = |i: usize, j: usize| {
            old_keys[i] == new_keys[j]
                && compatible(i, j)
                && (parallel || surplus[&old_keys[i]] >= 0)
        };
        let limit = old.len().min(new.len());
        let head = (0..limit)
            .take_while(|&k| same(old[k], new[k]))
            .inspect(|&k| found.claim(old[k], new[k], true))
            .count();
        (1..=limit - head)
            .map(|k| (old[old.len() - k], new[new.len() - k]))
            .take_while(|&(i, j)| same(i, j))
            .for_each(|(i, j)| found.claim(i, j, true));
        if parallel {
            for (&i, &j) in old.iter().zip(&new) {
                if found.slots[i].is_none() && same(i, j) {
                    found.claim(i, j, true);
                }
            }
        }
        let old: Vec<_> = old
            .into_iter()
            .filter(|&i| found.slots[i].is_none())
            .collect();
        let new: Vec<_> = new.into_iter().filter(|&j| !found.used[j]).collect();
        let Some(&first) = old.first() else { continue };
        // Nothing but equal paragraphs, and as many as before: in order.
        let equal: Vec<_> = new
            .iter()
            .copied()
            .filter(|&j| new_keys[j] == old_keys[first])
            .collect();
        if equal.len() == old.len()
            && old.iter().all(|&i| old_keys[i] == old_keys[first])
            && old.iter().zip(&equal).all(|(&i, &j)| compatible(i, j))
        {
            for (&i, &j) in old.iter().zip(&equal) {
                found.claim(i, j, true);
            }
            continue;
        }
        let compared: Vec<usize> = if old.len() * new.len() <= MAX_COMPARED_PAIRS {
            (0..old.len()).collect()
        } else {
            (0..old.len())
                .filter(|&x| fields.edited[old[x]] && !old_keys[old[x]].1.is_empty())
                .take(MAX_COMPARED_EDITS)
                .collect()
        };
        let alone = old.len() == 1 && new.len() == 1;
        let mut known: HashMap<(usize, usize), f32> = HashMap::new();
        let mut score = |x: usize, y: usize| {
            *known.entry((x, y)).or_insert_with(|| {
                if !compatible(old[x], new[y]) {
                    return 0.;
                }
                let (both, shorter) =
                    text_merge::similarity(old_keys[old[x]].1, new_keys[new[y]].1, deadline);
                if alone { shorter } else { both }
            })
        };
        let mut pairs = Vec::new();
        for x in compared {
            let Some((y, best)) = (0..new.len())
                .map(|y| (y, score(x, y)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
            else {
                continue;
            };
            if best < SAME_PARAGRAPH {
                continue;
            }
            // Clearly the best partner for each other, not just a good one.
            let rival = (0..new.len())
                .filter(|&other| other != y)
                .map(|other| (x, other))
                .chain(
                    (0..old.len())
                        .filter(|&other| other != x)
                        .map(|other| (other, y)),
                )
                .map(|(x, y)| score(x, y))
                .fold(0., f32::max);
            if best > rival + 0.1 {
                pairs.push((old[x], new[y]));
            }
        }
        // Out of time, a rival may only look worse.
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            continue;
        }
        for (i, j) in pairs {
            found.claim(i, j, true);
        }
    }
}

/// The paragraphs of both versions, as `(in a table, text)`.
struct Keys<'a> {
    old: &'a [(bool, &'a str)],
    new: &'a [(bool, &'a str)],
    fields: &'a Fields,
    deadline: Option<Instant>,
}

impl Keys<'_> {
    /// Find an edited paragraph that was split, or joined with others, since a
    /// single counterpart would show the rest of it as deleted.
    fn regroup(
        &self,
        found: &mut Matches,
        i: usize,
        common: &DocxDocument,
        incoming: &DocxDocument,
    ) {
        let text = self.old[i].1;
        if !self.fields.edited[i]
            || !self.fields.alone[i]
            || text.trim().is_empty()
            || found.joins.iter().any(|join| join.old.contains(&i))
            || found.slots[i].is_some_and(|j| self.new[j].1 == text)
        {
            return;
        }
        let split = self.split(found, i, incoming);
        let join = match split {
            Some(_) => None,
            None => self.join(found, i, common),
        };
        // Out of time nothing here was really compared.
        if self.deadline.is_some_and(|at| Instant::now() >= at) {
            return;
        }
        if let Some(parts) = split {
            found.used[parts.clone()].fill(true);
            found.claim(i, parts.start, true);
            found.splits.insert(i, parts);
        } else if let Some((old, j)) = join {
            for member in old.clone() {
                found.slots[member] = None;
                found.trusted[member] = false;
            }
            found.claim(i, j, true);
            found.joins.push(Join { old, lead: i });
        }
    }

    /// Whether `texts` are `whole` in pieces, better than any one of them is.
    fn together(&self, texts: &[(bool, &str)], whole: &str) -> bool {
        let all: String = texts.iter().map(|(_, text)| *text).collect();
        let (both, _) = text_merge::similarity(&all, whole, self.deadline);
        texts.len() > 1
            && both >= SAME_PARAGRAPH
            && texts
                .iter()
                .all(|(_, text)| text_merge::similarity(text, whole, self.deadline).0 < both)
    }

    fn split(&self, found: &Matches, i: usize, incoming: &DocxDocument) -> Option<Range<usize>> {
        let (cell, whole) = self.old[i];
        let own = found.slots[i];
        let from = (0..i)
            .rev()
            .find_map(|i| found.slots[i])
            .map_or(0, |j| j + 1);
        let to = (i + 1..self.old.len())
            .find_map(|i| found.slots[i])
            .unwrap_or(self.new.len());
        if from >= to || to - from > MAX_COMPARED_PAIRS {
            return None;
        }
        let blank = |j: usize| self.new[j].1.trim().is_empty();
        let part: Vec<bool> = (from..to)
            .map(|j| {
                (!found.used[j] || own == Some(j))
                    && self.new[j].0 == cell
                    && (blank(j)
                        || text_merge::contained(self.new[j].1, whole, self.deadline) >= PART_OF)
            })
            .collect();
        let mut at = from;
        while at < to {
            let mut end = (at..to).find(|j| !part[j - from]).unwrap_or(to);
            let next = end + 1;
            while at < end && blank(at) {
                at += 1;
            }
            while at < end && blank(end - 1) {
                end -= 1;
            }
            let parts = at..end;
            if (2..=MAX_PARTS).contains(&parts.len())
                && own.is_none_or(|j| parts.contains(&j))
                && self.together(&self.new[parts.clone()], whole)
                && incoming.can_join(&parts)
            {
                return Some(parts);
            }
            at = next;
        }
        None
    }

    fn join(
        &self,
        found: &Matches,
        i: usize,
        common: &DocxDocument,
    ) -> Option<(Range<usize>, usize)> {
        let before = (0..i).rev().find_map(|i| found.slots[i]);
        let after = (i + 1..self.old.len()).find_map(|i| found.slots[i]);
        let candidates: Vec<usize> = match found.slots[i] {
            Some(own) => vec![own],
            None => before
                .into_iter()
                .chain(after)
                .chain(
                    (before.map_or(0, |j| j + 1)..after.unwrap_or(self.new.len()))
                        .filter(|&j| !found.used[j]),
                )
                .take(MAX_COMPARED_EDITS)
                .collect(),
        };
        let blank = |member: usize| self.old[member].1.trim().is_empty();
        candidates.into_iter().find_map(|j| {
            let whole = self.new[j].1;
            let member = |member: usize| {
                self.fields.alone[member]
                    && self.old[member].0 == self.new[j].0
                    && found.slots[member].is_none_or(|slot| slot == j)
                    && !found.splits.contains_key(&member)
                    && !found.joins.iter().any(|join| join.old.contains(&member))
                    && (blank(member)
                        || text_merge::contained(self.old[member].1, whole, self.deadline)
                            >= PART_OF)
            };
            if !member(i) {
                return None;
            }
            let mut old = i..i + 1;
            while old.start > 0 && i - old.start < MAX_PARTS && member(old.start - 1) {
                old.start -= 1;
            }
            while old.end < self.old.len() && old.end - i < MAX_PARTS && member(old.end) {
                old.end += 1;
            }
            while blank(old.start) {
                old.start += 1;
            }
            while blank(old.end - 1) {
                old.end -= 1;
            }
            (self.together(&self.old[old.clone()], whole) && common.can_join(&old))
                .then_some((old, j))
        })
    }
}

/// The texts of several fields as one, a line each, as a file would have them.
fn lines_of<'a>(mut texts: impl ExactSizeIterator<Item = &'a str>) -> Cow<'a, str> {
    if texts.len() == 1 {
        return clean_text(texts.next().unwrap_or_default());
    }
    Cow::Owned(texts.map(clean_text).collect::<Vec<_>>().join("\n"))
}

fn joined<'a>(texts: &'a [String], fields: &Range<usize>) -> Cow<'a, str> {
    lines_of(texts[fields.clone()].iter().map(String::as_str))
}

/// Another program may write a version it made from an older one than the user
/// saved, which silently takes the saved text back out. Then the older text is
/// the one both sides share, and this is the text with both changes. A program
/// that knew of the text and removed it looks just the same.
fn with_saved_text(
    before: &[String],
    saved: &str,
    theirs: &str,
    deadline: Option<Instant>,
) -> Option<String> {
    let from_saved = text_merge::edit_cost(saved, theirs, deadline);
    before.iter().find_map(|before| {
        let before = clean_text(before);
        // Only treat `theirs` as built from `before` when it is genuinely
        // closer to `before` than to the saved revision; otherwise a normal
        // edit adjacent to what we saved would look like a revert.
        if text_merge::edit_cost(&before, theirs, deadline) >= from_saved {
            return None;
        }
        let both = text_merge::merge(&before, saved, theirs, deadline).ok()?;
        (both.text != theirs).then_some(both.text)
    })
}

/// Keep the remaining fields, carets and scroll position near where they were.
/// Nothing here is evidence enough to carry an edit over.
fn match_for_display(
    found: &mut Matches,
    old_keys: &[(bool, &str)],
    new_keys: &[(bool, &str)],
    compatible: &impl Fn(usize, usize) -> bool,
) {
    if !found.slots.contains(&None) || !found.used.contains(&false) {
        return;
    }
    let ops = similar::capture_diff_slices_deadline(
        similar::Algorithm::Patience,
        old_keys,
        new_keys,
        Some(Instant::now() + Duration::from_millis(80)),
    );
    // Claim exact runs first, including duplicate text for display. This
    // also removes already matched moves from the replacement candidates.
    for op in ops.iter().filter(|op| op.tag() == similar::DiffTag::Equal) {
        for (i, j) in op.old_range().zip(op.new_range()) {
            if found.slots[i].is_none() && !found.used[j] {
                found.claim(i, j, false);
            }
        }
    }
    let missing: Vec<_> = (0..old_keys.len())
        .filter(|&i| found.slots[i].is_none())
        .collect();
    let added: Vec<_> = (0..new_keys.len()).filter(|&j| !found.used[j]).collect();
    if (missing.len() == 1 && added.len() > 1) || (added.len() == 1 && missing.len() > 1) {
        let best = missing
            .iter()
            .flat_map(|&i| added.iter().map(move |&j| (i, j)))
            .filter(|&(i, j)| compatible(i, j))
            .map(|(i, j)| (shared_edges(old_keys[i].1, new_keys[j].1), i, j))
            .max();
        if let Some((score, i, j)) = best
            && score > 0
        {
            found.claim(i, j, false);
        }
    }
    for op in ops
        .iter()
        .filter(|op| op.tag() == similar::DiffTag::Replace)
    {
        for (i, j) in op.old_range().zip(op.new_range()) {
            if found.slots[i].is_none() && !found.used[j] && old_keys[i].0 == new_keys[j].0 {
                found.claim(i, j, false);
            }
        }
    }
}

impl Alignment {
    /// `old` and `base` are the document and texts last read or saved, `ours`
    /// what the editor shows now.
    #[cfg(test)]
    pub(in crate::file_editor) fn new(
        old: &DocxDocument,
        base: &[String],
        ours: Vec<String>,
        incoming: DocxDocument,
    ) -> Self {
        Self::prepare(old, base, &[], ours, incoming)
    }

    /// `saved_from` has, by slot, the texts that saves from here replaced.
    pub(in crate::file_editor) fn prepare(
        old: &DocxDocument,
        base: &[String],
        saved_from: &[Vec<String>],
        ours: Vec<String>,
        mut incoming: DocxDocument,
    ) -> Self {
        let deadline = Some(Instant::now() + MATCH_TIME);
        // After a save, `old` is still the document as it was opened. Compare
        // with the file that save produced, paragraph by paragraph.
        let disk = parse_docx(old.disk.clone()).ok().and_then(|doc| {
            let texts = doc.original_slot_texts();
            disk_paragraphs(&texts, base).map(|ranges| (doc, texts, ranges))
        });
        let fields = |paragraphs: &[Range<usize>]| {
            let mut fields = Fields {
                edited: Vec::new(),
                alone: Vec::new(),
            };
            for (i, range) in paragraphs.iter().enumerate() {
                for _ in range.clone() {
                    fields.edited.push(ours[i] != base[i]);
                    fields.alone.push(range.len() == 1);
                }
            }
            fields
        };
        let (matches, identical, paragraphs): (_, _, Vec<Range<usize>>) = match disk {
            Some((doc, texts, ranges)) => {
                let fields = fields(&ranges);
                let (matches, identical) = match_slots(&doc, &texts, &incoming, &fields, deadline);
                (matches, identical, ranges)
            }
            None => {
                let one_to_one: Vec<_> = (0..base.len()).map(|i| i..i + 1).collect();
                let fields = fields(&one_to_one);
                let (matches, identical) = match_slots(old, base, &incoming, &fields, deadline);
                (matches, identical, one_to_one)
            }
        };

        let mut sources: Vec<_> = (0..base.len()).map(|i| i..i + 1).collect();
        let mut absorbed = vec![None; base.len()];
        for join in &matches.joins {
            // Every paragraph of it is a field of its own.
            let field = |p: usize| paragraphs.partition_point(|range| range.end <= p);
            let lead = field(join.lead);
            sources[lead] = field(join.old.start)..field(join.old.end - 1) + 1;
            for i in sources[lead].clone().filter(|&i| i != lead) {
                absorbed[i] = Some(lead);
            }
        }

        // Keep several paragraphs typed into one field in that field.
        let mut trusted = Vec::with_capacity(base.len());
        let targets: Vec<Option<Range<usize>>> = paragraphs
            .iter()
            .enumerate()
            .map(|(field, slots)| {
                let found: Vec<usize> = slots
                    .clone()
                    .filter(|_| absorbed[field].is_none())
                    .filter_map(|i| {
                        let first = matches.slots[i]?;
                        Some(matches.splits.get(&i).cloned().unwrap_or(first..first + 1))
                    })
                    .flatten()
                    .collect();
                let (Some(&first), Some(&last)) = (found.first(), found.last()) else {
                    trusted.push(false);
                    return None;
                };
                let whole = found.windows(2).all(|pair| pair[0] < pair[1])
                    && (first..last + 1).all(|j| found.contains(&j) || !matches.used[j])
                    && (first == last || incoming.can_join(&(first..last + 1)));
                trusted.push(
                    whole
                        && slots
                            .clone()
                            .all(|i| matches.slots[i].is_none() || matches.trusted[i]),
                );
                Some(first..if whole { last + 1 } else { first + 1 })
            })
            .collect();
        let together: Vec<_> = targets
            .iter()
            .flatten()
            .filter(|range| range.len() > 1)
            .cloned()
            .collect();
        let ids = incoming.join_paragraphs(&together);
        let slots: Vec<_> = targets
            .iter()
            .map(|range| range.as_ref().map(|range| ids[range.start]))
            .collect();

        let blocks = if identical && old.blocks.len() == incoming.blocks.len() {
            (0..old.blocks.len()).map(Some).collect()
        } else {
            let mut blocks = vec![None; old.blocks.len()];
            let old_blocks = block_slots(old);
            let new_blocks = block_slots(&incoming);
            for (i, j) in slots.iter().enumerate() {
                if let Some(j) = j {
                    blocks[old_blocks[i]] = Some(new_blocks[*j]);
                }
            }
            blocks
        };

        let theirs = incoming.original_slot_texts();
        let (old_slots, new_slots) = (old.editable_slots(), incoming.editable_slots());
        let reflowed = slots
            .iter()
            .enumerate()
            .map(|(i, j)| {
                let mode = match sources[i].len() {
                    1 => &old_slots[i].mode,
                    _ => &SlotMode::Paragraphs,
                };
                j.is_some_and(|j| *mode != new_slots[j].mode)
            })
            .collect();
        // Do not let a long document use up what the few edited paragraphs need.
        let end = Instant::now() + ALL_MERGES_TIME;
        let time = || Some(end.min(Instant::now() + MERGE_TIME));
        let mut merges = HashMap::new();
        let mut reverted = HashMap::new();
        for (i, j) in slots.iter().enumerate() {
            let Some(j) = j.filter(|_| trusted[i]) else {
                continue;
            };
            let theirs: &str = &clean_text(&theirs[j]);
            let (original, local) = (joined(base, &sources[i]), joined(&ours, &sources[i]));
            if original == theirs {
                continue;
            }
            if sources[i].len() == 1
                && let Some(before) = saved_from.get(i)
                && let Some(both) = with_saved_text(before, &original, theirs, time())
            {
                reverted.insert(i, both);
            }
            if local != original && local != theirs {
                merges.insert(i, text_merge::merge(&original, &local, theirs, time()));
            }
        }
        let previews: Vec<&str> = incoming
            .blocks
            .iter()
            .flat_map(|block| match block {
                DocxBlock::Protected(block) => vec![block.preview_text.as_str()],
                DocxBlock::Table(table) => table
                    .rows
                    .iter()
                    .flat_map(|row| &row.cells)
                    .flat_map(|cell| &cell.items)
                    .filter_map(|item| match item {
                        DocxCellItem::Protected(block) => Some(block.preview_text.as_str()),
                        DocxCellItem::Editable(_) => None,
                    })
                    .collect(),
                DocxBlock::Editable(_) => Vec::new(),
            })
            .collect();
        let protected = (0..base.len())
            .filter(|&i| ours[i] != base[i] && absorbed[i].is_none() && !trusted[i])
            .filter(|&i| {
                let time = time();
                previews
                    .iter()
                    .any(|text| text_merge::contained(&base[i], text, time) >= PART_OF)
            })
            .collect();
        Self {
            slots,
            trusted,
            reflowed,
            blocks,
            base: theirs.clone().into(),
            merged: theirs,
            ours,
            merges,
            sources,
            absorbed,
            reverted,
            protected,
            incoming,
        }
    }
}

/// Undo must take back the user's own edit, not the external one around it: put
/// the external change into every remembered text. The first text of a
/// paragraph where that is impossible ends its history.
fn rebase_history(
    stack: &mut Vec<UndoEntry>,
    mut rebase: impl FnMut(usize, &str) -> Option<(usize, String)>,
) {
    let mut ended = HashSet::new();
    let mut kept = Vec::with_capacity(stack.len());
    // From the next step to the most distant one.
    for entry in stack.drain(..).rev() {
        let i = entry.slot_id;
        if ended.contains(&i) {
            continue;
        }
        match (rebase(i, &entry.before), rebase(i, &entry.after)) {
            (Some((slot_id, before)), Some((_, after))) => {
                if before != after {
                    kept.push(UndoEntry {
                        slot_id,
                        before,
                        after,
                    });
                }
            }
            _ => {
                ended.insert(i);
            }
        }
    }
    kept.reverse();
    *stack = kept;
}

impl DocxEditorView {
    // The active input may have changed since the disk worker took `ours`,
    // even before its Changed subscription has run. Hidden slots have no
    // editor, so their committed snapshot is the authoritative local text.
    fn slot_text<'a>(&'a self, id: usize, cx: &'a App) -> &'a str {
        match self.field(id) {
            Some(input) => input.read(cx).content.as_ref(),
            None => &self.snapshots[id],
        }
    }

    /// Validate the whole transaction against live inputs *after* the read.
    /// No mutation at all on conflict; the disk and the draft remain independent.
    pub(in crate::file_editor) fn reconcile(
        &mut self,
        plan: Alignment,
        discard: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Alignment {
            incoming: doc,
            slots,
            trusted,
            reflowed,
            blocks,
            base,
            mut merged,
            ours,
            merges,
            sources,
            absorbed,
            reverted,
            protected,
        } = plan;
        let deadline = Some(Instant::now() + Duration::from_millis(250));
        let lines = |text: &str| text.matches('\n').count();
        // The incoming texts, to compare with those of the editor.
        let theirs: Vec<String> = base
            .iter()
            .map(|text| clean_text(text).into_owned())
            .collect();
        let mut reuse = vec![None; base.len()];
        let mut selections: HashMap<usize, Range<usize>> = HashMap::new();
        let mut conflicts = Vec::new();
        let app: &App = cx;
        for (i, fields) in sources.iter().enumerate() {
            if absorbed[i].is_some() {
                continue;
            }
            let local = lines_of(fields.clone().map(|id| self.slot_text(id, app)));
            let original = joined(&self.original_texts, fields);
            let dirty = !discard && local != original;
            // Where the lead's own text starts in the lines of all of them.
            let offset: usize = (fields.start..i)
                .map(|id| clean_text(self.slot_text(id, app)).len() + 1)
                .sum();
            let mut conflict = |reason, range: Range<usize>| {
                conflicts.push(Conflict {
                    slot: i,
                    range: range.start.saturating_sub(offset)..range.end.saturating_sub(offset),
                    reason,
                });
            };
            let lost = if protected.contains(&i) {
                Reason::Protected
            } else {
                Reason::Missing
            };
            let Some(j) = slots[i] else {
                if dirty {
                    conflict(lost, 0..0);
                }
                continue;
            };
            reuse[j] = Some(i);
            // Text both sides wrote is in the file already, wherever it came from.
            if !dirty || local == theirs[j] {
                continue;
            }
            if !trusted[i] {
                conflict(lost, 0..0);
                continue;
            }
            if reflowed[i] && lines(&local) != lines(&original) {
                conflict(Reason::LineBreaks, 0..0);
                continue;
            }
            if original == theirs[j] {
                merged[j] = local.into_owned();
                continue;
            }
            // Merged as usual, the rest of what the user is writing would stay
            // without the part that was saved.
            if reverted.contains_key(&i) {
                conflict(Reason::Reverted, 0..0);
                continue;
            }
            let prepared = merges
                .get(&i)
                .filter(|_| joined(&ours, fields) == local)
                .cloned();
            match prepared
                .unwrap_or_else(|| text_merge::merge(&original, &local, &theirs[j], deadline))
            {
                Ok(result) => {
                    if let Some(input) = self.field(i) {
                        let input = input.read(app);
                        let caret = input.selection_range();
                        let at = |byte: usize| offset + clean_text(&input.content[..byte]).len();
                        let caret = at(caret.start)..at(caret.end);
                        selections.insert(j, result.selection(&caret));
                    }
                    merged[j] = result.text;
                }
                Err(clash) => {
                    let reason = if clash.insertions {
                        Reason::SamePlace
                    } else {
                        Reason::SameText
                    };
                    conflict(reason, clash.ours);
                }
            }
        }
        if !conflicts.is_empty() {
            if self.conflicts != conflicts {
                self.conflicts = conflicts;
                self.next_conflict = 0;
                cx.notify();
            }
            return false;
        }
        self.conflicts.clear();
        // The version on disk is taken as it is where the user has nothing
        // unsaved, but a saved text it lacks stays one undo away.
        let mut restorable: Vec<UndoEntry> = reverted
            .into_iter()
            .filter(|_| !discard)
            .filter_map(|(i, before)| {
                let j = slots[i]?;
                (merged[j] == base[j]).then(|| UndoEntry {
                    slot_id: j,
                    before,
                    after: base[j].clone(),
                })
            })
            .collect();
        restorable.sort_by_key(|entry| entry.slot_id);
        let mut next = Slots::index(&doc, &merged, &base, self.slots.list.is_some());
        // Child zero is the package summary. The virtual list flattens tables
        // into rows, whereas `blocks` maps whole tables between revisions.
        let (top, row, offset) = if let Some(list) = &self.slots.list {
            let at = list.logical_scroll_top();
            let (top, row) = at
                .item_ix
                .checked_sub(1)
                .and_then(|ix| self.slots.rows.get(ix))
                .map_or((0, 0), |(block, row)| (block + 1, row.unwrap_or(0)));
            (top, row, at.offset_in_item)
        } else {
            let (top, offset) = self.scroll.logical_scroll_top();
            (top, 0, offset)
        };
        if doc.blocks.is_empty() {
            self.scroll.restore_logical_scroll_top(0, gpui::px(0.));
        } else if top > 0 {
            let anchor = nearest(&blocks, top - 1, doc.blocks.len());
            if let Some(list) = &next.list {
                let first = next.rows.partition_point(|&(block, _)| block < anchor);
                let end = next.rows.partition_point(|&(block, _)| block <= anchor);
                list.scroll_to(gpui::ListOffset {
                    item_ix: (first + row + 1).min(end),
                    offset_in_item: offset,
                });
            } else {
                self.scroll.restore_logical_scroll_top(anchor + 1, offset);
            }
        }
        self.last_slot = nearest(&slots, self.last_slot, base.len());
        let originals = self.original_texts.clone();
        let snapshots = &self.snapshots;
        let whole: Vec<Cow<str>> = sources.iter().map(|s| joined(&originals, s)).collect();
        let mut changes: HashMap<usize, Rebase> = HashMap::new();
        let mut rebase = |i: usize, text: &str| {
            let lead = absorbed[i].unwrap_or(i);
            let j = slots[lead].filter(|_| trusted[lead])?;
            let original: &str = &whole[lead];
            if discard && snapshots[i] != originals[i] {
                return None;
            }
            let fields = &sources[lead];
            let text = if fields.len() == 1 {
                clean_text(text)
            } else {
                // The remembered text of one field says nothing about an edit
                // in another one that is in the same field from now on.
                if fields
                    .clone()
                    .any(|k| k != i && snapshots[k] != originals[k])
                {
                    return None;
                }
                Cow::Owned(
                    fields
                        .clone()
                        .map(|k| clean_text(if k == i { text } else { &originals[k] }))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            };
            if original == theirs[j] {
                return Some((j, text.into_owned()));
            }
            if reflowed[lead] && lines(&text) != lines(original) {
                return None;
            }
            let change = changes
                .entry(lead)
                .or_insert_with(|| Rebase::new(original, &theirs[j], deadline));
            Some((j, change.apply(&text, deadline).ok()?.text))
        };
        rebase_history(&mut self.undo_stack, &mut rebase);
        rebase_history(&mut self.redo_stack, &mut rebase);
        self.restorable = restorable.len();
        self.undo_stack.extend(restorable);
        // An older text of a paragraph matters while its saved one is on disk.
        let mut saved_from = vec![Vec::new(); base.len()];
        for (i, before) in self.saved_from.iter_mut().enumerate() {
            if let Some(j) = slots[i]
                && trusted[i]
                && *whole[i] == *theirs[j]
            {
                saved_from[j] = std::mem::take(before);
            }
        }
        self.saved_from = saved_from;
        let previous = self.document.editable_slots();
        let mut pool = std::mem::take(&mut self.slots.active);
        pool.extend(
            self.inputs
                .drain(..)
                .zip(self._subscriptions.drain(..))
                .enumerate(),
        );
        for slot in doc.editable_slots() {
            let j = slot.id;
            let (input, sub) = match reuse[j].and_then(|i| pool.remove(&i)) {
                Some(pair) => {
                    let i = reuse[j].unwrap();
                    if previous[i].style != slot.style
                        || pair.0.read(cx).content.as_ref() != merged[j]
                        || selections.contains_key(&j)
                    {
                        pair.0.update(cx, |field, cx| {
                            Self::style_input(field, slot);
                            match selections.remove(&j) {
                                Some(range) => field.sync_merged(&merged[j], range, cx),
                                None => field.sync_paragraph(&merged[j], cx),
                            }
                            cx.notify();
                        });
                    }
                    pair
                }
                None if next.list.is_some() => continue,
                None => Self::build_input(slot, cx),
            };
            if next.list.is_some() {
                if reuse[j].is_some_and(|i| self.slots.seen.contains(&i)) {
                    next.seen.insert(j);
                }
                next.active.insert(j, (input, sub));
            } else {
                self.inputs.push(input);
                self._subscriptions.push(sub);
            }
        }
        self.retired
            .extend(pool.into_values().map(|(input, _)| input.focus_handle(cx)));
        self.slots = next;
        self.original_texts = base;
        self.snapshots = merged;
        self.document = doc.into();
        cx.notify();
        true
    }
}

#[cfg(test)]
#[gpui::test]
fn sparse_revision_merges_hidden_text_and_moves_live_caret_without_mounting_the_document(
    cx: &mut gpui::TestAppContext,
) {
    let source = parse_docx(crate::file_editor::parity_tests::synthetic_sop_docx_bytes()).unwrap();
    let mut texts = source.original_slot_texts();
    texts[0] = (0..2000)
        .map(|i| format!("paragraph {i}: original ending"))
        .collect::<Vec<_>>()
        .join("\n");
    let doc = parse_docx(source.encode_with_edits(&texts).unwrap()).unwrap();
    let mut disk = doc.original_slot_texts();
    assert_eq!(disk.len(), 2002);
    disk[1200].insert_str(0, "外部 ");
    disk[0].insert_str(0, "外部 ");
    let incoming = parse_docx(doc.encode_with_edits(&disk).unwrap()).unwrap();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            cx.new(|cx| DocxEditorView::new(doc, cx))
        })
        .unwrap()
    });
    let live = window
        .update(cx, |v, w, cx| {
            let live = v.field(0).unwrap().clone();
            w.focus(&live.focus_handle(cx), cx);
            live.update(cx, |field, cx| {
                field.set_text("paragraph 0: original ending!".into(), cx);
                field.select_range(0..9, cx);
            });
            let doc = v.document.clone();
            v.mount(doc.editable_slots()[1200], cx);
            v.field(1200).unwrap().update(cx, |field, cx| {
                field.set_text("paragraph 1200: local ending".into(), cx)
            });
            live
        })
        .unwrap();
    window
        .update(cx, |v, w, cx| {
            // The viewport has moved away from the second edit.
            v.slots.active.remove(&1200);
            assert_eq!(v.snapshots[1200], "paragraph 1200: local ending");
            let count = v.slots.active.len();
            let plan = Alignment::new(
                &v.document,
                &v.original_texts,
                v.current_texts(cx),
                incoming,
            );
            assert!(v.reconcile(plan, false, cx));
            assert_eq!(v.slots.active.len(), count);
            assert!(v.inputs.is_empty() && v.field(1200).is_none());
            assert_eq!(v.field(0), Some(&live));
            assert!(live.focus_handle(cx).is_focused(w));
            let selection = live.read(cx).selection_range();
            assert_eq!(&live.read(cx).content[selection], "paragraph");
            assert_eq!(v.snapshots[1200], "外部 paragraph 1200: local ending");
            assert_eq!(v.char_count(cx), DocxDocument::char_count(&v.snapshots));
            assert!(v.is_dirty(cx));
            let before = v.current_texts(cx);
            disk[1200] = "外部 paragraph 1200: remote ending".into();
            let clash = parse_docx(v.document.encode_with_edits(&disk).unwrap()).unwrap();
            let plan = Alignment::new(&v.document, &v.original_texts, before.clone(), clash);
            assert!(!v.reconcile(plan, false, cx));
            assert_eq!(v.conflicts[0].slot, 1200);
            assert!(v.field(1200).is_none());
            assert_eq!(v.current_texts(cx), before);
            v.undo(w, cx);
            assert_eq!(v.snapshots[1200], "外部 paragraph 1200: original ending");
            v.redo(w, cx);
            assert_eq!(v.current_texts(cx), before);
        })
        .unwrap();
}
