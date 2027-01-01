//! Three-way merge of one paragraph: the last version both sides shared, the
//! unsaved text in the editor, and the version another program wrote.
//!
//! The merge rule is diff3 (Khanna, Kunal and Pierce, "A Formal Investigation
//! of Diff3"), as in `bmwill/diffy` and `breezy-team/merge3-rs`: a change on one
//! side only is taken, the same change on both sides is taken once, and changes
//! that overlap are a conflict. Those crates merge lines, which would
//! make every edit of the same paragraph a conflict, so this one runs over the
//! words of UAX #29: a character for Chinese and kana, a word for Latin text
//! and numbers. Short accidental matches inside a rewritten sentence are not
//! common text; they are absorbed as in the semantic cleanup of
//! `google/diff-match-patch` and `dtolnay/dissimilar`.
//!
//! Two changes that only touch leave no text either side wrote out, and the
//! common text fixes their order, so they merge. Two things stay a conflict:
//! different texts inserted at one place, which have no order even when one
//! begins like the other, and changes that meet inside a word or number, which
//! would spell one nobody wrote.
//! The place of an insertion next to equal text is ambiguous (`A。` + `B。`
//! can be `。B` before the full stop); it is moved to the best boundary, as in
//! `cleanupSemanticLossless` of diff-match-patch, or a new sentence would
//! collide with an edit inside the one after it.

use similar::{capture_diff_slices_deadline, get_diff_ratio, Algorithm, DiffTag};
use std::ops::Range;
use std::time::Instant;
use unicode_segmentation::UnicodeSegmentation;

/// The longest run of unchanged words that two larger edits may swallow.
const MAX_ABSORBED: usize = 4;

/// `old` bytes of one text that became the `new` bytes of the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

fn ends_sentence(word: &str) -> bool {
    matches!(word, "。" | "！" | "？" | "．" | "…" | "." | "!" | "?")
}

fn is_letter(c: Option<char>) -> bool {
    c.is_some_and(char::is_alphanumeric)
}

/// Whether two texts written by different sides would read as one word or
/// number where they meet: `1` and `2`, but not two kanji.
fn spliced(left: &str, right: &str) -> bool {
    let (Some(left), Some(right)) = (left.chars().next_back(), right.chars().next()) else {
        return false;
    };
    left.is_alphanumeric()
        && [left, right]
            .iter()
            .collect::<String>()
            .split_word_bounds()
            .count()
            == 1
}

/// How well a text divides between two words: line, sentence, clause, word.
fn boundary(before: Option<&str>, after: Option<&str>) -> u8 {
    match (before, after) {
        (None | Some("\n"), _) => 4,
        (Some(word), _) if ends_sentence(word) => 3,
        (_, None | Some("\n")) => 2,
        (Some(word), _) if !is_letter(word.chars().next_back()) => 2,
        (_, Some(word)) => u8::from(!is_letter(word.chars().next())),
    }
}

/// Move pure insertions and deletions between equal words to the best boundary.
fn settle(old: &[&str], new: &[&str], changes: &mut [Change]) {
    for at in 0..changes.len() {
        let change = changes[at].clone();
        let (text, range) = match (change.old.is_empty(), change.new.is_empty()) {
            (true, false) => (new, change.new.clone()),
            (false, true) => (old, change.old.clone()),
            _ => continue,
        };
        // Leave a common word between two changes.
        let first = match at.checked_sub(1) {
            Some(before) => changes[before].old.end + 1,
            None => 0,
        };
        let last = match changes.get(at + 1) {
            Some(after) => after.old.start.saturating_sub(1),
            None => old.len(),
        };
        let left = (0..change.old.start.saturating_sub(first))
            .take_while(|k| text[range.start - k - 1] == text[range.end - k - 1])
            .count();
        let right = (0..last.saturating_sub(change.old.end))
            .take_while(|k| text[range.start + k] == text[range.end + k])
            .count();
        let best = (0..=left + right).max_by_key(|&shift| {
            let start = range.start - left + shift;
            let end = range.end - left + shift;
            let before = start.checked_sub(1).map(|i| text[i]);
            (boundary(before, text.get(end).copied()), shift)
        });
        let moved = |range: &Range<usize>| {
            let start = range.start - left + best.unwrap_or(left);
            start..start + range.len()
        };
        changes[at] = Change {
            old: moved(&change.old),
            new: moved(&change.new),
        };
    }
}

/// The words of a text with their byte offsets, closed by the text's length.
fn words(text: &str) -> (Vec<&str>, Vec<usize>) {
    let mut words = Vec::new();
    let mut offsets = Vec::new();
    for (at, word) in text.split_word_bound_indices() {
        words.push(word);
        offsets.push(at);
    }
    offsets.push(text.len());
    (words, offsets)
}

/// Ordered changes from `old` to `new`, with at least one word between two.
/// An insertion is as late as it can be, so its formatting is that of the text
/// it was typed into rather than of a run that ends before it.
pub(crate) fn changes(old: &str, new: &str, deadline: Option<Instant>) -> Vec<Change> {
    compare(old, new, deadline, false)
}

/// [`changes`], with insertions and deletions at the best boundary if `settled`.
fn compare(old: &str, new: &str, deadline: Option<Instant>, settled: bool) -> Vec<Change> {
    if old == new {
        return Vec::new();
    }
    let (a, a_at) = words(old);
    let (b, b_at) = words(new);
    let mut single: Vec<Change> = Vec::new();
    let mut push = |next: Change| {
        if !(next.old.is_empty() && next.new.is_empty()) {
            single.push(next);
        }
    };
    let (mut old_at, mut new_at) = (0, 0);
    for op in capture_diff_slices_deadline(Algorithm::Myers, &a, &b, deadline) {
        if op.tag() != DiffTag::Equal {
            continue;
        }
        let (kept, same) = (op.old_range(), op.new_range());
        push(Change {
            old: old_at..kept.start,
            new: new_at..same.start,
        });
        (old_at, new_at) = (kept.end, same.end);
    }
    push(Change {
        old: old_at..a.len(),
        new: new_at..b.len(),
    });
    if settled {
        settle(&a, &b, &mut single);
    }
    let mut found: Vec<Change> = Vec::new();
    for mut next in single {
        while let Some(last) = found.last() {
            let gap = &a[last.old.end..next.old.start];
            let last_size = last.old.len().max(last.new.len());
            let next_size = next.old.len().max(next.new.len());
            // Two edits of one word each are not a rewrite of what is between.
            let small = settled && last_size.max(next_size) == 1;
            // Edits in two lines or sentences are never one rewrite.
            if small
                || gap.len() > MAX_ABSORBED.min(last_size).min(next_size)
                || gap.iter().any(|word| *word == "\n" || ends_sentence(word))
            {
                break;
            }
            next.old.start = last.old.start;
            next.new.start = last.new.start;
            found.pop();
        }
        found.push(next);
    }
    found
        .into_iter()
        .map(|change| Change {
            old: a_at[change.old.start]..a_at[change.old.end],
            new: b_at[change.new.start]..b_at[change.new.end],
        })
        .collect()
}

/// Total bytes changed between `old` and `new`, used to tell whether a third
/// version was derived from an earlier save rather than the latest one.
pub fn edit_cost(old: &str, new: &str, deadline: Option<Instant>) -> usize {
    compare(old, new, deadline, false)
        .into_iter()
        .map(|c| c.old.len() + c.new.len())
        .sum()
}

/// How much two texts share: `(of both, of the shorter one)`, each `0..=1`.
/// An empty text shares nothing with another.
pub fn similarity(a: &str, b: &str, deadline: Option<Instant>) -> (f32, f32) {
    let (a, _) = words(a);
    let (b, _) = words(b);
    let shorter = a.len().min(b.len());
    if shorter == 0 {
        return (0., 0.);
    }
    let ops = capture_diff_slices_deadline(Algorithm::Myers, &a, &b, deadline);
    let ratio = get_diff_ratio(&ops, a.len(), b.len());
    let matched = ratio * (a.len() + b.len()) as f32 / 2.;
    (ratio, matched / shorter as f32)
}

/// How much of `part` stands in `whole` in one piece or a few, `0..=1`. Words
/// scattered over a long text do not count, or any short text would be in it.
pub fn contained(part: &str, whole: &str, deadline: Option<Instant>) -> f32 {
    let (part, _) = words(part);
    let (whole, _) = words(whole);
    if part.is_empty() {
        return 0.;
    }
    let shortest = part.len().min(4);
    let found: usize = capture_diff_slices_deadline(Algorithm::Myers, &part, &whole, deadline)
        .iter()
        .filter(|op| op.tag() == DiffTag::Equal)
        .map(|op| op.old_range().len())
        .filter(|&run| run >= shortest)
        .sum();
    found as f32 / part.len() as f32
}

/// A merged text that remembers where the editor's own text went.
#[derive(Clone, Debug)]
pub struct Merged {
    pub text: String,
    /// Bytes of the editor's text and where they start in `text`.
    spans: Vec<(Range<usize>, usize)>,
}

impl Merged {
    /// Where a selection of the editor's text is in the merged text. A caret
    /// stays behind the character it followed; a selection does not grow into
    /// text inserted at its ends.
    pub fn selection(&self, selection: &Range<usize>) -> Range<usize> {
        let behind = |at: usize| {
            self.spans
                .iter()
                .find(|(ours, _)| ours.start < at && at <= ours.end)
                .map(|(ours, start)| start + at - ours.start)
        };
        let ahead = |at: usize| {
            // In text the other side replaced: go on after the replacement.
            self.spans
                .iter()
                .find(|(ours, _)| at < ours.end)
                .map_or(self.text.len(), |(ours, start)| {
                    start + at.saturating_sub(ours.start)
                })
        };
        if selection.is_empty() {
            let caret = behind(selection.start).unwrap_or_else(|| ahead(selection.start));
            return caret..caret;
        }
        let start = ahead(selection.start);
        let end = behind(selection.end).unwrap_or_else(|| ahead(selection.end));
        start..end.max(start)
    }
}

/// Where two versions of a paragraph cannot be combined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clash {
    /// Bytes of the editor's text that are in question.
    pub ours: Range<usize>,
    /// Both inserted there: nothing was replaced, but the order is unknown.
    pub insertions: bool,
}

/// One external revision of a paragraph, ready to be combined with any number
/// of texts that started from the same `base`: the draft and its undo history.
pub struct Rebase<'a> {
    base: &'a str,
    theirs: &'a str,
    changes: Vec<Change>,
}

impl<'a> Rebase<'a> {
    pub fn new(base: &'a str, theirs: &'a str, deadline: Option<Instant>) -> Self {
        Self {
            base,
            theirs,
            changes: compare(base, theirs, deadline, true),
        }
    }

    /// Both sides' changes together, or where they collide.
    pub fn apply(&self, ours: &str, deadline: Option<Instant>) -> Result<Merged, Clash> {
        let local = compare(self.base, ours, deadline, true);
        let mut text = String::with_capacity(ours.len().max(self.theirs.len()));
        let mut spans = Vec::new();
        let (mut mine, mut other) = (0, 0);
        let (mut base_at, mut ours_at) = (0, 0);
        loop {
            let (change, is_ours) = match (local.get(mine), self.changes.get(other)) {
                (None, None) => break,
                (Some(a), None) => (a, true),
                (None, Some(b)) => (b, false),
                (Some(a), Some(b)) => {
                    let written = (&ours[a.new.clone()], &self.theirs[b.new.clone()]);
                    match self.first(a, b, written) {
                        First::Ours => (a, true),
                        First::Theirs => (b, false),
                        First::Same => {
                            other += 1;
                            (a, true)
                        }
                        First::Unknown => {
                            return Err(Clash {
                                ours: a.new.clone(),
                                insertions: a.old.is_empty() && b.old.is_empty(),
                            })
                        }
                    }
                }
            };
            let kept = &self.base[base_at..change.old.start];
            if !kept.is_empty() {
                spans.push((ours_at..ours_at + kept.len(), text.len()));
                text.push_str(kept);
                ours_at += kept.len();
            }
            base_at = change.old.end;
            if is_ours {
                mine += 1;
                if !change.new.is_empty() {
                    spans.push((change.new.clone(), text.len()));
                    text.push_str(&ours[change.new.clone()]);
                }
                ours_at = change.new.end;
            } else {
                other += 1;
                text.push_str(&self.theirs[change.new.clone()]);
                ours_at += change.old.len();
            }
        }
        let kept = &self.base[base_at..];
        if !kept.is_empty() {
            spans.push((ours_at..ours_at + kept.len(), text.len()));
            text.push_str(kept);
        }
        Ok(Merged { text, spans })
    }

    /// Which of the next change of each side comes first. The answer must be
    /// the same with the sides exchanged.
    fn first(&self, a: &Change, b: &Change, (ours, theirs): (&str, &str)) -> First {
        if a.old == b.old && ours == theirs {
            return First::Same;
        }
        if a.old.is_empty() && b.old.is_empty() && a.old.start == b.old.start {
            let only_breaks = |text: &str| text.contains('\n') && text.trim().is_empty();
            // Text typed where a paragraph was split belongs to the text it
            // follows, not to the new paragraph.
            return match (only_breaks(ours), only_breaks(theirs)) {
                (false, true) => First::Ours,
                (true, false) => First::Theirs,
                _ => First::Unknown,
            };
        }
        let (first, second, first_text, second_text, order) = if a.old.end <= b.old.start {
            (a, b, ours, theirs, First::Ours)
        } else if b.old.end <= a.old.start {
            (b, a, theirs, ours, First::Theirs)
        } else {
            return First::Unknown;
        };
        let meeting = second.old.start;
        if first.old.end != meeting {
            return order;
        }
        // Replacing the entire paragraph leaves nothing of it to anchor a
        // touching edit, except punctuation wrapped around a single word.
        let whole_base = |change: &Change| {
            !change.old.is_empty() && change.old.start == 0 && change.old.end == self.base.len()
        };
        let has_letter = |text: &str| text.chars().any(char::is_alphanumeric);
        let multi_word_base = || self.base.split_word_bounds().take(2).count() > 1;
        if (whole_base(first) && (has_letter(second_text) || multi_word_base()))
            || (whole_base(second) && (has_letter(first_text) || multi_word_base()))
        {
            return First::Unknown;
        }
        let met = spliced(first_text, second_text);
        let replaced = |change: &Change| !change.old.is_empty() && !change.new.is_empty();
        let divided = replaced(first)
            && replaced(second)
            && is_letter(self.base[..meeting].chars().next_back())
            && is_letter(self.base[meeting..].chars().next());
        if met || divided {
            return First::Unknown;
        }
        order
    }
}

enum First {
    Ours,
    Theirs,
    /// Both made this change.
    Same,
    Unknown,
}

/// Merge the editor's text and an external one that share `base`.
pub fn merge(
    base: &str,
    ours: &str,
    theirs: &str,
    deadline: Option<Instant>,
) -> Result<Merged, Clash> {
    Rebase::new(base, theirs, deadline).apply(ours, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(base: &str, ours: &str, theirs: &str) -> Option<String> {
        let forward = merge(base, ours, theirs, None).ok().map(|m| m.text);
        // Neither side is privileged: the result cannot depend on the order.
        assert_eq!(
            forward,
            merge(base, theirs, ours, None).ok().map(|m| m.text)
        );
        forward
    }

    #[test]
    fn separate_ranges_of_one_paragraph_merge_in_both_orders() {
        let base = "私は日本の大学で経済学を学びたい。将来は研究者になる。";
        assert_eq!(
            merged(
                base,
                "私は日本の大学で経済学を学びたい。将来は必ず研究者になる。",
                "私は日本の国立大学で経済学を学びたい。将来は研究者になる。",
            )
            .unwrap(),
            "私は日本の国立大学で経済学を学びたい。将来は必ず研究者になる。"
        );
        // Deletions and insertions shift every offset behind them.
        assert_eq!(
            merged(
                "one two three four five six",
                "one three four five six seven",
                "zero one two three four 5 six"
            )
            .unwrap(),
            "zero one three four 5 six seven"
        );
        assert_eq!(merged("甲乙丙", "甲乙丙", "甲丙").unwrap(), "甲丙");
        assert_eq!(merged("甲", "甲\n乙", "新甲").unwrap(), "新甲\n乙");
    }

    #[test]
    fn identical_changes_are_taken_once() {
        assert_eq!(
            merged("甲乙丙丁戊", "甲X丙丁戊", "甲X丙丁Y").unwrap(),
            "甲X丙丁Y"
        );
        assert_eq!(merged("", "同じ", "同じ").unwrap(), "同じ");
        assert_eq!(merged("甲", "甲追記", "甲追記").unwrap(), "甲追記");
    }

    #[test]
    fn overlapping_touching_and_ambiguous_changes_conflict() {
        for (base, ours, theirs) in [
            ("甲乙丙", "甲X丙", "甲Y丙"),
            ("甲乙丙", "甲丙", "甲Y丙"),
            // Two texts at the same place have no order.
            ("甲", "甲私", "甲外"),
            ("", "私", "外"),
            // Not even if one begins or ends like the other: neither side
            // wrote the other's text, so dropping one would lose it.
            ("本文。", "本文。追記", "本文。追記です。"),
            ("本文。", "本文。追記", "本文。まず追記"),
            ("本文。", "本文。\n", "本文。\n\n"),
            // Together these would be a number nobody wrote.
            ("第回", "第1回", "第2回"),
            ("第回目", "第1回目", "第2番目"),
            ("甲乙", "甲X", "Y乙"),
            // One Latin word or number is one unit, never spliced.
            ("in 2025", "in 2026", "in 2015"),
            ("a color b", "a colour b", "a colors b"),
            // Replacing an entire paragraph never anchors a touching addition.
            ("甲乙丙", "甲乙丙手元", "丁戊己"),
            ("甲乙丙", "甲乙丙。", "丁戊己"),
            ("GDP", "GDP値", "GNP"),
        ] {
            assert_eq!(merged(base, ours, theirs), None, "{base} {ours} {theirs}");
        }
        // A rewrite sharing scattered characters is one change, not a sieve
        // that the local insertion falls through.
        assert_eq!(
            merged(
                "私は経済を学びたいです",
                "私は経済をもっと学びたいです",
                "彼女は数学を教えたのでした"
            ),
            None
        );
    }

    /// Each of these was reported as the same place edited twice.
    #[test]
    fn touching_changes_that_replace_nothing_of_each_other_merge() {
        for (base, ours, theirs, both) in [
            // A new sentence that opens like the edited one behind it.
            (
                "私は日本で学ぶ。",
                "私は努力する。私は日本で学ぶ。",
                "私は必ず日本で学ぶ。",
                "私は努力する。私は必ず日本で学ぶ。",
            ),
            (
                "经济学很重要。经济学很有趣。",
                "经济学很重要。经济学不简单。经济学很有趣。",
                "经济学很重要。经济学其实很有趣。",
                "经济学很重要。经济学不简单。经济学其实很有趣。",
            ),
            (
                "経済を学びたい。",
                "経済を強く学びたい。",
                "経済を研究したい。",
                "経済を強く研究したい。",
            ),
            (
                "将来は研究者になる",
                "将来は研究者になる。以上",
                "将来は研究者をめざす",
                "将来は研究者をめざす。以上",
            ),
            ("甲乙丙", "甲丙", "甲乙新丙", "甲新丙"),
            ("甲、乙", "甲、丙", "丁、乙", "丁、丙"),
            // Another program split the paragraph where the user typed.
            (
                "一文。二文。",
                "一文。私。二文。",
                "一文。\n二文。",
                "一文。私。\n二文。",
            ),
            // One word between two small edits belongs to neither.
            ("GDP", "（GDP）", "GNP", "（GNP）"),
            ("1-2", "3-4", "1~2", "3~4"),
        ] {
            assert_eq!(merged(base, ours, theirs).as_deref(), Some(both), "{base}");
        }
    }

    #[test]
    fn a_line_between_two_edits_stays_open_to_the_other_side() {
        assert_eq!(
            merged("甲\n乙\n丙", "甲私が書く\n乙\n丙私が書く", "甲\n新乙\n丙").unwrap(),
            "甲私が書く\n新乙\n丙私が書く"
        );
    }

    #[test]
    fn a_clash_names_the_place_in_the_editor() {
        let clash = |base, ours, theirs| merge(base, ours, theirs, None).unwrap_err();
        let both = clash("甲。乙", "甲。私乙", "甲。外乙");
        assert!(both.insertions);
        assert_eq!(&"甲。私乙"[both.ours], "私");
        let replaced = clash("甲。乙丙丁", "甲。乙私丁", "甲。乙外丁");
        assert!(!replaced.insertions);
        assert_eq!(&"甲。乙私丁"[replaced.ours], "私");
    }

    #[test]
    fn a_caret_in_text_both_sides_added_stays_in_it() {
        let result = merge("本文。", "本文。追記", "外本文。追記", None).unwrap();
        assert_eq!(result.text, "外本文。追記");
        let at = "本文。追".len();
        let moved = "外本文。追".len();
        assert_eq!(result.selection(&(at..at)), moved..moved);
    }

    #[test]
    fn long_unchanged_text_between_large_edits_stays_mergeable() {
        let middle = "この文章は変更されていない部分です";
        let base = format!("{middle}。");
        let ours =
            format!("とても長い前書きを加えました。{middle}。そして長い後書きも加えました。");
        let theirs = base.replace("文章", "原稿");
        assert_eq!(
            merged(&base, &ours, &theirs).unwrap(),
            ours.replace("文章", "原稿")
        );
    }

    #[test]
    fn grapheme_clusters_are_never_split() {
        let base = "👨‍👩‍👧か\u{3099}一二三四五六";
        let ours = "👨‍👩‍👧か\u{3099}一二三四五六終";
        let theirs = "👨‍👩‍👦か\u{3099}一二三四五六";
        assert_eq!(
            merged(base, ours, theirs).unwrap(),
            "👨‍👩‍👦か\u{3099}一二三四五六終"
        );
    }

    #[test]
    fn selections_follow_their_text() {
        let base = "一二三四五六七八九十";
        let ours = "一二三四五六七私八九十";
        let result = merge(base, ours, "外一二三五六七八九十", None).unwrap();
        assert_eq!(result.text, "外一二三五六七私八九十");
        let find = |text: &str, part: &str| {
            let at = text.find(part).unwrap();
            at..at + part.len()
        };
        for part in ["私", "六七", "七私八"] {
            assert_eq!(
                result.selection(&find(ours, part)),
                find(&result.text, part)
            );
        }
        let caret = find(ours, "私").end;
        let moved = find(&result.text, "私").end;
        assert_eq!(result.selection(&(caret..caret)), moved..moved);
        // Selected text the other side deleted collapses in place.
        let gone = result.selection(&find(ours, "四"));
        assert!(gone.is_empty() && result.text[gone.start..].starts_with('五'));
        let end = result.selection(&(ours.len()..ours.len()));
        assert_eq!(end, result.text.len()..result.text.len());
    }

    #[test]
    fn every_reported_change_rebuilds_the_new_text() {
        for (old, new) in [
            ("", "新"),
            ("旧", ""),
            ("ab cd ef", "ab xx ef yy"),
            ("同同同", "同同"),
            ("甲\n乙\n丙", "甲\n丙\n丁"),
        ] {
            let mut text = String::new();
            let mut at = 0;
            for change in changes(old, new, None) {
                text.push_str(&old[at..change.old.start]);
                text.push_str(&new[change.new.clone()]);
                at = change.old.end;
            }
            text.push_str(&old[at..]);
            assert_eq!(text, new);
        }
    }
}
