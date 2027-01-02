//! Reasoning and calls share a phase until assistant prose starts the next one.
use monocode_core::{
    tool::{ToolCall, ToolState, tasks::Panel},
    transcript::Row,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Parsed {
    pub call: Arc<ToolCall>,
    pub agent: bool,
    tasks: bool,
}

// One entry per message version, including malformed/incomplete JSON. Row
// replacement invalidates the opening row even for a continuation patch.
#[derive(Default)]
pub(super) struct Calls {
    entries: HashMap<usize, Option<Parsed>>,
    #[cfg(test)]
    pub parses: usize,
}

impl Calls {
    pub fn get(&self, at: &usize) -> Option<&bool> {
        self.entries.get(at)?.as_ref().map(|parsed| &parsed.agent)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn trim_hidden(&mut self, live: Option<usize>) {
        self.entries.retain(|&at, entry| {
            live.is_some_and(|start| at >= start)
                || entry
                    .as_ref()
                    .is_some_and(|p| Arc::strong_count(&p.call) > 1)
        });
    }

    pub fn invalidate(&mut self, at: usize) {
        self.entries.remove(&at);
    }

    pub fn read(&mut self, rows: &[Row], at: usize) -> Option<Parsed> {
        if let Some(entry) = self.entries.get(&at) {
            return entry.clone();
        }
        #[cfg(test)]
        {
            self.parses += 1;
        }
        let tail = &rows[at + 1..];
        let joined: String;
        let text = if tail.first().is_some_and(|row| !row.first) {
            joined = std::iter::once(&rows[at])
                .chain(tail.iter().take_while(|row| !row.first))
                .map(|row| row.text.as_str())
                .collect();
            &joined
        } else {
            &rows[at].text
        };
        let parsed = serde_json::from_str::<ToolCall>(text).ok().map(|call| {
            let panel = call.panel();
            Parsed {
                call: Arc::new(call),
                agent: matches!(panel, Some(Panel::Agent(_))),
                tasks: matches!(panel, Some(Panel::Tasks(_))),
            }
        });
        self.entries.insert(at, parsed.clone());
        parsed
    }
}

#[derive(Default)]
pub(crate) struct Phases {
    groups: Vec<Group>,
    messages: HashMap<usize, usize>,
    pub hidden: HashSet<usize>,
    /// Delegated runs stay outside the work fold until their turn settles.
    /// Failed or cancelled runs retain that row so their report stays visible.
    pub pinned: HashSet<usize>,
}
pub(crate) struct Group {
    pub start: usize,
    pub end: usize,
    pub last: usize,
    pub steps: usize,
    pub calls: Vec<ToolCall>,
}
impl Phases {
    pub fn at(&self, message: usize) -> Option<&Group> {
        self.messages.get(&message).map(|&i| &self.groups[i])
    }
}

pub(crate) fn collect(rows: &[Row], from: usize, streaming: bool) -> Phases {
    let mut cache = Calls::default();
    collect_with(rows, from, streaming, |at| cache.read(rows, at))
}

pub(super) fn collect_with(
    rows: &[Row],
    from: usize,
    streaming: bool,
    mut parsed: impl FnMut(usize) -> Option<Parsed>,
) -> Phases {
    let mut result = Phases::default();
    let mut members = Vec::new();
    let mut calls = Vec::new();
    let live_turn = streaming.then(|| rows.iter().rposition(Row::is_prompt).map_or(0, |i| i + 1));
    let turn = rows[..from]
        .iter()
        .rposition(Row::is_prompt)
        .map_or(0, |i| i + 1);
    let mut leading = !rows[turn..from]
        .iter()
        .any(|r| r.role == "tool" || (r.role == "assistant" && !r.text.trim().is_empty()));
    let flush = |end, members: &mut Vec<usize>, calls: &mut Vec<ToolCall>, result: &mut Phases| {
        if let (Some(&start), Some(&last)) = (members.first(), members.last()) {
            for &at in members.iter() {
                result.messages.insert(at, result.groups.len());
            }
            result.groups.push(Group {
                start,
                end,
                last,
                steps: members.len(),
                calls: std::mem::take(calls),
            });
            members.clear();
        }
    };
    // Only rebuild the changed suffix; older tool payloads stay virtualized.
    let mut at = from;
    while at < rows.len() {
        let end = (at + 1..rows.len())
            .find(|&i| rows[i].first)
            .unwrap_or(rows.len());
        let role = rows[at].role.as_str();
        let readable = rows[at..end].iter().any(|r| !r.text.trim().is_empty());
        if matches!(role, "reasoning" | "assistant") && !readable {
            result.hidden.insert(at);
        } else if role == "reasoning" {
            members.push(at);
        } else if role == "tool"
            && let Some(parsed) = parsed(at)
        {
            let call = parsed.call;
            let pinned = parsed.agent
                && (live_turn.is_some_and(|turn| at >= turn)
                    || matches!(call.state, ToolState::Failed | ToolState::Cancelled));
            if pinned {
                result.pinned.insert(at);
            }
            if pinned || parsed.tasks {
                flush(at, &mut members, &mut calls, &mut result);
                leading = false;
                at = end;
                continue;
            }
            // Keep compaction and handoffs visible as their own step instead of
            // burying them in an unrelated group of reads, commands or reasoning.
            let compaction = call.is_milestone();
            if compaction {
                flush(at, &mut members, &mut calls, &mut result);
            }
            members.push(at);
            // Summaries never need command output; do not retain another copy.
            let mut summary = ToolCall::new(&call.id, &call.name);
            summary.input.clone_from(&call.input);
            summary.state = call.state.clone();
            summary.display.clone_from(&call.display);
            summary.panel.clone_from(&call.panel);
            if let Some(Panel::Agent(run)) = &mut summary.panel {
                run.steps.clear();
            }
            calls.push(summary);
            leading = false;
            if compaction {
                flush(end, &mut members, &mut calls, &mut result);
            }
        } else if role == "visual" {
            // A visual published mid-work belongs to that work; it must not
            // split the group around the call that published it.
        } else {
            // React's first assistant message replaces the initial private think.
            if role == "assistant" && leading && calls.is_empty() {
                result.hidden.extend(members.drain(..));
            }
            flush(at, &mut members, &mut calls, &mut result);
            if rows[at].is_prompt() {
                leading = true;
            } else if role != "system" {
                leading = false;
            }
        }
        at = end;
    }
    flush(rows.len(), &mut members, &mut calls, &mut result);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn build(rows: &[Row]) -> Phases {
        collect(rows, 0, false)
    }
    fn row(role: &str, text: &str) -> Row {
        Row {
            role: role.into(),
            text: text.into(),
            first: true,
            sent_at: None,
        }
    }
    fn tool() -> Row {
        row(
            "tool",
            &serde_json::to_string(&ToolCall::new("read", "Read")).unwrap(),
        )
    }
    #[test]
    fn empty_thoughts_are_invisible_and_do_not_split_calls() {
        let phases = build(&[
            row("user", "Check"),
            tool(),
            row("reasoning", " \n"),
            tool(),
        ]);
        assert!(phases.hidden.contains(&2));
        let group = phases.at(1).unwrap();
        assert_eq!(
            (group.start, group.last, group.steps, group.calls.len()),
            (1, 3, 2, 2)
        );
        assert_eq!(phases.at(3).unwrap().start, 1);
    }
    #[test]
    fn readable_thoughts_join_tools_and_prose_starts_another_phase() {
        let phases = build(&[
            row("user", "Check"),
            tool(),
            row("reasoning", "Check paths"),
            tool(),
            row("assistant", "Now test"),
            tool(),
        ]);
        let group = phases.at(2).unwrap();
        assert_eq!(
            (
                group.start,
                group.end,
                group.last,
                group.steps,
                group.calls.len()
            ),
            (1, 4, 3, 3, 2)
        );
        assert_eq!(phases.at(5).unwrap().start, 5);
    }
    #[test]
    fn initial_placeholder_is_replaced_by_prose_but_not_by_tools() {
        let phases = build(&[
            row("user", "Check"),
            row("reasoning", "Plan"),
            row("assistant", "Inspecting"),
            tool(),
        ]);
        assert!(phases.hidden.contains(&1));
        assert!(phases.at(1).is_none());
        let phases = build(&[row("user", "Check"), row("reasoning", "Plan"), tool()]);
        assert_eq!(phases.at(1).unwrap().steps, 2);
    }

    #[test]
    fn incremental_groups_preserve_source_ids_and_ignore_older_payloads() {
        let phases = collect(
            &[
                row("user", "Earlier"),
                tool(),
                row("assistant", "Done"),
                row("user", "Current"),
                row("assistant", "Checking"),
                row("reasoning", "Compare paths"),
                tool(),
            ],
            5,
            false,
        );
        assert!(phases.at(1).is_none());
        let group = phases.at(5).unwrap();
        assert_eq!((group.start, group.last, group.steps), (5, 6, 2));
        assert!(!phases.hidden.contains(&5));
    }
}
