//! Provider-neutral tool presentation, persisted as a native `tool` row.
use serde::{Deserialize, Serialize};
mod presentation;
pub mod tasks;
pub use presentation::{
    app_activity, app_cli_action, app_tool, visual_tool, CommandStep, ToolPresentation, VisualStep,
};

/// Maximum retained tail of a tool's streamed or aggregated output.
pub const OUTPUT_LIMIT: usize = 64 * 1024;
/// Prefix prepended when earlier tool output was trimmed to `OUTPUT_LIMIT`.
pub const OUTPUT_OMITTED_PREFIX: &str = "… earlier output omitted …\n";

/// Bounded circular byte buffer for streaming tool output.
/// Appending is O(delta.len()) without shifting or reallocating the 64 KiB
/// window on every chunk; the UTF-8-safe bounded tail is only materialized
/// when a snapshot is emitted.
#[derive(Clone, Debug)]
pub struct OutputRing {
    buf: Vec<u8>,
    /// Index of the oldest retained byte when `buf.len() == limit`.
    /// Invariant: `head == 0` whenever `buf.len() < limit`.
    head: usize,
    limit: usize,
    truncated: bool,
}

impl OutputRing {
    pub fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            head: 0,
            limit,
            truncated: false,
        }
    }

    pub fn from_existing(output: &str, limit: usize) -> Self {
        let mut ring = Self::new(limit);
        if let Some(rest) = output.strip_prefix(OUTPUT_OMITTED_PREFIX) {
            ring.truncated = true;
            ring.push_str(rest);
        } else {
            ring.push_str(output);
        }
        ring
    }

    pub fn push_str(&mut self, delta: &str) {
        let bytes = delta.as_bytes();
        if bytes.is_empty() || self.limit == 0 {
            return;
        }
        if bytes.len() >= self.limit {
            if !self.buf.is_empty() || bytes.len() > self.limit {
                self.truncated = true;
            }
            let tail = &bytes[bytes.len() - self.limit..];
            self.buf.clear();
            self.buf.extend_from_slice(tail);
            if self.buf.capacity() > self.limit.saturating_mul(2) {
                self.buf.shrink_to(self.limit);
            }
            self.head = 0;
            return;
        }
        if self.buf.len() + bytes.len() <= self.limit {
            self.buf.extend_from_slice(bytes);
            return;
        }
        self.truncated = true;
        if self.buf.len() < self.limit {
            let space = self.limit - self.buf.len();
            self.buf.reserve_exact(space);
            self.buf.extend_from_slice(&bytes[..space]);
            let rest = &bytes[space..];
            self.buf[..rest.len()].copy_from_slice(rest);
            self.head = rest.len();
        } else {
            let first = bytes.len().min(self.limit - self.head);
            self.buf[self.head..self.head + first].copy_from_slice(&bytes[..first]);
            let second = bytes.len() - first;
            if second > 0 {
                self.buf[..second].copy_from_slice(&bytes[first..]);
                self.head = second;
            } else {
                self.head += first;
                if self.head == self.limit {
                    self.head = 0;
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn to_bounded_string(&self) -> String {
        if !self.truncated {
            return String::from_utf8(self.buf.clone())
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        }
        let (first, second) = (&self.buf[self.head..], &self.buf[..self.head]);
        let skip = first
            .iter()
            .chain(second.iter())
            .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
            .count();
        let tail_len = self.buf.len().saturating_sub(skip);
        let mut out = Vec::with_capacity(OUTPUT_OMITTED_PREFIX.len() + tail_len);
        out.extend_from_slice(OUTPUT_OMITTED_PREFIX.as_bytes());
        if skip < first.len() {
            out.extend_from_slice(&first[skip..]);
            out.extend_from_slice(second);
        } else {
            let second_skip = skip - first.len();
            if second_skip < second.len() {
                out.extend_from_slice(&second[second_skip..]);
            }
        }
        String::from_utf8(out)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    }
}

/// The app's own step while a conversation carries over from another model.
pub const HANDOFF: &str = "providerHandoff";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: String,
    pub output: String,
    pub state: ToolState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel: Option<tasks::Panel>,
    /// Descriptive provider/desktop metadata, separate from actual arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<serde_json::Value>,
}
impl ToolCall {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input: String::new(),
            output: String::new(),
            state: ToolState::Running,
            panel: None,
            display: None,
        }
    }
    pub fn is_compaction(&self) -> bool {
        self.name == "contextCompaction"
    }
    pub fn is_handoff(&self) -> bool {
        self.name == HANDOFF
    }
    /// Session milestones read as a status line rather than a tool step.
    pub fn is_milestone(&self) -> bool {
        self.is_compaction() || self.is_handoff()
    }
    pub fn append_output(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if delta.len() >= OUTPUT_LIMIT && (!self.output.is_empty() || delta.len() > OUTPUT_LIMIT) {
            let mut at = delta.len() - OUTPUT_LIMIT;
            while !delta.is_char_boundary(at) {
                at += 1;
            }
            let tail = &delta[at..];
            self.output.clear();
            self.output
                .reserve(OUTPUT_OMITTED_PREFIX.len() + tail.len());
            self.output.push_str(OUTPUT_OMITTED_PREFIX);
            self.output.push_str(tail);
            let max_cap = (OUTPUT_OMITTED_PREFIX.len() + OUTPUT_LIMIT) * 2;
            if self.output.capacity() > max_cap {
                self.output
                    .shrink_to(OUTPUT_OMITTED_PREFIX.len() + OUTPUT_LIMIT);
            }
            return;
        }
        self.output.push_str(delta);
        self.bound_output();
    }
    pub fn bound_output(&mut self) {
        // Keep a useful tail without retaining unbounded command output in the UI.
        let prefix = OUTPUT_OMITTED_PREFIX.len();
        if self.output.starts_with(OUTPUT_OMITTED_PREFIX) {
            if self.output.len() <= prefix + OUTPUT_LIMIT {
                return;
            }
            let mut at = self.output.len() - OUTPUT_LIMIT;
            while !self.output.is_char_boundary(at) {
                at += 1;
            }
            self.output.drain(prefix..at);
            if self.output.capacity() > (prefix + OUTPUT_LIMIT) * 2 {
                self.output.shrink_to(prefix + OUTPUT_LIMIT);
            }
            return;
        }
        if self.output.len() > OUTPUT_LIMIT {
            let mut at = self.output.len() - OUTPUT_LIMIT;
            while !self.output.is_char_boundary(at) {
                at += 1;
            }
            let tail = &self.output[at..];
            let mut bounded = String::with_capacity(prefix + tail.len());
            bounded.push_str(OUTPUT_OMITTED_PREFIX);
            bounded.push_str(tail);
            self.output = bounded;
        }
    }
    /// One of Monocode's own visual tools, under any provider's naming.
    pub fn visual_step(&self) -> Option<VisualStep> {
        visual_tool(&self.name)
    }
    pub fn summary(&self) -> (String, String) {
        match self.panel() {
            Some(tasks::Panel::Tasks(list)) => return ("Tasks".into(), list.progress()),
            Some(tasks::Panel::Agent(run)) => return ("Agent".into(), run.title().into()),
            None => {}
        }
        let shown = self.presentation();
        (shown.action, shown.target)
    }
}

impl ToolCall {
    /// Provider metadata affects display only. The persisted arguments stay intact.
    pub fn presentation(&self) -> ToolPresentation {
        presentation::present(self, None)
    }
    pub fn presentation_in(&self, cwd: Option<&str>) -> ToolPresentation {
        presentation::present(self, cwd)
    }
    /// Show the provider's actual input rather than the desktop adapter envelope.
    pub fn input_detail(&self) -> String {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&self.input) else {
            return self.input.clone();
        };
        let raw = if value["__desktop"].is_object() {
            value
                .get("rawInput")
                .filter(|raw| !raw.is_null())
                .unwrap_or(&value["__desktop"])
        } else {
            &value
        };
        raw.as_str().map(str::to_owned).unwrap_or_else(|| {
            serde_json::to_string_pretty(raw).unwrap_or_else(|_| self.input.clone())
        })
    }
}

/// Strip a recognized shell launcher for display without executing its script.
pub fn shell_command(command: &str) -> String {
    presentation::shell_command(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_ring_matches_bound_output_across_ten_thousand_lines_and_utf8_boundaries() {
        let mut ring = OutputRing::new(OUTPUT_LIMIT);
        let mut full = String::new();
        for i in 0..10_000 {
            let line = format!("line-{i:05} status=ok 🙂 中文输出 payload-0123456789abcdef\n");
            ring.push_str(&line);
            full.push_str(&line);
        }
        assert!(ring.is_truncated());
        assert_eq!(ring.len(), OUTPUT_LIMIT);
        let mut reference = ToolCall::new("ref", "Bash");
        reference.output = full;
        reference.bound_output();
        assert_eq!(ring.to_bounded_string(), reference.output);
        assert!(reference.output.starts_with(OUTPUT_OMITTED_PREFIX));
        assert!(reference.output.ends_with("payload-0123456789abcdef\n"));
        assert!(reference.output.contains("line-09999"));
        assert!(!reference.output.contains("line-00000"));
    }

    #[test]
    fn output_ring_handles_exact_limit_small_wraps_and_oversized_single_chunks() {
        let mut exact = OutputRing::new(8);
        exact.push_str("1234");
        exact.push_str("5678");
        assert!(!exact.is_truncated());
        assert_eq!(exact.to_bounded_string(), "12345678");

        exact.push_str("9");
        assert!(exact.is_truncated());
        assert_eq!(
            exact.to_bounded_string(),
            format!("{OUTPUT_OMITTED_PREFIX}23456789")
        );

        let mut utf8 = OutputRing::new(5);
        utf8.push_str("a🙂b");
        assert!(utf8.is_truncated());
        assert_eq!(
            utf8.to_bounded_string(),
            format!("{OUTPUT_OMITTED_PREFIX}🙂b")
        );

        let mut split = OutputRing::new(4);
        split.push_str("a🙂b");
        assert_eq!(
            split.to_bounded_string(),
            format!("{OUTPUT_OMITTED_PREFIX}b")
        );

        let mut resumed = OutputRing::from_existing(&exact.to_bounded_string(), 8);
        resumed.push_str("AB");
        assert_eq!(
            resumed.to_bounded_string(),
            format!("{OUTPUT_OMITTED_PREFIX}456789AB")
        );
    }

    #[test]
    fn tool_call_bound_output_is_idempotent_and_handles_large_append() {
        let mut call = ToolCall::new("t", "Bash");
        let giant = format!("{}tail-marker", "x".repeat(OUTPUT_LIMIT * 3));
        call.append_output(&giant);
        let first = call.output.clone();
        assert!(first.starts_with(OUTPUT_OMITTED_PREFIX));
        assert!(first.ends_with("tail-marker"));
        assert!(first.len() <= OUTPUT_OMITTED_PREFIX.len() + OUTPUT_LIMIT);
        call.bound_output();
        assert_eq!(call.output, first);
    }
}
