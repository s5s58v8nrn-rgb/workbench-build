//! Native provider transports, ported from Monocode's TS adapters.
//! Blocking work belongs to a worker; never call `run` from a render/input handler.
use crate::agent::{AccessMode, Approval, Control, Decision, Settings, TurnMetrics};
use crate::tool::{ToolCall, ToolState};
use crate::{process, transcript::snapshot_remainder};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

mod acp;
mod commands;
pub use commands::{
    compact, discover_commands, native_invocation, native_prompt, prepare_prompt, supports_compact,
    NativeCommand, NativeSubcommand,
};
mod attachments;
mod compaction;
pub(crate) mod devin;
mod discovery;
mod follow_up;
mod frames;
mod inbox;
mod kind;
mod lifecycle;
mod limits;
mod opencode;
mod parked;
mod pi;
pub fn configure_idle_agents(limit: usize) {
    parked::configure(limit);
    opencode::configure(limit);
}
pub fn keep_idle_agents(ids: Vec<i64>) {
    parked::keep(ids);
}
pub fn discard_worktree(path: &Path) {
    parked::discard_worktree(path);
    opencode::discard_worktree(path);
}
pub fn forget_session(kind: Kind, provider_id: &str, account_id: &str, cwd: &Path) {
    parked::forget_session(kind, provider_id, account_id, cwd);
    if kind == Kind::OpenCode {
        opencode::forget_session(provider_id, account_id, cwd);
    }
}
mod questions;
mod rewind;
mod tasks;
pub use rewind::{rewind_last_turn, supports_rewind, RewindError};
#[cfg(all(test, unix))]
mod text_tests;
pub use kind::Kind;

const BATCH_BYTES: usize = 64 * 1024;
const TICK: Duration = Duration::from_millis(16);
/// Streamed events reach the transcript at most this often. The app applies
/// them on a 30 Hz beat, so shorter batches only queue up behind it.
const EMIT: Duration = Duration::from_millis(33);
/// How long a quiet turn sleeps. Provider output, a Stop, an answer, a steer
/// and a published visual all end the wait at once; what remains for this
/// timer are request deadlines, which are counted in seconds.
const IDLE: Duration = Duration::from_millis(250);
/// The same without controls, where only the cancel flag can report a Stop.
const IDLE_POLLED: Duration = Duration::from_millis(100);
/// How long Stop waits for the provider to acknowledge its interrupt. A
/// provider that never answers is left to settle in the background
/// (`parked::settle_cancelled`) so the conversation does not stay "stopping".
const STOP_ACK_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(1500)
} else {
    Duration::from_secs(10)
};

#[derive(Clone, Debug)]
pub struct Request {
    pub kind: Kind,
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub prompt: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub settings: Settings,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Ready,
    Commands(Vec<NativeCommand>),
    FollowUp(crate::follow_up::Message),
    FollowUpFailed {
        id: String,
        error: String,
    },
    SessionId(String),
    TurnId(String),
    Model(String),
    Context {
        used: Option<u64>,
        window: Option<u64>,
    },
    Metrics(TurnMetrics),
    Approval(Approval),
    ApprovalResolved(String),
    Question(crate::agent::Question),
    QuestionResolved(String),
    BeginAssistant,
    Text(String),
    Reasoning(String),
    Tool(ToolCall),
    Status(String),
    /// What the turn still waits on after the provider yielded; empty clears it.
    Background(Vec<BackgroundTask>),
    /// Tools a provider runs out of sight of the transcript; each report
    /// replaces the last, and empty means none are running.
    ToolWaits(Vec<ToolWait>),
    UsageLimited(crate::usage::Limit),
    Interjection {
        text: String,
        custom_type: String,
        severity: Option<String>,
    },
    ConfigChanged {
        model: Option<String>,
        model_settings: HashMap<String, String>,
    },
    Done,
}

/// A tool a provider reports as running without sending a tool row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolWait {
    pub command: Option<String>,
    /// How much longer the report can be believed: the tool's own time limit.
    pub timeout: Duration,
}

/// Whether a shell command blocks on GitHub Actions. Only commands that say so
/// themselves count; a wrapper script is just a running tool.
pub fn waits_on_ci(command: &str) -> bool {
    let has = |part: &str| command.contains(part);
    has("gh run watch")
        || has("gh pr checks") && has("--watch")
        || (has("gh run view") || has("gh run list") || has("gh pr checks")) && has("sleep ")
}

/// A command or subagent left running after the provider yielded its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundTask {
    pub id: String,
    pub description: String,
    pub agent: bool,
    /// The shell command behind a backgrounded Bash call, when known.
    pub command: Option<String>,
    /// Unix milliseconds.
    pub started_at: u64,
}

fn codex_error(error: &Value, fallback: &str) -> String {
    let message = error["message"].as_str().unwrap_or(fallback);
    if error["codexErrorInfo"] == "usageLimitExceeded" {
        format!("Usage limit reached: {message}")
    } else {
        message.into()
    }
}

/// GUI apps may not inherit the login shell PATH. Try the same common user and
/// system install locations as harness.rs, plus Claude's versioned native install.
/// An explicit override wins and errors at launch rather than silently falling back.
pub fn resolve(kind: Kind) -> Option<PathBuf> {
    if let Some(path) = crate::cli::configured(kind) {
        return Some(path);
    }
    resolve_auto(kind)
}
pub fn resolve_auto(kind: Kind) -> Option<PathBuf> {
    let key = format!("MONOCODE_{}_BINARY", kind.id().to_uppercase());
    if let Some(path) = std::env::var_os(key).filter(|s| !s.is_empty()) {
        return Some(path.into());
    }
    let mut candidates: Vec<PathBuf> = Some(std::ffi::OsString::from(
        crate::scm::shell::gui_search_path(),
    ))
    .into_iter()
    .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
    .filter(|p| !p.as_os_str().is_empty())
    .map(|p| p.join(kind.binary_name()))
    .collect();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        for dir in kind.install_dirs().iter().copied().chain([
            ".local/bin",
            ".bun/bin",
            ".npm-global/bin",
            ".cargo/bin",
            "n/bin",
        ]) {
            candidates.push(home.join(dir).join(kind.binary_name()));
        }
        if kind == Kind::Claude {
            candidates.push(home.join(".claude/local/claude"));
            let dir = home.join(".local/share/claude/versions");
            let mut versions: Vec<_> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .collect();
            versions.sort_by_key(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .split('.')
                    .map(|s| s.parse::<u32>().unwrap_or(0))
                    .collect::<Vec<_>>()
            });
            candidates.extend(versions.into_iter().rev());
        }
        #[cfg(windows)]
        candidates.push(home.join("AppData/Roaming/npm").join(kind.binary_name()));
    }
    for dir in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/snap/bin",
    ] {
        candidates.push(Path::new(dir).join(kind.binary_name()));
    }
    if matches!(kind, Kind::Cursor | Kind::Pi) {
        let alias = if kind == Kind::Cursor {
            "agent"
        } else {
            "pi-coding-agent"
        };
        let paths: Vec<_> = candidates
            .iter()
            .filter_map(|p| p.parent().map(|dir| dir.join(alias)))
            .collect();
        candidates.extend(paths);
    }
    candidates.into_iter().find_map(|p| {
        #[cfg(windows)]
        for ext in ["exe", "cmd", "bat", "com"] {
            let candidate = p.with_extension(ext);
            if executable(&candidate) && discovery::matches(kind, &candidate) {
                return Some(candidate);
            }
        }
        (executable(&p) && discovery::matches(kind, &p)).then_some(p)
    })
}
fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// On resume, Claude Code replays a background-task notification from the
/// earlier session and answers it with an empty result before the real turn.
fn claude_turn_result(value: &Value) -> bool {
    value["type"] == "result"
        && !(value["origin"]["kind"] == "task-notification" && value["num_turns"] == 0)
}

fn write_json(out: &mut impl Write, value: Value) -> Result<(), String> {
    let mut frame = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
    frame.push(b'\n');
    out.write_all(&frame)
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}

/// Streaming partial input cap for Claude `input_json_delta` blocks.
/// Oversized inputs skip incremental preview accumulation and still arrive
/// intact on the final `assistant` `tool_use` frame.
const CLAUDE_PARTIAL_INPUT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Maximum completed tools retained in `Protocol::tools` during a long turn.
const MAX_COMPLETED_TOOLS: usize = 64;
/// Completed tools larger than this release their heap payload immediately
/// after emitting their terminal `Event::Tool` snapshot.
const COMPLETED_TOOL_KEEP_BYTES: usize = 1024;
/// Bounded memory of settled tool ids so late trailing updates never resurrect
/// an evicted completed tool.
const MAX_SETTLED_TOOL_IDS: usize = 4096;
/// Maximum active assistant-message deduplication buffers retained at once.
const MAX_EMITTED_ENTRIES: usize = 8;

struct ClaudeToolInput {
    id: String,
    partial: String,
    started: bool,
    depth: usize,
    in_string: bool,
    escaped: bool,
    invalid: bool,
    committed: bool,
    overflowed: bool,
}

impl ClaudeToolInput {
    fn new(id: String) -> Self {
        Self {
            id,
            partial: String::new(),
            started: false,
            depth: 0,
            in_string: false,
            escaped: false,
            invalid: false,
            committed: false,
            overflowed: false,
        }
    }

    /// Append one `input_json_delta` chunk and advance the structural scanner
    /// in O(chunk.len()). Returns true only when `partial` has just reached a
    /// structurally closed top-level JSON object ready for a single parse.
    fn push(&mut self, chunk: &str) -> bool {
        if chunk.is_empty() || self.committed || self.invalid || self.overflowed {
            return false;
        }
        if self.partial.len().saturating_add(chunk.len()) > CLAUDE_PARTIAL_INPUT_MAX_BYTES {
            self.overflowed = true;
            self.partial = String::new();
            return false;
        }
        self.partial.push_str(chunk);
        for &byte in chunk.as_bytes() {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            if !self.started {
                match byte {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    b'{' => {
                        self.started = true;
                        self.depth = 1;
                    }
                    _ => {
                        self.invalid = true;
                        self.partial = String::new();
                        return false;
                    }
                }
                continue;
            }
            if self.depth == 0 {
                if !matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
                    self.invalid = true;
                    self.partial = String::new();
                    return false;
                }
                continue;
            }
            match byte {
                b'"' => self.in_string = true,
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => self.depth -= 1,
                _ => {}
            }
        }
        !self.invalid && self.started && !self.in_string && self.depth == 0
    }
}

/// State machine is deliberately testable without spawning a provider.
struct Protocol {
    initialized: bool,
    compact: bool,
    command_probe: bool,
    compact_confirmed: bool,
    active_turn: Option<String>,
    previous_turn: Option<String>,
    interrupt_id: Option<String>,
    claude_prompt_sent: bool,
    claude_result_seen: bool,
    claude_usage_limit: Option<crate::usage::Limit>,
    codex_usage_limit: Option<crate::usage::Limit>,
    claude_resume_at: Option<Instant>,
    follow_up_ready: bool,
    steering: HashMap<String, follow_up::PendingSteer>,
    /// Steers whose acknowledgement deadline passed. A late answer still
    /// resolves them, and a retry of the same message re-adopts the original
    /// request instead of delivering the text twice.
    late_steering: HashMap<String, follow_up::PendingSteer>,
    request: Request,
    emitted: HashMap<String, String>,
    emitted_order: std::collections::VecDeque<String>,
    // Keep prefix fingerprints instead of completed or displaced message bodies.
    compact_text: HashMap<String, (usize, sha2::Sha256)>,
    compact_order: std::collections::VecDeque<String>,
    claude_message: usize,
    begun: bool,
    done: bool,
    tools: HashMap<String, ToolCall>,
    /// Ring buffers for tools receiving streaming output deltas.
    tool_outputs: HashMap<String, crate::tool::OutputRing>,
    /// Raw (pre-truncation) output byte count per tool for incremental batch accounting.
    tool_raw_output_lens: HashMap<String, usize>,
    /// When true (inside `run_operation`), streaming output deltas update
    /// `tool_outputs` in O(delta) and materialize once per emitted batch.
    defer_tool_output: bool,
    deferred_tool_deltas: Vec<(String, usize)>,
    completed_tool_order: std::collections::VecDeque<String>,
    settled_tools: std::collections::HashSet<String>,
    settled_tool_order: std::collections::VecDeque<String>,
    active_compaction: Option<String>,
    activities: tasks::Activities,
    /// Streaming tool input state, by content block index.
    claude_tools: HashMap<u64, ClaudeToolInput>,
    #[cfg(test)]
    claude_input_parse_attempts: usize,
    #[cfg(test)]
    claude_input_parsed_bytes: usize,
    text_key: Option<String>,
    approvals: HashMap<String, (Value, String, Value)>,
    metrics: TurnMetrics,
    usage_total: u64,
    acp: acp::State,
    pi: pi::State,
    probe: bool,
    catalog_result: Option<Value>,
    questions: HashMap<String, (Value, String, Value, crate::agent::Question)>,
    question_order: std::collections::VecDeque<String>,
    visible_question: Option<String>,
    async_question_items: std::collections::HashSet<String>,
    async_answers: HashMap<String, (Value, String, Value, crate::agent::Question)>,
}
impl Protocol {
    fn new(request: Request) -> Self {
        Self {
            request,
            initialized: false,
            compact: false,
            command_probe: false,
            compact_confirmed: false,
            active_turn: None,
            previous_turn: None,
            interrupt_id: None,
            claude_prompt_sent: false,
            claude_result_seen: false,
            claude_usage_limit: None,
            codex_usage_limit: None,
            claude_resume_at: None,
            follow_up_ready: false,
            steering: HashMap::new(),
            late_steering: HashMap::new(),
            emitted: HashMap::new(),
            emitted_order: Default::default(),
            compact_text: Default::default(),
            compact_order: Default::default(),
            claude_message: 0,
            begun: false,
            done: false,
            tools: HashMap::new(),
            tool_outputs: HashMap::new(),
            tool_raw_output_lens: HashMap::new(),
            defer_tool_output: false,
            deferred_tool_deltas: Vec::new(),
            completed_tool_order: Default::default(),
            settled_tools: Default::default(),
            settled_tool_order: Default::default(),
            active_compaction: None,
            activities: tasks::Activities::default(),
            claude_tools: HashMap::new(),
            #[cfg(test)]
            claude_input_parse_attempts: 0,
            #[cfg(test)]
            claude_input_parsed_bytes: 0,
            text_key: None,
            approvals: HashMap::new(),
            metrics: TurnMetrics::default(),
            usage_total: 0,
            acp: Default::default(),
            pi: Default::default(),
            probe: false,
            catalog_result: None,
            questions: HashMap::new(),
            question_order: Default::default(),
            visible_question: None,
            async_question_items: Default::default(),
            async_answers: HashMap::new(),
        }
    }
    pub(super) fn sync_tool_output(&mut self, id: &str) {
        if let Some(ring) = self.tool_outputs.get(id) {
            if let Some(tool) = self.tools.get_mut(id) {
                tool.output = ring.to_bounded_string();
            }
        }
    }
    fn materialize_tool(&mut self, id: &str) -> Option<ToolCall> {
        self.sync_tool_output(id);
        self.tools.get(id).cloned()
    }
    fn take_tool_raw_output_len(&mut self, id: &str, terminal: bool) -> Option<usize> {
        if terminal {
            self.tool_raw_output_lens.remove(id)
        } else {
            self.tool_raw_output_lens.get(id).copied()
        }
    }
    fn append_codex_output_delta(&mut self, id: &str, delta: &str, events: &mut Vec<Event>) {
        // The terminal snapshot may already have released its large payload.
        // A trailing delta must not turn that compact entry into a new tool.
        if !id.is_empty() && self.tool_is_settled(id) {
            return;
        }
        let is_new = !self.tools.contains_key(id);
        if delta.is_empty() && !is_new {
            return;
        }
        let tool = self
            .tools
            .entry(id.into())
            .or_insert_with(|| ToolCall::new(id, "commandExecution"));
        if !delta.is_empty() {
            let ring = self.tool_outputs.entry(id.into()).or_insert_with(|| {
                crate::tool::OutputRing::from_existing(&tool.output, crate::tool::OUTPUT_LIMIT)
            });
            ring.push_str(delta);
            if self.defer_tool_output && !is_new {
                self.deferred_tool_deltas.push((id.into(), delta.len()));
                return;
            }
            tool.output = ring.to_bounded_string();
        }
        let prev = self.tool_raw_output_lens.entry(id.into()).or_insert(0);
        *prev = prev.saturating_add(delta.len());
        events.push(Event::Tool(tool.clone()));
    }
    pub(super) fn tool_is_settled(&self, id: &str) -> bool {
        self.settled_tools.contains(id)
            || self
                .tools
                .get(id)
                .is_some_and(|tool| tool.state != ToolState::Running)
    }
    pub(super) fn finish_tool(&mut self, id: &str) {
        self.tool_outputs.remove(id);
        let keep_active = self.activities.background_calls.contains(id)
            || self.acp.background_tracks(id)
            || self.active_compaction.as_deref() == Some(id);
        if keep_active {
            return;
        }
        let Some(tool) = self.tools.get_mut(id) else {
            return;
        };
        if tool.state == ToolState::Running {
            return;
        }
        let is_agent = matches!(tool.panel, Some(crate::tool::tasks::Panel::Agent(_)));
        if tool.output.len() + tool.input.len() > COMPLETED_TOOL_KEEP_BYTES {
            tool.output = String::new();
            if !is_agent {
                tool.input = String::new();
                tool.display = None;
            }
        }
        if self.settled_tools.insert(id.to_owned()) {
            self.settled_tool_order.push_back(id.to_owned());
            while self.settled_tool_order.len() > MAX_SETTLED_TOOL_IDS {
                if let Some(oldest) = self.settled_tool_order.pop_front() {
                    self.settled_tools.remove(&oldest);
                }
            }
        }
        if !self
            .completed_tool_order
            .iter()
            .any(|existing| existing == id)
        {
            self.completed_tool_order.push_back(id.to_owned());
        }
        while self.completed_tool_order.len() > MAX_COMPLETED_TOOLS {
            let Some(oldest) = self.completed_tool_order.pop_front() else {
                break;
            };
            let can_evict = !self.activities.background_calls.contains(&oldest)
                && !self.acp.background_tracks(&oldest)
                && self
                    .tools
                    .get(&oldest)
                    .is_some_and(|tool| tool.state != ToolState::Running);
            if can_evict {
                self.tools.remove(&oldest);
                self.tool_outputs.remove(&oldest);
                self.tool_raw_output_lens.remove(&oldest);
                self.acp.forget_tool_kind(&oldest);
            }
        }
    }
    pub(super) fn finish_emitted(&mut self, key: &str) {
        use sha2::Digest;
        if let Some(body) = self.emitted.remove(key) {
            let mut hash = sha2::Sha256::new();
            hash.update(body.as_bytes());
            self.compact_text.insert(key.into(), (body.len(), hash));
            self.compact_order.push_back(key.into());
            if self.compact_order.len() > MAX_SETTLED_TOOL_IDS {
                if let Some(oldest) = self.compact_order.pop_front() {
                    self.compact_text.remove(&oldest);
                }
            }
        }
        self.emitted_order.retain(|existing| existing != key);
        if self.emitted.is_empty() {
            self.emitted = HashMap::new();
        }
    }
    pub(super) fn clear_emitted(&mut self) {
        self.emitted = HashMap::new();
        self.emitted_order.clear();
        self.compact_text.clear();
        self.compact_order.clear();
    }
    fn release_turn_caches(&mut self) {
        self.clear_emitted();
        self.emitted_order = std::collections::VecDeque::new();
        self.compact_text = HashMap::new();
        self.compact_order = std::collections::VecDeque::new();
        self.tools = HashMap::new();
        self.tool_outputs = HashMap::new();
        self.tool_raw_output_lens = HashMap::new();
        self.deferred_tool_deltas = Vec::new();
        self.completed_tool_order = std::collections::VecDeque::new();
        self.settled_tools = std::collections::HashSet::new();
        self.settled_tool_order = std::collections::VecDeque::new();
        self.active_compaction = None;
        self.activities = tasks::Activities::default();
        self.claude_tools = HashMap::new();
        self.approvals = HashMap::new();
        self.questions = HashMap::new();
        self.question_order = std::collections::VecDeque::new();
        self.visible_question = None;
        self.async_question_items = std::collections::HashSet::new();
        self.async_answers = HashMap::new();
        self.steering = HashMap::new();
        self.late_steering = HashMap::new();
        self.catalog_result = None;
        self.acp.release_turn_caches();
        self.pi.release_turn_caches();
    }
    fn text(&mut self, key: &str, text: &str, snapshot: bool, events: &mut Vec<Event>) {
        use sha2::Digest;
        if text.is_empty() {
            return;
        }
        let text = if let Some((len, hash)) = self.compact_text.get_mut(key) {
            let suffix = if snapshot
                && text.get(..*len).is_some_and(|prefix| {
                    sha2::Sha256::digest(prefix.as_bytes()) == hash.clone().finalize()
                }) {
                &text[*len..]
            } else {
                text
            };
            hash.update(suffix.as_bytes());
            *len += suffix.len();
            suffix
        } else {
            let is_new = !self.emitted.contains_key(key);
            let already = self.emitted.entry(key.to_owned()).or_default();
            let suffix = if snapshot {
                snapshot_remainder(already, text)
            } else {
                text
            };
            already.push_str(suffix);
            if is_new {
                self.emitted_order.push_back(key.to_owned());
                if self.emitted_order.len() > MAX_EMITTED_ENTRIES {
                    if let Some(oldest) = self.emitted_order.pop_front() {
                        self.finish_emitted(&oldest);
                    }
                }
            }
            suffix
        };
        if text.is_empty() {
            return;
        }
        let text = text.to_owned();
        if self.text_key.as_deref() != Some(key) {
            events.push(Event::BeginAssistant);
            self.begun = true;
            self.text_key = Some(key.to_owned());
        }
        events.push(Event::Text(text));
    }
    fn frame(&mut self, v: Value, stdin: &mut impl Write) -> Result<Vec<Event>, String> {
        if self.request.kind == Kind::Codex {
            // Codex requests its clock before thread/start may have replied.
            if v["method"] == "currentTime/read" && v.get("id").is_some() {
                write_json(
                    stdin,
                    json!({"id":v["id"],"result":{"currentTimeAt":crate::time::now_ms()/1000}}),
                )?;
                return Ok(Vec::new());
            }
            let turn = v["params"]["turnId"]
                .as_str()
                .or_else(|| v["params"]["turn"]["id"].as_str());
            if turn.is_some() && turn == self.previous_turn.as_deref() {
                return Ok(Vec::new());
            }
            if let Some(id) = v["id"].as_str() {
                if let Some((wire, kind, request, question)) = self.async_answers.remove(id) {
                    if let Some(error) = v.get("error").filter(|e| !e.is_null()) {
                        let message = codex_error(error, "Could not send your answer to Codex");
                        if error["codexErrorInfo"] == "usageLimitExceeded" {
                            self.codex_usage_limit = Some(crate::usage::Limit::default());
                        }
                        self.questions
                            .insert(question.id.clone(), (wire, kind, request, question.clone()));
                        self.visible_question = Some(question.id.clone());
                        return Ok(vec![Event::Status(message), Event::Question(question)]);
                    }
                    return Ok(vec![Event::QuestionResolved(question.id)]);
                }
                if id.starts_with("native-answer-") || id.starts_with("native-interrupt-") {
                    return Ok(Vec::new());
                }
            }
            let method = v["method"].as_str().unwrap_or("");
            if self.previous_turn.is_some()
                && self.active_turn.is_none()
                && method != "turn/started"
                && (method.starts_with("item/") || method.starts_with("turn/") || method == "error")
            {
                return Ok(Vec::new());
            }
        }
        if self.request.kind == Kind::Claude {
            if v["type"] == "control_cancel_request" {
                let id = v["request_id"].to_string();
                let mut events = Vec::new();
                if self.approvals.remove(&id).is_some() {
                    events.push(Event::ApprovalResolved(id.clone()));
                }
                if self.questions.remove(&id).is_some() {
                    if self.visible_question.as_deref() == Some(id.as_str()) {
                        self.visible_question = None;
                    }
                    events.push(Event::QuestionResolved(id));
                    events.extend(self.show_next_question());
                }
                return Ok(events);
            }
            if v["type"] == "control_response"
                || (v["type"] == "system"
                    && matches!(v["subtype"].as_str(), Some("init" | "initialized")))
            {
                self.claude_prompt(stdin)?;
            }
            let starts_message = v["parent_tool_use_id"].is_null()
                && (v["type"] == "assistant"
                    || (v["type"] == "stream_event" && v["event"]["type"] == "message_start")
                    || (v["type"] == "system" && v["subtype"] == "init"));
            if starts_message && self.claude_result_seen {
                self.claude_result_seen = false;
                self.claude_resume_at = None;
                self.text_key = None;
            }
        }
        let mut activity_events = Vec::new();
        if self.activity(&v, &mut activity_events) {
            return Ok(activity_events);
        }
        if let Some(events) = self.steer_response(&v, stdin) {
            return Ok(events);
        }
        let mut started_turn = None;
        if self.request.kind == Kind::Codex {
            if v["id"] == 2 {
                if let Some(id) = v["result"]["thread"]["id"].as_str() {
                    self.request.provider_id = Some(id.into());
                }
            }
            if v["method"] == "turn/started" || v["id"] == 3 {
                let turn = if v["id"] == 3 {
                    &v["result"]["turn"]
                } else {
                    &v["params"]["turn"]
                };
                if let Some(id) = turn["id"].as_str() {
                    if self.active_turn.as_deref() != Some(id) {
                        started_turn = Some(id.to_owned());
                    }
                    self.active_turn = Some(id.into());
                }
            }
        }
        if (self.request.kind == Kind::Claude && v["type"] == "system" && v["subtype"] == "init")
            || (matches!(self.request.kind, Kind::Pi | Kind::Omp) && v["type"] == "agent_start")
        {
            self.follow_up_ready = true;
        }
        let mut events = activity_events;
        if let Some(id) = started_turn {
            events.push(Event::TurnId(id));
        }
        if self.request.kind == Kind::Claude && v["type"] == "system" {
            if v["status"] == "compacting" {
                self.compaction(None, ToolState::Running, &mut events);
            } else if v["subtype"]
                .as_str()
                .is_some_and(|subtype| subtype.starts_with("compact"))
            {
                self.compaction(None, ToolState::Completed, &mut events);
            }
        }
        if let Some(commands) = self.command_updates(&v) {
            events.push(Event::Commands(commands));
        }
        if self.request.kind == Kind::Codex {
            self.codex_async_questions(&v, &mut events, stdin)?;
        }
        if self.compact
            && self.request.kind == Kind::Claude
            && v["type"] == "system"
            && v["subtype"]
                .as_str()
                .is_some_and(|s| s.starts_with("compact"))
        {
            self.compact_confirmed = true;
        }
        match self.request.kind {
            Kind::Codex => {
                if let Some(error) = v.get("error").filter(|e| !e.is_null()) {
                    let message = codex_error(error, "RPC request failed");
                    if error["codexErrorInfo"] == "usageLimitExceeded" {
                        self.codex_usage_limit = Some(crate::usage::Limit::default());
                    }
                    if v["id"] == 2
                        && self.request.provider_id.is_some()
                        && lifecycle::recoverable_codex_resume(&message)
                    {
                        if self.request.settings.mono.is_some() {
                            return Err("The saved Mono Codex context could not be resumed. Retry to keep its saved context.".into());
                        }
                        self.request.provider_id = None;
                        return self.frame(json!({"id":1,"result":{}}), stdin);
                    }
                    return Err(message);
                }
                match v["id"].as_u64() {
                    Some(1) if v.get("result").is_some() => {
                        if !self.initialized {
                            write_json(stdin, json!({"method":"initialized"}))?;
                            self.initialized = true;
                        }
                        let (policy, sandbox, sandbox_policy, reviewer) = self.codex_access();
                        let mut params = json!({"cwd":self.request.cwd,"approvalPolicy":policy,"sandbox":sandbox,"sandboxPolicy":sandbox_policy,"approvalsReviewer":reviewer,
                            "developerInstructions":format!("You are the coding agent in Monocode. Use the available tools to inspect and work in the supplied cwd. Do not ask the user to paste files or git output you can inspect yourself. Respect the selected access policy and request approval when required. {}", if self.request.settings.plan { "This is a planning turn: inspect and propose a plan without changing files." } else { "" })});
                        if let Some(instructions) = crate::visual_bridge::instructions(
                            &self.request.settings.environment,
                            false,
                        ) {
                            params["developerInstructions"] = format!(
                                "{}\n\n{instructions}",
                                params["developerInstructions"].as_str().unwrap_or_default()
                            )
                            .into();
                        }
                        if let Some(mono) = self
                            .request
                            .settings
                            .mono
                            .as_ref()
                            .filter(|_| !self.request.settings.text_only)
                        {
                            params["developerInstructions"] = format!(
                                "{}\n\n{}",
                                params["developerInstructions"].as_str().unwrap_or_default(),
                                crate::mono::instructions(&mono.mono, &mono.executable)
                            )
                            .into();
                        }
                        if self.request.settings.text_only {
                            params["ephemeral"] = true.into();
                            params["developerInstructions"] = "Answer the supplied text request directly. Do not call tools or inspect the workspace.".into();
                        }
                        if let Some(model) = &self.request.model {
                            params["model"] = model.clone().into();
                        }
                        if let Some(tier) = self
                            .request
                            .settings
                            .service_tier
                            .as_deref()
                            .filter(|tier| *tier != "default")
                        {
                            params["serviceTier"] = tier.into();
                        }
                        let method = if let Some(id) = &self.request.provider_id {
                            params["threadId"] = id.clone().into();
                            // The app already owns its transcript. Resume the
                            // provider context without serializing its history.
                            params["excludeTurns"] = true.into();
                            "thread/resume"
                        } else {
                            "thread/start"
                        };
                        write_json(stdin, json!({"id":2,"method":method,"params":params}))?;
                    }
                    Some(2) if v.get("result").is_some() => {
                        let id = v["result"]["thread"]["id"]
                            .as_str()
                            .ok_or("Codex returned no thread id")?;
                        events.push(Event::SessionId(id.into()));
                        if let Some(model) = v["result"]["model"].as_str() {
                            events.push(Event::Model(model.into()));
                        }
                        if self.compact {
                            write_json(
                                stdin,
                                json!({"id":3,"method":"thread/compact/start","params":{"threadId":id}}),
                            )?;
                            return Ok(events);
                        }
                        let (policy, _, sandbox, reviewer) = self.codex_access();
                        let mut params = json!({"threadId":id,"input":self.request.codex_input(),
                            "approvalPolicy":policy,"sandboxPolicy":sandbox,"approvalsReviewer":reviewer});
                        if let Some(effort) = &self.request.settings.effort {
                            params["effort"] = effort.clone().into();
                        }
                        if self.request.settings.fast {
                            params["serviceTier"] = "fast".into();
                        }
                        if let Some(tier) = self
                            .request
                            .settings
                            .service_tier
                            .as_deref()
                            .filter(|tier| *tier != "default")
                        {
                            params["serviceTier"] = tier.into();
                        }
                        if self.request.settings.plan {
                            params["sandboxPolicy"] = json!({"type":"readOnly"});
                            if self.request.settings.operator
                                || self.request.settings.operator_enabled
                                || self.request.settings.orchestrator
                            {
                                params["sandboxPolicy"]["networkAccess"] = true.into();
                            }
                            params["approvalPolicy"] = "never".into();
                        }
                        if let Some(model) = self
                            .request
                            .model
                            .as_deref()
                            .or_else(|| v["result"]["model"].as_str())
                        {
                            params["collaborationMode"] = json!({"mode": if self.request.settings.plan { "plan" } else { "default" }, "settings":{"model":model,"reasoning_effort":self.request.settings.effort,"developer_instructions":null}});
                        }
                        if let Some(model) = &self.request.model {
                            params["model"] = model.clone().into();
                        }
                        write_json(stdin, json!({"id":3,"method":"turn/start","params":params}))?;
                    }
                    _ => {}
                }
                let p = &v["params"];
                match v["method"].as_str().unwrap_or("") {
                    "thread/tokenUsage/updated" => {
                        let usage = &p["tokenUsage"];
                        events.push(Event::Context {
                            used: usage["last"]["totalTokens"].as_u64(),
                            window: usage["modelContextWindow"].as_u64().filter(|w| *w > 0),
                        });
                        let total = usage["total"]["totalTokens"].as_u64().unwrap_or(0);
                        if usage["last"].is_object() && (total == 0 || total != self.usage_total) {
                            self.usage_total = total;
                            let last = &usage["last"];
                            self.metrics.input_tokens += last["inputTokens"].as_u64().unwrap_or(0);
                            self.metrics.output_tokens +=
                                last["outputTokens"].as_u64().unwrap_or(0);
                            self.metrics.cache_read_tokens +=
                                last["cachedInputTokens"].as_u64().unwrap_or(0);
                            self.metrics.cache_write_tokens +=
                                last["cacheWriteInputTokens"].as_u64().unwrap_or(0);
                            if (last.get("cachedInputTokens").is_some()
                                || last.get("cacheWriteInputTokens").is_some())
                                && self.metrics.input_tokens > 0
                            {
                                self.metrics.cache_hit_percent = Some(
                                    self.metrics.cache_read_tokens as f64
                                        / (self.metrics.input_tokens
                                            + self.metrics.cache_write_tokens)
                                            as f64
                                        * 100.,
                                );
                            }
                            if self.metrics.reported() {
                                events.push(Event::Metrics(self.metrics));
                            }
                        }
                    }
                    "item/agentMessage/delta" => {
                        self.text(
                            p["itemId"].as_str().unwrap_or("assistant"),
                            p["delta"].as_str().unwrap_or(""),
                            false,
                            &mut events,
                        );
                    }
                    "item/completed" if p["item"]["type"] == "agentMessage" => {
                        let id = p["item"]["id"].as_str().unwrap_or("assistant");
                        self.text(
                            id,
                            p["item"]["text"].as_str().unwrap_or(""),
                            true,
                            &mut events,
                        );
                        self.finish_emitted(id);
                    }
                    "item/started" if p["item"]["type"] == "agentMessage" => {}
                    "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                        events.push(Event::Reasoning(p["delta"].as_str().unwrap_or("").into()));
                        events.push(Event::Status("Thinking…".into()));
                    }
                    "item/started" | "item/completed" => {
                        self.codex_tool(&p["item"], v["method"] == "item/completed", &mut events)
                    }
                    "thread/compacted" if self.active_compaction.is_some() => {
                        self.compaction(None, ToolState::Completed, &mut events);
                    }
                    "item/commandExecution/outputDelta" => {
                        let id = p["itemId"].as_str().unwrap_or("");
                        let delta = p["delta"].as_str().unwrap_or("");
                        self.append_codex_output_delta(id, delta, &mut events);
                    }
                    "turn/completed" | "turn/aborted" => {
                        let status = p["turn"]["status"].as_str().unwrap_or("completed");
                        if status == "failed" {
                            if p["turn"]["error"]["codexErrorInfo"] == "usageLimitExceeded" {
                                self.codex_usage_limit = Some(crate::usage::Limit::default());
                            }
                            return Err(codex_error(&p["turn"]["error"], "Codex turn failed"));
                        }
                        let interrupted =
                            matches!(status, "interrupted" | "cancelled" | "canceled")
                                || v["method"] == "turn/aborted";
                        for item in p["turn"]["items"].as_array().into_iter().flatten() {
                            if interrupted && item["type"] == "contextCompaction" {
                                // An aborted turn can include its unfinished
                                // compaction item in the final snapshot.
                                continue;
                            }
                            if item["id"]
                                .as_str()
                                .is_some_and(|id| self.tool_is_settled(id))
                            {
                                continue;
                            }
                            self.codex_tool(item, true, &mut events);
                        }
                        if interrupted {
                            for tool in self
                                .tools
                                .values_mut()
                                .filter(|tool| tool.state == ToolState::Running)
                            {
                                if let Some(ring) = self.tool_outputs.remove(&tool.id) {
                                    tool.output = ring.to_bounded_string();
                                }
                                tool.state = ToolState::Cancelled;
                                events.push(Event::Tool(tool.clone()));
                            }
                        }
                        events.push(Event::Done);
                        self.done = true;
                    }
                    "error" if p["willRetry"] != true => {
                        if p["error"]["codexErrorInfo"] == "usageLimitExceeded" {
                            self.codex_usage_limit = Some(crate::usage::Limit::default());
                        }
                        return Err(codex_error(&p["error"], "Codex stream error"));
                    }
                    "error" => {
                        events.push(Event::Status(codex_error(
                            &p["error"],
                            "Codex is reconnecting…",
                        )));
                    }
                    "mcpServer/elicitation/request" => {
                        self.codex_elicitation(v["id"].clone(), p.clone(), &mut events, stdin)?
                    }
                    "item/tool/requestUserInput" => {
                        self.question(v["id"].clone(), "codex", p.clone(), &mut events, stdin)?
                    }
                    method
                        if v.get("id").is_some()
                            && (method.ends_with("/requestApproval")
                                || matches!(
                                    method,
                                    "execCommandApproval" | "applyPatchApproval"
                                )) =>
                    {
                        let detail = p["command"]
                            .as_str()
                            .or(p["reason"].as_str())
                            .map(str::to_owned)
                            .unwrap_or_default();
                        self.approval(
                            v["id"].clone(),
                            method,
                            p.clone(),
                            detail,
                            stdin,
                            &mut events,
                        )?;
                    }
                    method if v.get("id").is_some() && !method.is_empty() => {
                        // No approval UX in this gate: resolve every server request promptly.
                        write_json(
                            stdin,
                            json!({"id":v["id"],"error":{"code":-32601,"message":format!("Unsupported method: {method}")}}),
                        )?;
                        events.push(Event::Status(format!(
                            "Unsupported Codex request: {method}"
                        )));
                    }
                    _ => {}
                }
            }
            Kind::Claude => {
                if let Some(id) = v["session_id"].as_str() {
                    events.push(Event::SessionId(id.into()));
                }
                if let Some(model) = v["model"].as_str().filter(|_| v["type"] == "system") {
                    events.push(Event::Model(model.into()));
                }
                match v["type"].as_str().unwrap_or("") {
                    "rate_limit_event" if v["parent_tool_use_id"].is_null() => {
                        self.claude_usage_limit =
                            crate::usage::Limit::from_claude_info(&v["rate_limit_info"]);
                    }
                    "control_response" if v["response"]["request_id"] == "native-init" => {
                        self.claude_prompt(stdin)?;
                    }
                    "stream_event" => {
                        let e = &v["event"];
                        if e["type"] == "message_start" {
                            self.claude_message += 1;
                            self.claude_tools = HashMap::new();
                            self.clear_emitted();
                        }
                        if e["type"] == "content_block_start"
                            && e["content_block"]["type"] == "tool_use"
                        {
                            let block = &e["content_block"];
                            let id = block["id"].as_str().unwrap_or("");
                            let tool = ToolCall::new(id, block["name"].as_str().unwrap_or("Tool"));
                            self.claude_tools.insert(
                                e["index"].as_u64().unwrap_or(0),
                                ClaudeToolInput::new(id.into()),
                            );
                            self.tools.insert(id.into(), tool.clone());
                            events.push(Event::Tool(tool));
                        }
                        if e["type"] == "content_block_delta"
                            && e["delta"]["type"] == "input_json_delta"
                        {
                            // Track JSON object structure incrementally so full
                            // parsing only runs once the top-level object closes.
                            if let Some(state) =
                                self.claude_tools.get_mut(&e["index"].as_u64().unwrap_or(0))
                            {
                                let chunk = e["delta"]["partial_json"].as_str().unwrap_or("");
                                if state.push(chunk) {
                                    #[cfg(test)]
                                    {
                                        self.claude_input_parse_attempts += 1;
                                        self.claude_input_parsed_bytes += state.partial.len();
                                    }
                                    let parsed = serde_json::from_str::<Value>(&state.partial)
                                        .is_ok_and(|value| value.is_object());
                                    if parsed {
                                        state.committed = true;
                                        let input = std::mem::take(&mut state.partial);
                                        if let Some(tool) = self.tools.get_mut(state.id.as_str()) {
                                            tool.input = input;
                                            events.push(Event::Tool(tool.clone()));
                                        }
                                    } else {
                                        state.invalid = true;
                                        state.partial = String::new();
                                    }
                                }
                            }
                        }
                        if e["type"] == "content_block_stop" {
                            if let Some(index) = e["index"].as_u64() {
                                self.claude_tools.remove(&index);
                            }
                        }
                        if e["type"] == "content_block_delta"
                            && e["delta"]["type"] == "thinking_delta"
                        {
                            events.push(Event::Reasoning(
                                e["delta"]["thinking"].as_str().unwrap_or("").into(),
                            ));
                        }
                        if e["type"] == "content_block_delta" && e["delta"]["type"] == "text_delta"
                        {
                            self.text(
                                &self.claude_message.to_string(),
                                e["delta"]["text"].as_str().unwrap_or(""),
                                false,
                                &mut events,
                            );
                        }
                    }
                    "assistant" => {
                        if let Some(error) = v["error"].as_str() {
                            return Err(self.claude_error(error, &v));
                        }
                        if v["parent_tool_use_id"].is_null() {
                            if let Some(used) = crate::context::claude_used(&v["message"]["usage"])
                            {
                                events.push(Event::Context {
                                    used: Some(used),
                                    window: None,
                                });
                            }
                        }
                        for block in v["message"]["content"].as_array().into_iter().flatten() {
                            if block["type"] == "tool_use" {
                                let id = block["id"].as_str().unwrap_or("");
                                self.claude_tools.retain(|_, state| state.id != id);
                                let tool = self.tools.entry(id.into()).or_insert_with(|| {
                                    ToolCall::new(id, block["name"].as_str().unwrap_or("Tool"))
                                });
                                tool.input = serde_json::to_string_pretty(&block["input"])
                                    .unwrap_or_default();
                                tool.refresh_agent_input();
                                events.push(Event::Tool(tool.clone()));
                            }
                        }
                        let text = v["message"]["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|b| b["type"] == "text")
                            .filter_map(|b| b["text"].as_str())
                            .collect::<String>();
                        self.text(&self.claude_message.to_string(), &text, true, &mut events);
                    }
                    "user" => {
                        for block in v["message"]["content"].as_array().into_iter().flatten() {
                            if block["type"] == "tool_result" {
                                // A background Agent's launch receipt is not its final report.
                                if block["is_error"] != true
                                    && block["tool_use_id"].as_str().is_some_and(|id| {
                                        self.activities.background_calls.contains(id)
                                    })
                                {
                                    continue;
                                }
                                let finished_id = if let Some(tool) = block["tool_use_id"]
                                    .as_str()
                                    .and_then(|id| self.tools.get_mut(id))
                                {
                                    tool.output = block["content"]
                                        .as_str()
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| {
                                            block["content"]
                                                .as_array()
                                                .into_iter()
                                                .flatten()
                                                .filter_map(|b| b["text"].as_str())
                                                .collect::<Vec<_>>()
                                                .join("\n")
                                        });
                                    self.tool_raw_output_lens
                                        .insert(tool.id.clone(), tool.output.len());
                                    tool.bound_output();
                                    tool.state = if block["is_error"] == true {
                                        ToolState::Failed
                                    } else {
                                        ToolState::Completed
                                    };
                                    events.push(Event::Tool(tool.clone()));
                                    Some(tool.id.clone())
                                } else {
                                    None
                                };
                                if let Some(id) = finished_id {
                                    self.finish_tool(&id);
                                }
                            }
                        }
                    }
                    "result" if claude_turn_result(&v) => {
                        if self.compact && !self.compact_confirmed && v["is_error"] != true {
                            return Err("Claude Code did not confirm context compaction".into());
                        }
                        let usage = &v["usage"];
                        let input = usage["input_tokens"].as_u64().unwrap_or(0);
                        let output = usage["output_tokens"].as_u64().unwrap_or(0);
                        let read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
                        let write = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                        let metrics = TurnMetrics {
                            input_tokens: input,
                            output_tokens: output,
                            cache_read_tokens: read,
                            cache_write_tokens: write,
                            cache_hit_percent: ((usage.get("cache_read_input_tokens").is_some()
                                || usage.get("cache_creation_input_tokens").is_some())
                                && input + read + write > 0)
                                .then(|| read as f64 / (input + read + write) as f64 * 100.),
                        };
                        if metrics.reported() {
                            events.push(Event::Metrics(metrics));
                        }
                        let last = v["usage"]["iterations"]
                            .as_array()
                            .and_then(|iterations| iterations.last())
                            .unwrap_or(&v["usage"]);
                        let used = crate::context::claude_used(last);
                        let window = v["modelUsage"]
                            .as_object()
                            .into_iter()
                            .flat_map(|models| models.values())
                            .filter_map(|model| model["contextWindow"].as_u64())
                            .filter(|w| *w > 0)
                            .max();
                        if used.is_some() || window.is_some() {
                            events.push(Event::Context { used, window });
                        }
                        if v["is_error"] == true {
                            let error = v["result"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| v["errors"].to_string());
                            return Err(self.claude_error(&error, &v));
                        }
                        // Some versions omit partial/assistant frames in simple turns.
                        if !self.begun {
                            self.text(
                                &self.claude_message.to_string(),
                                v["result"].as_str().unwrap_or(""),
                                true,
                                &mut events,
                            );
                        }
                        self.claude_result_seen = true;
                        if self.activities.claude_background.is_empty()
                            && self.activities.claude_pending.is_empty()
                            && self.claude_resume_at.is_none()
                        {
                            self.clear_emitted();
                            events.push(Event::Done);
                            self.done = true;
                        } else {
                            events.push(Event::Status("Waiting for background tasks…".into()));
                        }
                    }
                    // A limit reported for the replay must not carry over to the real turn.
                    "result" => self.claude_usage_limit = None,
                    "control_request" => {
                        let request = &v["request"];
                        if request["subtype"] == "can_use_tool" {
                            if request["tool_name"] == "AskUserQuestion" {
                                self.question(
                                    v["request_id"].clone(),
                                    "claude",
                                    request.clone(),
                                    &mut events,
                                    stdin,
                                )?;
                                return Ok(events);
                            }
                            let detail =
                                serde_json::to_string_pretty(&request["input"]).unwrap_or_default();
                            self.approval(
                                v["request_id"].clone(),
                                "claude",
                                request.clone(),
                                detail,
                                stdin,
                                &mut events,
                            )?;
                        } else {
                            write_json(
                                stdin,
                                json!({"type":"control_response","response":{"subtype":"error","request_id":v["request_id"],"error":"Unsupported host request"}}),
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            kind if kind.is_pi() => events.extend(self.pi_frame(v, stdin)?),
            _ => events.extend(self.acp_frame(v, stdin)?),
        }
        Ok(events)
    }
    fn approval(
        &mut self,
        wire: Value,
        kind: &str,
        request: Value,
        detail: String,
        stdin: &mut impl Write,
        events: &mut Vec<Event>,
    ) -> Result<(), String> {
        let id = wire.to_string();
        let title = if kind == "claude" {
            format!("Allow {}?", request["tool_name"].as_str().unwrap_or("tool"))
        } else if kind.contains("fileChange") || kind == "applyPatchApproval" {
            "Allow file changes?".into()
        } else if kind.contains("permissions") {
            "Allow additional permissions?".into()
        } else {
            "Allow this command?".into()
        };
        if let Some(id) = request["itemId"].as_str() {
            self.sync_tool_output(id);
        }
        let mut detail =
            if let Some(tool) = request["itemId"].as_str().and_then(|id| self.tools.get(id)) {
                let detail = if detail.is_empty() {
                    tool.summary().1
                } else {
                    detail
                };
                if tool.output.is_empty() {
                    detail
                } else {
                    format!("{detail}\n\n{}", tool.output)
                }
            } else {
                detail
            };
        if detail.is_empty() {
            detail = request
                .get("permissions")
                .and_then(|p| serde_json::to_string_pretty(p).ok())
                .unwrap_or_else(|| "The agent is requesting permission to continue.".into());
        }
        self.approvals
            .insert(id.clone(), (wire, kind.into(), request));
        if self.request.settings.plan || self.request.settings.access == AccessMode::ReadOnly {
            return self.respond(
                Control {
                    id,
                    decision: Decision::Deny,
                },
                stdin,
            );
        }
        let file_change = kind.contains("fileChange") || kind == "applyPatchApproval";
        let permissions = kind.contains("permissions");
        if self.request.settings.access == AccessMode::FullAccess
            || (self.request.kind == Kind::Codex
                && self.request.settings.access == AccessMode::AutoAcceptEdits
                && file_change)
            || (self.request.kind == Kind::Codex
                && permissions
                && matches!(
                    self.request.settings.access,
                    AccessMode::Auto | AccessMode::AutoAcceptEdits
                ))
        {
            return self.respond(
                Control {
                    id,
                    decision: Decision::Allow,
                },
                stdin,
            );
        }
        events.push(Event::Approval(Approval {
            id,
            title,
            detail,
            can_remember: self.request.kind != Kind::Codex && !file_change,
        }));
        Ok(())
    }
    fn respond(&mut self, control: Control, stdin: &mut impl Write) -> Result<(), String> {
        if matches!(control.decision, Decision::KeepOpen) {
            if let Some((_, _, _, question)) = self.questions.get_mut(&control.id) {
                question.auto_resolve_at = None;
            }
            return Ok(());
        }
        if let Some((wire, kind, request, mut question)) = self.questions.remove(&control.id) {
            if self.visible_question.as_deref() == Some(control.id.as_str()) {
                self.visible_question = None;
            }
            if kind == "codex-async" {
                if let Decision::Answer(answers) = &control.decision {
                    let text = question
                        .items
                        .iter()
                        .zip(answers)
                        .filter(|(_, a)| !a.is_empty())
                        .map(|(q, a)| format!("{}\n{}", q.prompt, a.join("\n")))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    if !text.is_empty() && request["turnId"].as_str() == self.active_turn.as_deref()
                    {
                        question.auto_resolve_at = None;
                        let id = format!("native-answer-{}-{}", question.id, crate::time::now_ms());
                        write_json(
                            stdin,
                            json!({"id":id,"method":"turn/steer","params":{"threadId":request["threadId"],"expectedTurnId":request["turnId"],"input":[{"type":"text","text":text}]}}),
                        )?;
                        self.async_answers
                            .insert(id, (wire, kind, request, question));
                    }
                }
                return Ok(());
            }
            return questions::respond(stdin, wire, &kind, &request, &question, control.decision);
        }
        let Some((wire, kind, request)) = self.approvals.remove(&control.id) else {
            return Ok(());
        };
        let allow = matches!(control.decision, Decision::Allow | Decision::Session);
        let session = matches!(control.decision, Decision::Session);
        if kind == "acp" {
            return acp::respond(stdin, wire, &request, control.decision);
        }
        if kind == "codex-mcp" {
            return write_json(
                stdin,
                json!({"id":wire,"result":{"action":if allow {"accept"} else {"decline"},"content":if allow {request["nativeContent"].clone()} else {Value::Null},"_meta":null}}),
            );
        }
        if kind == "pi" {
            return write_json(
                stdin,
                json!({"type":"extension_ui_response","id":wire,"confirmed":allow,"cancelled":!allow}),
            );
        }
        if kind == "claude" {
            let mut response = if allow {
                json!({"behavior":"allow","updatedInput":request["input"]})
            } else {
                json!({"behavior":"deny","message":"Denied by the user"})
            };
            if session && allow {
                if let Some(suggestions) = request.get("permission_suggestions") {
                    response["updatedPermissions"] = suggestions.clone();
                }
            }
            write_json(
                stdin,
                json!({"type":"control_response","response":{"subtype":"success","request_id":wire,"response":response}}),
            )
        } else {
            let result = if kind.contains("permissions") {
                json!({"permissions": if allow { request["permissions"].clone() } else { json!({}) }, "scope":if self.request.settings.access == AccessMode::FullAccess { "session" } else { "turn" }})
            } else if kind == "execCommandApproval" || kind == "applyPatchApproval" {
                json!({"decision":if !allow { "denied" } else if session { "approved_for_session" } else { "approved" }})
            } else {
                json!({"decision":if !allow { "decline" } else { "accept" }})
            };
            write_json(stdin, json!({"id":wire,"result":result}))
        }
    }
    fn codex_tool(&mut self, item: &Value, completed: bool, events: &mut Vec<Event>) {
        let name = item["type"].as_str().unwrap_or("");
        if name == "contextCompaction" {
            self.compaction(
                item["id"].as_str(),
                if completed {
                    ToolState::Completed
                } else {
                    ToolState::Running
                },
                events,
            );
            return;
        }
        if !matches!(
            name,
            "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch" | "dynamicToolCall"
        ) {
            return;
        }
        let id = item["id"].as_str().unwrap_or("");
        let tool = self
            .tools
            .entry(id.into())
            .or_insert_with(|| ToolCall::new(id, name));
        tool.name = item["tool"].as_str().unwrap_or(name).to_owned();
        if name == "mcpToolCall" {
            tool.name = format!("{}:{}", item["server"].as_str().unwrap_or("mcp"), tool.name);
        }
        let previous_input = tool.input.clone();
        tool.input = item["command"]
            .as_str()
            .or_else(|| item["query"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                serde_json::to_string_pretty(
                    item.get("arguments")
                        .or_else(|| item.get("changes"))
                        .unwrap_or(&Value::Null),
                )
                .unwrap_or_default()
            });
        if name == "commandExecution" {
            // Keep argv and parsed provider metadata intact. Presentation unwraps
            // recognized launchers without changing the recorded execution.
            let previous = serde_json::from_str::<Value>(&previous_input).ok();
            let mut input = previous
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            for field in [
                "command",
                "commandActions",
                "parsed_cmd",
                "parsedCmd",
                "cwd",
                "exitCode",
                "durationMs",
            ] {
                if let Some(value) = item.get(field) {
                    input[field] = value.clone();
                }
            }
            tool.input = input.to_string();
        }
        if let Some(changes) = item["changes"].as_array().filter(|_| name == "fileChange") {
            self.tool_outputs.remove(id);
            tool.input = json!({
                "path": changes.first().and_then(|c| c["path"].as_str()).unwrap_or("Files"),
                "paths": changes.iter().filter_map(|c| c["path"].as_str()).collect::<Vec<_>>(),
            })
            .to_string();
            tool.output = changes
                .iter()
                .map(|c| {
                    format!(
                        "{}\n{}",
                        c["path"].as_str().unwrap_or(""),
                        c["diff"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.tool_raw_output_lens
                .insert(id.into(), tool.output.len());
        }
        if let Some(output) = item["aggregatedOutput"]
            .as_str()
            .or_else(|| item["output"].as_str())
        {
            self.tool_outputs.remove(id);
            self.tool_raw_output_lens.insert(id.into(), output.len());
            tool.output = output.to_owned();
        } else if let Some(result) = item.get("result") {
            self.tool_outputs.remove(id);
            let formatted = serde_json::to_string_pretty(result).unwrap_or_default();
            self.tool_raw_output_lens.insert(id.into(), formatted.len());
            tool.output = formatted;
        } else if let Some(ring) = self.tool_outputs.get(id) {
            tool.output = ring.to_bounded_string();
        }
        tool.bound_output();
        tool.state = match item["status"].as_str().unwrap_or(if completed {
            "completed"
        } else {
            "inProgress"
        }) {
            "completed" => ToolState::Completed,
            "failed" | "declined" => ToolState::Failed,
            "cancelled" | "canceled" | "interrupted" | "aborted" => ToolState::Cancelled,
            _ => ToolState::Running,
        };
        if item["exitCode"].as_i64().is_some_and(|code| code != 0) {
            tool.state = ToolState::Failed;
        }
        let settled = tool.state != ToolState::Running;
        events.push(Event::Tool(tool.clone()));
        if settled {
            self.finish_tool(id);
        }
    }
}

/// Stream at bounded memory cost. `emit` implements backpressure and must observe
/// cancellation while waiting for the viewport. Errors are returned after reaping.
pub fn run(
    request: Request,
    cancel: Arc<AtomicBool>,
    emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<(), String> {
    run_with_controls(request, cancel, None, || Ok(()), emit)
}
/// Start the transport in parallel with caller preparation. The barrier runs
/// before either a warm or a fresh transport can receive a turn or controls.
pub fn run_with_controls(
    request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<mpsc::Receiver<Control>>,
    before_prompt: impl FnOnce() -> Result<(), String>,
    emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<(), String> {
    run_operation(request, cancel, controls, false, false, false, before_prompt, emit).map(|_| ())
}

/// A bounded, separate conversation for titles and other background text work.
/// Never resume the user's conversation or inherit its app capabilities/tools.
pub fn run_text(mut request: Request, cancel: Arc<AtomicBool>) -> Result<String, String> {
    request.provider_id = None;
    request.settings = Settings {
        account: request.settings.account.clone(),
        text_only: true,
        access: AccessMode::ReadOnly,
        effort: (request.kind == Kind::Codex).then(|| "low".into()),
        ..Default::default()
    };
    let mut output = String::new();
    run(request, cancel, |events| {
        for event in events {
            match event {
                Event::Text(text) if output.len() + text.len() <= 64 * 1024 => {
                    output.push_str(&text)
                }
                Event::Text(_) => return Err("Background text response exceeded its limit".into()),
                Event::Tool(tool) if tool.is_compaction() => {}
                Event::Tool(_) | Event::Approval(_) | Event::Question(_) => {
                    return Err(
                        "Background text request attempted to use tools or request input".into(),
                    );
                }
                _ => {}
            }
        }
        Ok(())
    })?;
    Ok(output)
}

pub(crate) fn catalog_for(kind: Kind, account: crate::accounts::Profile) -> Result<Value, String> {
    let binary = resolve(kind).ok_or_else(|| kind.unavailable_hint())?;
    let cwd = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or(std::env::current_dir().map_err(|e| e.to_string())?);
    run_process(
        Request {
            kind,
            binary,
            cwd,
            prompt: String::new(),
            provider_id: None,
            model: None,
            settings: Settings {
                account,
                access: AccessMode::ReadOnly,
                ..Default::default()
            },
        },
        Arc::new(AtomicBool::new(false)),
        None,
        true,
        |_| Ok(()),
    )?
    .ok_or_else(|| format!("{} returned no model catalog", kind.label()))
}

fn run_process(
    request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<mpsc::Receiver<Control>>,
    probe: bool,
    emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<Option<Value>, String> {
    run_operation(request, cancel, controls, probe, false, false, || Ok(()), emit)
}

/// Batches provider events within a flush window, coalescing updates for the
/// same tool in first-seen order and charging incremental bytes instead of
/// recounting full 64 KiB tool snapshots.
struct EventBatch {
    events: Vec<Event>,
    tool_slots: HashMap<String, usize>,
    dirty_tools: HashMap<String, usize>,
    seen_tool_sizes: HashMap<String, (usize, usize)>,
    pending_bytes: usize,
    urgent: bool,
}

impl EventBatch {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            tool_slots: HashMap::new(),
            dirty_tools: HashMap::new(),
            seen_tool_sizes: HashMap::new(),
            pending_bytes: 0,
            urgent: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    fn should_flush(&self, last_emit: Instant, done: bool) -> bool {
        !self.events.is_empty()
            && (done
                || self.urgent
                || self.pending_bytes >= BATCH_BYTES
                || last_emit.elapsed() >= EMIT)
    }

    fn push(&mut self, event: Event, raw_output_len: Option<usize>) {
        match &event {
            Event::Approval(_)
            | Event::ApprovalResolved(_)
            | Event::Question(_)
            | Event::QuestionResolved(_)
            | Event::Ready
            | Event::Done => {
                self.urgent = true;
            }
            _ => {}
        }
        match event {
            Event::Tool(tool) => {
                let id = tool.id.clone();
                let is_compaction = tool.is_compaction();
                let terminal = tool.state != ToolState::Running;
                let input_len = tool.input.len();
                let output_metric = raw_output_len
                    .unwrap_or(tool.output.len())
                    .max(tool.output.len());
                let delta_bytes = match self.seen_tool_sizes.get(&id).copied() {
                    None => input_len + tool.output.len().min(BATCH_BYTES),
                    Some((prev_input, prev_output)) => {
                        let input_delta = input_len.saturating_sub(prev_input);
                        let output_delta =
                            output_metric.saturating_sub(prev_output).min(BATCH_BYTES);
                        let added = input_delta + output_delta;
                        if added == 0 {
                            64
                        } else {
                            added
                        }
                    }
                };
                if terminal {
                    self.seen_tool_sizes.remove(&id);
                } else {
                    self.seen_tool_sizes
                        .insert(id.clone(), (input_len, output_metric));
                }
                self.pending_bytes = self.pending_bytes.saturating_add(delta_bytes);
                if !is_compaction {
                    if let Some(&slot) = self.tool_slots.get(&id) {
                        self.events[slot] = Event::Tool(tool);
                        self.dirty_tools.remove(&id);
                        return;
                    }
                }
                let slot = self.events.len();
                self.events.push(Event::Tool(tool));
                if !is_compaction {
                    self.tool_slots.insert(id.clone(), slot);
                    self.dirty_tools.remove(&id);
                }
            }
            other => {
                let bytes = match &other {
                    Event::Text(text) | Event::Reasoning(text) | Event::Status(text) => text.len(),
                    Event::Approval(approval) => approval.detail.len(),
                    Event::Question(question) => {
                        question.items.iter().map(|q| q.prompt.len()).sum()
                    }
                    _ => 64,
                };
                self.pending_bytes = self.pending_bytes.saturating_add(bytes);
                self.events.push(other);
            }
        }
    }

    fn extend(&mut self, events: Vec<Event>, protocol: &mut Protocol) {
        for event in events {
            let raw = match &event {
                Event::Tool(tool) => {
                    protocol.take_tool_raw_output_len(&tool.id, tool.state != ToolState::Running)
                }
                _ => None,
            };
            self.push(event, raw);
        }
    }

    fn record_tool_delta(&mut self, id: String, delta_bytes: usize, input_len: usize) {
        let entry = self
            .seen_tool_sizes
            .entry(id.clone())
            .or_insert((input_len, 0));
        entry.0 = entry.0.max(input_len);
        entry.1 = entry.1.saturating_add(delta_bytes);
        self.pending_bytes = self.pending_bytes.saturating_add(delta_bytes.max(1));
        let slot = match self.tool_slots.get(&id).copied() {
            Some(slot) => slot,
            None => {
                let slot = self.events.len();
                self.events.push(Event::Tool(ToolCall::new(&id, "")));
                self.tool_slots.insert(id.clone(), slot);
                slot
            }
        };
        self.dirty_tools.insert(id, slot);
    }

    fn take_for_emit(&mut self, protocol: &mut Protocol) -> Vec<Event> {
        let dirty = std::mem::take(&mut self.dirty_tools);
        for (id, slot) in dirty {
            if let Some(tool) = protocol.materialize_tool(&id) {
                self.events[slot] = Event::Tool(tool);
            }
        }
        self.tool_slots.clear();
        self.pending_bytes = 0;
        self.urgent = false;
        std::mem::take(&mut self.events)
    }
}

const CONTROL_QUEUE: usize = 16;

/// Pass controls on and wake the turn loop for each. The app sets the cancel
/// flag before it drops its sender, so the last wake reports a Stop.
fn forward_controls(
    controls: mpsc::Receiver<Control>,
    wake: impl Fn() + Send + 'static,
) -> mpsc::Receiver<Control> {
    // Backpressure the relay independently of stdout. Dropping the turn's
    // receiver releases a blocked send even if the caller is still connected.
    let (send, receive) = mpsc::sync_channel(CONTROL_QUEUE);
    thread::spawn(move || {
        while let Ok(control) = controls.recv() {
            if send.send(control).is_err() {
                return;
            }
            wake();
        }
        wake();
    });
    receive
}

fn run_operation(
    mut request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<mpsc::Receiver<Control>>,
    probe: bool,
    compact: bool,
    command_probe: bool,
    before_prompt: impl FnOnce() -> Result<(), String>,
    mut emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<Option<Value>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    if request.kind == Kind::OpenCode {
        return opencode::run(request, cancel, controls, probe, compact, before_prompt, emit);
    }
    let claude_new_session = (request.kind == Kind::Claude
        && request.provider_id.is_none()
        && !request.settings.text_only)
        .then(lifecycle::claude_session_id);
    #[cfg(unix)]
    if std::env::var_os("MONOCODE_NATIVE_TRACE").is_some() {
        unsafe {
            let mut signals = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut signals);
            eprintln!(
                "provider-launch sigchld_blocked={}",
                libc::sigismember(&signals, libc::SIGCHLD)
            );
        }
    }
    if request.kind == Kind::Pi {
        if let Some(id) = request.model.as_deref().and_then(|s| s.strip_prefix("pi:")) {
            request.model = Some(id.to_owned());
        }
    }
    let mut command = Command::new(&request.binary);
    crate::scm::shell::apply_gui_env(&mut command);
    command.envs(&request.settings.environment);
    request.settings.account.apply(request.kind, &mut command)?;
    match request.kind {
        Kind::Codex => {
            command.arg("app-server");
            crate::visual_bridge::configure_codex(&mut command, &request.settings.environment);
            crate::mono::bridge::configure_codex(
                &mut command,
                request.settings.mono.as_ref(),
                &request.settings.environment,
            );
            if let Some(mono) = &request.settings.mono {
                if let Some(home) =
                    crate::mono::codex_home(&mono.root, &request.settings.account.id)?
                {
                    let sqlite_home = serde_json::to_string(&home).map_err(|e| e.to_string())?;
                    command
                        .env("CODEX_HOME", &home)
                        .env("CODEX_SQLITE_HOME", &home)
                        .args(["-c", &format!("sqlite_home={sqlite_home}")]);
                }
            }
        }
        Kind::Claude => {
            command.args([
                "--verbose",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--include-partial-messages",
                "--permission-prompt-tool",
                "stdio",
            ]);
            let settings = &request.settings;
            let mode = if settings.plan {
                "plan"
            } else {
                settings.access.claude()
            };
            command.args(["--permission-mode", mode]);
            if settings.text_only {
                command.args([
                    "--tools",
                    "",
                    "--max-turns",
                    "1",
                    "--no-session-persistence",
                    "--strict-mcp-config",
                    "--mcp-config",
                    "{\"mcpServers\":{}}",
                ]);
            }
            let visual_server = (!settings.text_only)
                .then(|| crate::visual_bridge::mcp_server(&settings.environment))
                .flatten();
            let mut allowed = Vec::new();
            if !settings.text_only && settings.access == AccessMode::ReadOnly {
                command.args(["--tools", "Read,Glob,Grep,Bash"]);
                allowed.push("Read,Glob,Grep,Bash(git status *),Bash(git diff *),Bash(git log *),Bash(git show *),Bash(pwd),Bash(ls *),Bash(rg *)");
            }
            let app_server = (!settings.text_only)
                .then(|| {
                    crate::mono::bridge::mcp_server(settings.mono.as_ref(), &settings.environment)
                })
                .flatten();
            let mut servers = serde_json::Map::new();
            if let Some(server) = app_server {
                servers.insert(crate::mono::bridge::MCP_SERVER.into(), server);
                allowed.push(crate::mono::bridge::CLAUDE_ALLOWED_TOOLS);
            }
            let mut system = Vec::new();
            if let Some(mono) = settings.mono.as_ref().filter(|_| !settings.text_only) {
                system.push(crate::mono::instructions(&mono.mono, &mono.executable));
            }
            if let Some(server) = visual_server {
                servers.insert("monocode_visual".into(), server);
                allowed.push(crate::visual_bridge::CLAUDE_ALLOWED_TOOLS);
                if let Some(instructions) =
                    crate::visual_bridge::instructions(&settings.environment, true)
                {
                    system.push(instructions);
                }
            }
            if !system.is_empty() {
                command.args(["--append-system-prompt", &system.join("\n\n")]);
            }
            if !servers.is_empty() {
                command.args(["--mcp-config", &json!({"mcpServers":servers}).to_string()]);
            }
            if !allowed.is_empty() {
                command.args(["--allowedTools", &allowed.join(",")]);
            }
            if mode == "bypassPermissions" {
                command.arg("--allow-dangerously-skip-permissions");
            }
            let mut config = json!({});
            if settings.disable_claude_hooks || settings.text_only {
                config["disableAllHooks"] = true.into();
            }
            if settings.fast {
                config["fastMode"] = true.into();
            }
            if settings.thinking == Some(true) {
                config["alwaysThinkingEnabled"] = true.into();
            }
            if let Some(effort) = settings.effort.as_deref().filter(|e| *e != "ultrathink") {
                let effort = if effort == "ultracode" {
                    config["ultracode"] = true.into();
                    "xhigh"
                } else if effort == "xhigh"
                    && request.model.as_deref().is_some_and(|m| {
                        matches!(
                            m,
                            "claude-opus-4-6"
                                | "claude-sonnet-4-6"
                                | "claude-opus-4-5"
                                | "claude-haiku-4-5"
                                | "claude-opus-4-1"
                                | "claude-opus-4-0"
                                | "claude-sonnet-4-0"
                                | "claude-sonnet-4-5"
                        )
                    })
                {
                    "max"
                } else if effort == "max" && request.model.as_deref() == Some("claude-sonnet-4-6") {
                    "high"
                } else {
                    effort
                };
                command.args(["--effort", effort]);
            }
            command.args(["--settings", &config.to_string()]);
            if !settings.text_only {
                command.arg("--setting-sources=user,project,local");
            }
            if let Some(id) = &request.provider_id {
                command.args(["--resume", id]);
            } else if let Some(id) = &claude_new_session {
                command.args(["--session-id", id]);
            }
            if let Some(model) = &request.model {
                let model = if settings
                    .model_settings
                    .get("context")
                    .is_some_and(|value| value == "1m")
                    && !model.ends_with("[1m]")
                {
                    format!("{model}[1m]")
                } else {
                    model.clone()
                };
                command.args(["--model", &model]);
            }
        }
        kind if kind.is_pi() => pi::configure(&mut command, &request, probe || command_probe),
        _ => acp::configure(&mut command, &request)?,
    }
    command
        .current_dir(if request.kind == Kind::Antigravity {
            request.binary.parent().unwrap_or(&request.cwd)
        } else {
            &request.cwd
        })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process::isolate(&mut command);
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    // A live Pi process owns an auth store. Never reuse a parked process
    // across per-project sign-ins or keep a routed process in the idle pool.
    let route = if probe || command_probe {
        None
    } else {
        pi::subscription(&mut command, &request, &cancel)?
    };
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    let eligible = route.is_none() && !probe && !command_probe && !request.settings.text_only;
    let cached = eligible
        .then(|| parked::take(&parked::key(&request)))
        .flatten();
    let (mut wire, mut protocol, warm) = if let Some(cached) = cached {
        let mut protocol = Protocol::new(request);
        protocol.acp = cached.protocol.acp;
        protocol.pi = cached.protocol.pi;
        protocol.previous_turn = cached.protocol.active_turn;
        (cached.wire, protocol, true)
    } else {
        if eligible {
            // A new process supersedes older warm launch configurations and
            // any cancelled process still draining for this provider binding.
            parked::discard_session(&request);
        }
        (
            parked::Wire::spawn(&mut command, &request)?,
            Protocol::new(request),
            false,
        )
    };
    before_prompt()?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    protocol.pi.route = route;
    let rx = &wire.rx;
    let controls = controls.map(|controls| {
        let waker = rx.waker();
        forward_controls(controls, move || waker.wake())
    });
    // Without a wake, publications waiting for this loop need the short tick.
    let visuals = crate::visual_bridge::configured(&protocol.request.settings.environment);
    let publication = rx.waker();
    let visuals_wake = visuals
        && crate::visual_bridge::wake_on_publish(
            &protocol.request.settings.environment,
            Arc::new(move || publication.wake()),
        );
    let idle = if probe || command_probe || (visuals && !visuals_wake) {
        TICK
    } else if controls.is_some() {
        IDLE
    } else {
        IDLE_POLLED
    };
    let trace = std::env::var_os("MONOCODE_NATIVE_TRACE").is_some();
    let tail = &wire.tail;
    let mut stdin = &mut wire.stdin;
    let mut pending = EventBatch::new();
    if let Some(id) = claude_new_session {
        protocol.request.provider_id = Some(id.clone());
        pending.push(Event::SessionId(id), None);
    }
    let mut stop_confirmed = false;
    let result = (|| {
        protocol.probe = probe;
        protocol.compact = compact;
        protocol.command_probe = command_probe;
        protocol.defer_tool_output = true;
        if warm {
            if protocol.request.kind.is_acp() {
                protocol.acp_resume_warm(&mut stdin)?;
            } else if protocol.request.kind.is_pi() {
                protocol.pi_start(&mut stdin)?;
            } else if protocol.request.kind == Kind::Codex {
                protocol.initialized = true;
                protocol.frame(json!({"id":1,"result":{}}), &mut stdin)?;
            } else {
                protocol.follow_up_ready = true;
                protocol.frame(
                    json!({"type":"control_response","response":{"request_id":"native-init"}}),
                    &mut stdin,
                )?;
            }
        } else if protocol.request.kind.is_acp() {
            protocol.acp_start(&mut stdin)?;
        } else if protocol.request.kind.is_pi() {
            protocol.pi_start(&mut stdin)?;
        } else if protocol.request.kind == Kind::Codex {
            write_json(
                &mut stdin,
                json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"monocode_native","title":"MonoCode Native","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}}),
            )?;
        } else {
            write_json(
                &mut stdin,
                json!({"type":"control_request","request_id":"native-init","request":{"subtype":"initialize"}}),
            )?;
        }
        let mut last_emit = Instant::now();
        let started = Instant::now();
        let mut ready_emitted = false;
        let mut interrupted = false;
        let mut interrupted_at = started;
        let mut decoder = frames::Decoder::default();
        loop {
            if cancel.load(Ordering::Relaxed) && !interrupted {
                interrupted = true;
                interrupted_at = Instant::now();
                if !protocol.interrupt(&mut stdin)? {
                    return Err("Stopped".into());
                }
                if protocol.request.kind == Kind::Claude {
                    return Err("Stopped".into());
                }
            }
            if !interrupted {
                if let Some(controls) = &controls {
                    for control in controls.try_iter().take(CONTROL_QUEUE) {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Decision::Steer(message) = control.decision {
                            let id = message.id.clone();
                            match protocol.steer(message, &mut stdin) {
                                Ok(events) => pending.extend(events, &mut protocol),
                                Err(error) => {
                                    pending.push(Event::FollowUpFailed { id, error }, None)
                                }
                            }
                        } else {
                            protocol.respond(control, &mut stdin)?;
                        }
                    }
                }
                let expired = protocol.expire_steering();
                pending.extend(expired, &mut protocol);
                let ticked = protocol.lifecycle_tick(started, &mut stdin)?;
                pending.extend(ticked, &mut protocol);
                if protocol.ready() && !ready_emitted {
                    ready_emitted = true;
                    pending.push(Event::Ready, None);
                }
            }
            if interrupted && protocol.request.kind.is_pi() {
                let _ = protocol.pi_tick(&mut stdin);
            }
            if interrupted && protocol.done {
                stop_confirmed = true;
                return Err("Stopped".into());
            }
            if interrupted && interrupted_at.elapsed() >= STOP_ACK_GRACE {
                return Err("Stopped".into());
            }
            if protocol.request.settings.text_only && started.elapsed() >= Duration::from_secs(45) {
                return Err("Background text request timed out".into());
            }
            if !interrupted {
                if let Some(error) =
                    decoder.pending_timed_out(Instant::now(), frames::RECOVERY_GRACE)
                {
                    return Err(format!("{error}; provider stopped sending frames"));
                }
            }
            let wait = if protocol.done || pending.should_flush(last_emit, protocol.done) {
                Duration::ZERO
            } else if !pending.is_empty() {
                EMIT.saturating_sub(last_emit.elapsed())
            } else if interrupted || decoder.pending().is_some() {
                TICK
            } else {
                idle
            };
            match rx.recv_timeout(wait) {
                Ok(Ok(line)) => {
                    let value = match decoder.decode(&line) {
                        Ok(Some(value)) => value,
                        Ok(None) => {
                            if !interrupted && !line.trim_ascii().is_empty() {
                                if let Some(message) = decoder.pending() {
                                    pending.push(Event::Status(message.into()), None);
                                    emit(pending.take_for_emit(&mut protocol))?;
                                    last_emit = Instant::now();
                                }
                            }
                            continue;
                        }
                        Err(_) if interrupted => return Err("Stopped".into()),
                        Err(error) => return Err(error),
                    };
                    if trace {
                        let method = value["method"].as_str().unwrap_or("");
                        let item = &value["params"]["item"];
                        if !method.is_empty()
                            && !method.ends_with("Delta")
                            && !method.ends_with("/delta")
                        {
                            eprintln!(
                                "provider-frame method={method} type={} status={} id={} output_bytes={} keys={:?} legacy={}",
                                item["type"],
                                item["status"],
                                item["id"],
                                item["aggregatedOutput"].as_str().map_or(0, str::len),
                                value["params"]
                                    .as_object()
                                    .map(|o| o.keys().collect::<Vec<_>>()),
                                value["params"]["msg"]["type"]
                            );
                        }
                    }
                    if interrupted {
                        let reply_id = value["id"].as_str();
                        let turn_id = value["params"]["turnId"]
                            .as_str()
                            .or_else(|| value["params"]["turn"]["id"].as_str());
                        let terminal = matches!(
                            value["method"].as_str(),
                            Some("turn/completed" | "turn/aborted")
                        ) && (turn_id.is_some()
                            && turn_id == protocol.active_turn.as_deref()
                            || turn_id.is_none() && protocol.previous_turn.is_none());
                        let codex_ack = protocol.request.kind == Kind::Codex
                            && (reply_id.is_some() && reply_id == protocol.interrupt_id.as_deref()
                                || terminal);
                        let claude_end =
                            protocol.request.kind == Kind::Claude && claude_turn_result(&value);
                        if codex_ack || claude_end {
                            stop_confirmed = value.get("error").is_none_or(Value::is_null);
                            if terminal || claude_end {
                                protocol.done = true;
                            }
                            return Err("Stopped".into());
                        }
                    }
                    let events = match protocol.frame(value, &mut stdin) {
                        Ok(events) => events,
                        Err(_) if interrupted => return Err("Stopped".into()),
                        Err(error) => return Err(error),
                    };
                    for event in events {
                        if controls.is_none() || interrupted {
                            if let Event::Approval(approval) = &event {
                                protocol.respond(
                                    Control {
                                        id: approval.id.clone(),
                                        decision: Decision::Deny,
                                    },
                                    &mut stdin,
                                )?;
                            }
                            if let Event::Question(question) = &event {
                                protocol.respond(
                                    Control {
                                        id: question.id.clone(),
                                        decision: Decision::Deny,
                                    },
                                    &mut stdin,
                                )?;
                            }
                        }
                        if interrupted {
                            continue;
                        }
                        if let Event::SessionId(id) = &event {
                            protocol.request.provider_id = Some(id.clone());
                        }
                        let raw = match &event {
                            Event::Tool(tool) => protocol.take_tool_raw_output_len(
                                &tool.id,
                                tool.state != ToolState::Running,
                            ),
                            _ => None,
                        };
                        pending.push(event, raw);
                    }
                    let deltas = std::mem::take(&mut protocol.deferred_tool_deltas);
                    if !interrupted {
                        for (id, delta_bytes) in deltas {
                            let input_len = protocol.tools.get(&id).map_or(0, |t| t.input.len());
                            pending.record_tool_delta(id, delta_bytes, input_len);
                        }
                    }
                }
                Ok(Err(error)) => return Err(error),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if interrupted {
                        return Err("Stopped".into());
                    }
                    if let Some(error) = decoder.pending() {
                        return Err(format!("{error}; provider exited before recovery"));
                    }
                    return Err(format!(
                        "Provider exited before completing the turn. {}",
                        String::from_utf8_lossy(&tail.lock().unwrap())
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if pending.should_flush(last_emit, protocol.done) {
                emit(pending.take_for_emit(&mut protocol))?;
                last_emit = Instant::now();
            }
            // A visual publication may arrive while the provider is waiting
            // for its tool result and therefore emits no stream events.
            if visuals {
                emit(Vec::new())?;
            }
            if protocol.done {
                if interrupted {
                    stop_confirmed = true;
                    return Err("Stopped".into());
                }
                return Ok(protocol.catalog_result.take());
            }
            if command_probe && started.elapsed() > Duration::from_secs(45) {
                return Err("Command discovery timed out".into());
            }
            let discovery_timeout = match protocol.request.kind {
                Kind::Cursor | Kind::Grok => Some(15),
                Kind::Hermes => Some(30),
                Kind::Pi | Kind::Omp => Some(45),
                Kind::Antigravity => None,
                _ => Some(60),
            };
            if probe
                && discovery_timeout
                    .is_some_and(|seconds| started.elapsed() > Duration::from_secs(seconds))
            {
                return Err("Model discovery timed out".into());
            }
        }
    })();
    // Cancellation can arrive while publishing an event batch. Its callback
    // then returns Stopped before the next receive-loop iteration can interrupt.
    if cancel.load(Ordering::Relaxed) && protocol.interrupt_id.is_none() {
        let _ = protocol.interrupt(&mut wire.stdin);
    }
    if cancel.load(Ordering::Relaxed) && protocol.done {
        stop_confirmed = true;
    }
    if result.is_err() && !cancel.load(Ordering::Relaxed) {
        if let Some(limit) = protocol
            .claude_usage_limit
            .take()
            .or_else(|| protocol.codex_usage_limit.take())
        {
            pending.push(Event::UsageLimited(limit), None);
        }
    }
    if !pending.is_empty() {
        let _ = emit(pending.take_for_emit(&mut protocol));
    }
    protocol.defer_tool_output = false;
    protocol.deferred_tool_deltas.clear();
    if eligible
        && cancel.load(Ordering::Relaxed)
        && !protocol.done
        && protocol.request.kind != Kind::Antigravity
        && protocol.interrupt_id.is_some()
    {
        parked::settle_cancelled(wire, protocol);
    } else if eligible
        && ((result.is_ok() && !cancel.load(Ordering::Relaxed))
            || (stop_confirmed && protocol.request.kind != Kind::Antigravity))
    {
        parked::put(wire, protocol);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn protocol(kind: Kind) -> Protocol {
        Protocol::new(Request {
            kind,
            binary: "unused".into(),
            cwd: "/tmp".into(),
            prompt: "Hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
        })
    }
    #[test]
    fn forwarded_controls_wake_the_turn_for_each_message_and_for_a_stop() {
        let (send, controls) = mpsc::channel();
        let (lines, rx) = inbox::channel::<()>(1);
        let waker = rx.waker();
        let controls = forward_controls(controls, move || waker.wake());
        let cancel = AtomicBool::new(false);
        let long = Duration::from_secs(20);
        let started = Instant::now();
        send.send(Control {
            id: "answer".into(),
            decision: Decision::Deny,
        })
        .unwrap();
        assert_eq!(rx.recv_timeout(long), Err(mpsc::RecvTimeoutError::Timeout));
        assert_eq!(controls.try_recv().unwrap().id, "answer");
        // The app's Stop: raise the flag, then drop the sender.
        cancel.store(true, Ordering::Relaxed);
        drop(send);
        assert_eq!(rx.recv_timeout(long), Err(mpsc::RecvTimeoutError::Timeout));
        assert!(cancel.load(Ordering::Relaxed));
        assert!(started.elapsed() < long / 2);
        drop(lines);
    }
    #[test]
    fn full_control_relay_keeps_order_and_releases_on_turn_drop() {
        let (send, controls) = mpsc::channel();
        let (wake, wakes) = mpsc::channel();
        let forwarded = forward_controls(controls, move || wake.send(()).unwrap());
        for i in 0..CONTROL_QUEUE * 3 {
            send.send(Control {
                id: i.to_string(),
                decision: Decision::Deny,
            })
            .unwrap();
        }
        let wait = Duration::from_secs(3);
        for _ in 0..CONTROL_QUEUE {
            wakes.recv_timeout(wait).unwrap();
        }
        assert_eq!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty));
        for i in 0..CONTROL_QUEUE {
            assert_eq!(forwarded.recv_timeout(wait).unwrap().id, i.to_string());
            wakes.recv_timeout(wait).unwrap();
        }
        drop(forwarded);
        assert_eq!(
            wakes.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        drop(send);
    }
    #[test]
    fn codex_file_changes_retain_every_edited_path() {
        let mut protocol = protocol(Kind::Codex);
        let mut events = Vec::new();
        protocol.codex_tool(&json!({
            "type":"fileChange", "id":"edit", "status":"completed",
            "changes":[{"path":"/repo/a.rs", "diff":"first"}, {"path":"/repo/b.rs", "diff":"second"}]
        }), true, &mut events);
        let Event::Tool(tool) = &events[0] else {
            panic!("missing edit tool")
        };
        let input: Value = serde_json::from_str(&tool.input).unwrap();
        assert_eq!(tool.state, ToolState::Completed);
        assert_eq!(input["path"], "/repo/a.rs");
        assert_eq!(input["paths"], json!(["/repo/a.rs", "/repo/b.rs"]));
    }
    #[test]
    fn a_monos_rules_reach_codex_as_developer_instructions() {
        let mut p = protocol(Kind::Codex);
        p.request.settings.mono = Some(crate::agent::MonoContext {
            mono: crate::mono::Mono {
                projects: vec!["/repo".into()],
                ..Default::default()
            },
            root: "/monos".into(),
            executable: "/bin/monocode-gpui".into(),
        });
        let mut out = Vec::new();
        p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
        let started: Value = String::from_utf8_lossy(&out)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|message| message["method"] == "thread/start")
            .unwrap();
        let instructions = started["params"]["developerInstructions"].as_str().unwrap();
        assert!(instructions.starts_with("You are the coding agent in Monocode."));
        assert!(instructions.contains("## Be quick"));
        assert!(instructions.contains("- /repo"));
    }
    #[test]
    fn operator_thread_access_keeps_the_codex_app_bridge_reachable_on_later_turns() {
        for plan in [false, true] {
            let mut p = protocol(Kind::Codex);
            p.request.settings.operator_enabled = true;
            p.request.settings.plan = plan;
            assert!(!p.request.settings.operator);
            assert_eq!(p.codex_access().2["networkAccess"], true);
            let mut out = Vec::new();
            p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
            p.frame(json!({"id":2,"result":{"thread":{"id":"saved"}}}), &mut out)
                .unwrap();
            let started: Value = String::from_utf8_lossy(&out)
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|message| message["method"] == "turn/start")
                .unwrap();
            assert_eq!(started["params"]["sandboxPolicy"]["networkAccess"], true);
            if plan {
                assert_eq!(started["params"]["sandboxPolicy"]["type"], "readOnly");
            }
        }
    }
    #[test]
    fn context_reports_use_the_latest_request_and_include_cached_tokens() {
        let mut codex = protocol(Kind::Codex);
        let events = codex.frame(json!({"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"totalTokens":4200},"total":{"totalTokens":99000},"modelContextWindow":272000}}}),&mut Vec::new()).unwrap();
        assert_eq!(
            events,
            vec![Event::Context {
                used: Some(4200),
                window: Some(272000)
            }]
        );
        let mut claude = protocol(Kind::Claude);
        let events = claude.frame(json!({"type":"assistant","message":{"content":[],"usage":{"input_tokens":100,"cache_read_input_tokens":9000,"cache_creation_input_tokens":500,"output_tokens":25}}}),&mut Vec::new()).unwrap();
        assert_eq!(
            events,
            vec![Event::Context {
                used: Some(9625),
                window: None
            }]
        );
        assert!(claude.frame(json!({"type":"assistant","parent_tool_use_id":"subagent","message":{"content":[],"usage":{"input_tokens":999999}}}),&mut Vec::new()).unwrap().is_empty());
        let events = claude.frame(json!({"type":"result","usage":{"input_tokens":90000,"iterations":[{"input_tokens":1000},{"input_tokens":2000,"output_tokens":50}]},"modelUsage":{"model":{"contextWindow":200000}}}),&mut Vec::new()).unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(2050),
            window: Some(200000)
        }));
    }
    #[test]
    fn claude_replayed_task_notification_result_does_not_end_the_turn() {
        let mut claude = protocol(Kind::Claude);
        let replayed = json!({"type":"result","subtype":"success","is_error":false,"num_turns":0,"result":"","origin":{"kind":"task-notification"}});
        assert!(!claude_turn_result(&replayed));
        let events = claude.frame(replayed, &mut Vec::new()).unwrap();
        assert!(!events.contains(&Event::Done));
        assert!(!claude.done);
        // A task that finishes during the session wakes a real turn, which ends.
        let woken = json!({"type":"result","num_turns":1,"result":"Done.","origin":{"kind":"task-notification"}});
        assert!(claude
            .frame(woken, &mut Vec::new())
            .unwrap()
            .contains(&Event::Done));
    }
    #[test]
    fn claude_replayed_task_notification_result_drops_its_usage_limit() {
        let mut claude = protocol(Kind::Claude);
        claude.frame(json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1}}), &mut Vec::new()).unwrap();
        assert!(claude.claude_usage_limit.is_some());
        claude.frame(json!({"type":"result","num_turns":0,"result":"","origin":{"kind":"task-notification"}}), &mut Vec::new()).unwrap();
        assert!(claude.claude_usage_limit.is_none());
        let error = claude.frame(json!({"type":"result","is_error":true,"num_turns":1,"result":"Something else went wrong"}), &mut Vec::new()).unwrap_err();
        assert_eq!(error, "Something else went wrong");
    }
    #[test]
    fn codex_handshake_stream_snapshot_and_resume() {
        let mut p = protocol(Kind::Codex);
        p.request.provider_id = Some("saved".into());
        let mut out = Vec::new();
        p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("thread/resume"));
        let resumed: Value = String::from_utf8_lossy(&out)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|message| message["method"] == "thread/resume")
            .unwrap();
        assert_eq!(resumed["params"]["threadId"], "saved");
        assert_eq!(resumed["params"]["excludeTurns"], true);
        p.frame(json!({"id":2,"result":{"thread":{"id":"saved"}}}), &mut out)
            .unwrap();
        let e = p
            .frame(
                json!({"method":"item/agentMessage/delta","params":{"itemId":"a","delta":"Hi\n"}}),
                &mut out,
            )
            .unwrap();
        assert_eq!(e, vec![Event::BeginAssistant, Event::Text("Hi\n".into())]);
        assert_eq!(p.frame(json!({"method":"item/completed","params":{"item":{"type":"agentMessage","id":"a","text":"Hi\n\n"}}}), &mut out).unwrap(),vec![Event::Text("\n".into())]);
        assert_eq!(
            p.frame(
                json!({"method":"turn/completed","params":{"turn":{"status":"completed"}}}),
                &mut out
            )
            .unwrap(),
            vec![Event::Done]
        );
    }
    #[test]
    fn claude_stream_and_completed_snapshot_do_not_duplicate() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(
            json!({"type":"stream_event","event":{"type":"message_start"}}),
            &mut out,
        )
        .unwrap();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello 🙂"}}}), &mut out).unwrap();
        assert!(p.frame(json!({"type":"assistant","message":{"content":[{"type":"text","text":"Hello 🙂"}]}}), &mut out).unwrap().is_empty());
        assert!(p
            .frame(
                json!({"type":"result","is_error":true,"result":"Login required"}),
                &mut out
            )
            .unwrap_err()
            .contains("Login"));
    }
    #[test]
    fn unknown_server_requests_are_resolved_and_errors_surface() {
        let mut p = protocol(Kind::Codex);
        let mut out = Vec::new();
        p.frame(
            json!({"id":"req-1","method":"unsupported/request","params":{}}),
            &mut out,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("req-1"));
        assert!(p
            .frame(
                json!({"id":2,"error":{"message":"Resume failed"}}),
                &mut out
            )
            .unwrap_err()
            .contains("Resume failed"));
    }
    #[test]
    fn approvals_wait_for_a_decision_and_keep_the_requested_input() {
        let mut codex = protocol(Kind::Codex);
        let mut out = Vec::new();
        let events = codex.frame(json!({"id":"permission-1","method":"item/commandExecution/requestApproval","params":{"command":"cargo build","itemId":"c1"}}), &mut out).unwrap();
        let Event::Approval(approval) = &events[0] else {
            panic!("expected an approval")
        };
        assert!(
            out.is_empty(),
            "never answer an approval before a native decision"
        );
        codex
            .respond(
                Control {
                    id: approval.id.clone(),
                    decision: Decision::Deny,
                },
                &mut out,
            )
            .unwrap();
        let response: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(response["id"], "permission-1");
        assert_eq!(response["result"]["decision"], "decline");
        let mut claude = protocol(Kind::Claude);
        out.clear();
        let input = json!({"file_path":"/work/example.rs","content":"approved"});
        let events = claude.frame(json!({"type":"control_request","request_id":"permission-2","request":{"subtype":"can_use_tool","tool_name":"Write","input":input}}), &mut out).unwrap();
        let Event::Approval(approval) = &events[0] else {
            panic!("expected an approval")
        };
        assert!(out.is_empty());
        claude
            .respond(
                Control {
                    id: approval.id.clone(),
                    decision: Decision::Allow,
                },
                &mut out,
            )
            .unwrap();
        let response: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(response["response"]["request_id"], "permission-2");
        assert_eq!(response["response"]["response"]["behavior"], "allow");
        assert_eq!(response["response"]["response"]["updatedInput"], input);
    }
    #[test]
    fn selected_model_effort_and_access_reach_the_codex_turn() {
        let mut p = protocol(Kind::Codex);
        p.request.model = Some("selected-model".into());
        p.request.settings.effort = Some("high".into());
        p.request.settings.access = AccessMode::AutoAcceptEdits;
        let mut out = Vec::new();
        p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
        let rows: Vec<Value> = String::from_utf8_lossy(&out)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows[1]["params"]["sandbox"], "workspace-write");
        out.clear();
        p.frame(
            json!({"id":2,"result":{"thread":{"id":"thread"},"model":"selected-model"}}),
            &mut out,
        )
        .unwrap();
        let row: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(row["params"]["model"], "selected-model");
        assert_eq!(row["params"]["effort"], "high");
        assert_eq!(row["params"]["sandboxPolicy"]["type"], "workspaceWrite");
        assert_eq!(row["params"]["approvalsReviewer"], "user");
    }
    #[test]
    fn codex_tool_deltas_settle_to_one_completed_snapshot() {
        let mut p = protocol(Kind::Codex);
        let mut out = Vec::new();
        let started = p.frame(json!({"method":"item/started","params":{"item":{"id":"cmd-1","type":"commandExecution","command":"cargo check","status":"inProgress"}}}), &mut out).unwrap();
        assert!(
            matches!(&started[0], Event::Tool(t) if t.state == ToolState::Running && t.summary() == ("Run".into(), "cargo check".into()))
        );
        p.frame(json!({"method":"item/commandExecution/outputDelta","params":{"itemId":"cmd-1","delta":"Checking 🙂"}}), &mut out).unwrap();
        let completed = p.frame(json!({"method":"item/completed","params":{"item":{"id":"cmd-1","type":"commandExecution","command":"cargo check","status":"completed","aggregatedOutput":"Checking 🙂\nFinished"}}}), &mut out).unwrap();
        assert!(
            matches!(&completed[0], Event::Tool(t) if t.id == "cmd-1" && t.state == ToolState::Completed && t.output == "Checking 🙂\nFinished")
        );
        assert_eq!(p.tools.len(), 1);
    }
    #[test]
    fn codex_live_tool_preserves_argv_and_semantic_rollout_metadata() {
        let mut protocol = protocol(Kind::Codex);
        let mut out = Vec::new();
        let command = json!(["/bin/zsh", "-lc", "sed -n '8,20p' 'src/my file.rs'"]);
        let events = protocol.frame(json!({"method":"item/started","params":{"item":{"id":"read","type":"commandExecution","command":command,"parsed_cmd":[{"type":"read","path":"/repo/src/my file.rs"}],"cwd":"/repo","status":"inProgress"}}}), &mut out).unwrap();
        let Event::Tool(call) = &events[0] else {
            panic!()
        };
        assert_eq!(call.summary(), ("Read".into(), "src/my file.rs".into()));
        assert_eq!(
            call.presentation().command.as_deref(),
            Some("sed -n '8,20p' 'src/my file.rs'")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&call.input).unwrap()["command"],
            command
        );
        let events = protocol.frame(json!({"method":"item/completed","params":{"item":{"id":"read","type":"commandExecution","status":"failed","aggregatedOutput":"permission denied","exitCode":1}}}), &mut out).unwrap();
        let Event::Tool(call) = &events[0] else {
            panic!()
        };
        assert_eq!(call.summary().0, "Read");
        assert_eq!(call.output, "permission denied");
        assert_eq!(call.state, ToolState::Failed);
        assert_eq!(
            serde_json::from_str::<Value>(&call.input).unwrap()["command"],
            command
        );
    }
    #[test]
    fn claude_tool_input_and_result_keep_identity_and_failure() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"read-1","name":"Read"}}}), &mut out).unwrap();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"src/main.rs\"}"}}}), &mut out).unwrap();
        let input = p.tools["read-1"].summary();
        assert_eq!(input, ("Read".into(), "src/main.rs".into()));
        p.frame(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"read-1","name":"Read","input":{"file_path":"src/main.rs"}}]}}), &mut out).unwrap();
        let events = p.frame(json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"read-1","is_error":true,"content":[{"type":"text","text":"File missing"}]}]}}), &mut out).unwrap();
        assert!(
            matches!(&events[0], Event::Tool(t) if t.id == "read-1" && t.state == ToolState::Failed && t.output == "File missing")
        );
        assert_eq!(p.tools.len(), 1);
    }
    #[test]
    fn claude_partial_tool_input_waits_until_it_parses() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"sh","name":"Bash"}}}), &mut out).unwrap();
        let events = p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"git status"}}}), &mut out).unwrap();
        assert!(events.is_empty());
        assert_eq!(p.tools["sh"].input, "");
        let events = p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":" --short\"}"}}}), &mut out).unwrap();
        let Event::Tool(call) = &events[0] else {
            panic!()
        };
        assert_eq!(call.input, r#"{"command": "git status --short"}"#);
    }

    #[test]
    fn event_batch_coalesces_same_tool_in_order_and_counts_incremental_bytes_past_64kb() {
        let mut p = protocol(Kind::Codex);
        p.defer_tool_output = true;
        let mut batch = EventBatch::new();
        let mut out = Vec::new();
        let started_a = p
            .frame(
                json!({"method":"item/started","params":{"item":{"id":"tool-a","type":"commandExecution","command":"seq 1 10000","status":"inProgress"}}}),
                &mut out,
            )
            .unwrap();
        batch.extend(started_a, &mut p);
        let started_b = p
            .frame(
                json!({"method":"item/started","params":{"item":{"id":"tool-b","type":"commandExecution","command":"echo hi","status":"inProgress"}}}),
                &mut out,
            )
            .unwrap();
        batch.extend(started_b, &mut p);
        let mut flushes = 0usize;
        let mut emitted_tool_events = 0usize;
        for i in 0..10_000usize {
            let line =
                format!("line-{i:05}-abcdefghijklmnopqrstuvwxyz0123456789-0123456789abcdef\n");
            let events = p
                .frame(
                    json!({"method":"item/commandExecution/outputDelta","params":{"itemId":"tool-a","delta":line}}),
                    &mut out,
                )
                .unwrap();
            assert!(events.is_empty());
            for (id, delta) in std::mem::take(&mut p.deferred_tool_deltas) {
                let input_len = p.tools.get(&id).map_or(0, |t| t.input.len());
                batch.record_tool_delta(id, delta, input_len);
            }
            if i == 0 {
                let b_events = p
                    .frame(
                        json!({"method":"item/commandExecution/outputDelta","params":{"itemId":"tool-b","delta":"hello\n"}}),
                        &mut out,
                    )
                    .unwrap();
                batch.extend(b_events, &mut p);
                for (id, delta) in std::mem::take(&mut p.deferred_tool_deltas) {
                    let input_len = p.tools.get(&id).map_or(0, |t| t.input.len());
                    batch.record_tool_delta(id, delta, input_len);
                }
                batch.push(Event::Text("mid".into()), None);
            }
            if batch.pending_bytes >= BATCH_BYTES {
                let emitted = batch.take_for_emit(&mut p);
                if flushes == 0 {
                    let ids: Vec<&str> = emitted
                        .iter()
                        .filter_map(|e| match e {
                            Event::Tool(t) => Some(t.id.as_str()),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(ids, vec!["tool-a", "tool-b"]);
                    assert!(matches!(emitted.last(), Some(Event::Text(t)) if t == "mid"));
                }
                emitted_tool_events += emitted
                    .iter()
                    .filter(|e| matches!(e, Event::Tool(_)))
                    .count();
                flushes += 1;
            }
        }
        let completed = p
            .frame(
                json!({"method":"item/completed","params":{"item":{"id":"tool-a","type":"commandExecution","status":"completed"}}}),
                &mut out,
            )
            .unwrap();
        batch.extend(completed, &mut p);
        let final_batch = batch.take_for_emit(&mut p);
        flushes += 1;
        let final_a = final_batch
            .iter()
            .find_map(|e| match e {
                Event::Tool(t) if t.id == "tool-a" => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(final_a.state, ToolState::Completed);
        assert!(final_a
            .output
            .starts_with(crate::tool::OUTPUT_OMITTED_PREFIX));
        assert!(final_a.output.contains("line-09999"));
        // 10,000 lines * ~66 bytes ~= 660 KiB -> ~11 batches of 64 KiB, not 9,000+.
        assert!(flushes <= 20, "expected ~11 flushes, got {flushes}");
        assert!(
            emitted_tool_events <= 25,
            "expected coalesced tool events, got {emitted_tool_events}"
        );
    }

    #[test]
    fn pi_cumulative_tool_updates_batch_by_incremental_bytes_past_64kb() {
        let mut p = protocol(Kind::Pi);
        let mut batch = EventBatch::new();
        let mut out = Vec::new();
        let started = p
            .frame(
                json!({"type":"tool_execution_start","toolCallId":"pi-cmd","toolName":"bash","args":{"command":"seq"}}),
                &mut out,
            )
            .unwrap();
        batch.extend(started, &mut p);
        // Seed >64 KiB so every subsequent cumulative update is capped at 64 KiB.
        let mut cumulative = "x".repeat(crate::tool::OUTPUT_LIMIT + 1024);
        let seed = p
            .frame(
                json!({"type":"tool_execution_update","toolCallId":"pi-cmd","partialResult":{"content":[{"text":cumulative}]}}),
                &mut out,
            )
            .unwrap();
        batch.extend(seed, &mut p);
        let _ = batch.take_for_emit(&mut p);

        let mut flushes = 0usize;
        for i in 0..1000usize {
            let line = format!("pi-line-{i:04}-payload-0123456789abcdef\n");
            cumulative.push_str(&line);
            let update = p
                .frame(
                    json!({"type":"tool_execution_update","toolCallId":"pi-cmd","partialResult":{"content":[{"text":cumulative}]}}),
                    &mut out,
                )
                .unwrap();
            batch.extend(update, &mut p);
            if batch.pending_bytes >= BATCH_BYTES {
                let emitted = batch.take_for_emit(&mut p);
                assert_eq!(emitted.len(), 1);
                flushes += 1;
            }
        }
        // 1,000 * 38 bytes = 38 KiB < 64 KiB -> 0 byte-threshold flushes (previously 1,000!).
        assert_eq!(flushes, 0);
        let final_events = batch.take_for_emit(&mut p);
        assert_eq!(final_events.len(), 1);
        let Event::Tool(tool) = &final_events[0] else {
            panic!("expected coalesced tool")
        };
        assert!(tool.output.starts_with(crate::tool::OUTPUT_OMITTED_PREFIX));
        assert!(tool.output.contains("pi-line-0999"));
    }

    #[test]
    fn acp_tool_content_chunks_coalesce_past_64kb_with_ring_buffer() {
        let mut p = protocol(Kind::Cursor);
        p.defer_tool_output = true;
        p.acp.session_for_tests("s");
        let mut batch = EventBatch::new();
        let mut out = Vec::new();
        let started = p
            .frame(
                json!({"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"acp-cmd","title":"Run","kind":"execute"}}}),
                &mut out,
            )
            .unwrap();
        batch.extend(started, &mut p);
        let mut flushes = 0usize;
        for i in 0..2000usize {
            let chunk = format!("acp-line-{i:04}-0123456789abcdef0123456789abcdef\n");
            let events = p
                .frame(
                    json!({"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_content_chunk","toolCallId":"acp-cmd","content":{"type":"text","text":chunk}}}}),
                    &mut out,
                )
                .unwrap();
            assert!(events.is_empty());
            for (id, delta) in std::mem::take(&mut p.deferred_tool_deltas) {
                let input_len = p.tools.get(&id).map_or(0, |t| t.input.len());
                batch.record_tool_delta(id, delta, input_len);
            }
            if batch.pending_bytes >= BATCH_BYTES {
                let emitted = batch.take_for_emit(&mut p);
                assert_eq!(emitted.len(), 1);
                flushes += 1;
            }
        }
        let emitted = batch.take_for_emit(&mut p);
        assert_eq!(emitted.len(), 1);
        let Event::Tool(tool) = &emitted[0] else {
            panic!("expected ACP tool")
        };
        assert!(tool.output.starts_with(crate::tool::OUTPUT_OMITTED_PREFIX));
        assert!(tool.output.contains("acp-line-1999"));
        // 2,000 * 47 bytes ~= 94 KiB -> 1 byte-threshold flush (not 600+).
        assert!(flushes <= 3, "expected <= 3 flushes, got {flushes}");
    }

    #[test]
    fn claude_input_json_delta_avoids_reparsing_for_100kib_and_1mib_across_chunk_counts() {
        for target_bytes in [100 * 1024usize, 1024 * 1024usize] {
            let unit = "fn sample() { let s = \"quoted \\\"{}\\\\ text 🙂\"; }\n";
            let mut body = String::with_capacity(target_bytes + unit.len());
            while body.len() < target_bytes {
                body.push_str(unit);
            }
            let full_json = json!({"file_path": "/tmp/example.rs", "content": body}).to_string();
            let mut baseline_input = None;
            for chunks in [10usize, 100usize, 1_000usize] {
                let mut p = protocol(Kind::Claude);
                let mut out = Vec::new();
                p.frame(
                    json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"write-1","name":"Write"}}}),
                    &mut out,
                )
                .unwrap();
                let step = (full_json.len() / chunks).max(1);
                let mut offset = 0usize;
                let mut emitted_updates = 0usize;
                while offset < full_json.len() {
                    let mut end = (offset + step).min(full_json.len());
                    while end < full_json.len() && !full_json.is_char_boundary(end) {
                        end += 1;
                    }
                    let piece = &full_json[offset..end];
                    let events = p
                        .frame(
                            json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":piece}}}),
                            &mut out,
                        )
                        .unwrap();
                    emitted_updates += events.len();
                    offset = end;
                }
                p.frame(
                    json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}}),
                    &mut out,
                )
                .unwrap();
                assert_eq!(p.claude_input_parse_attempts, 1);
                assert_eq!(p.claude_input_parsed_bytes, full_json.len());
                assert_eq!(emitted_updates, 1);
                assert!(p.claude_tools.is_empty());
                assert_eq!(p.tools["write-1"].input, full_json);
                match &baseline_input {
                    None => baseline_input = Some(p.tools["write-1"].input.clone()),
                    Some(expected) => assert_eq!(&p.tools["write-1"].input, expected),
                }
            }
        }
    }

    #[test]
    fn claude_input_json_delta_handles_split_escapes_and_budget_overflow() {
        // 1-byte chunks splitting `\"` and `\\` escape sequences and inner braces.
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(
            json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"esc","name":"Bash"}}}),
            &mut out,
        )
        .unwrap();
        let raw = r#"{"command":"printf \"a{b}c\\\\\" && echo done"}"#;
        let mut seen = Vec::new();
        for ch in raw.chars() {
            let piece = ch.to_string();
            seen.extend(
                p.frame(
                    json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":piece}}}),
                    &mut out,
                )
                .unwrap(),
            );
        }
        assert_eq!(p.claude_input_parse_attempts, 1);
        assert_eq!(seen.len(), 1);
        assert_eq!(p.tools["esc"].input, raw);

        // Oversized streaming partial input frees its buffer and recovers on `assistant`.
        let mut big = protocol(Kind::Claude);
        big.frame(
            json!({"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"big","name":"Write"}}}),
            &mut out,
        )
        .unwrap();
        let half = "a".repeat(CLAUDE_PARTIAL_INPUT_MAX_BYTES / 2 + 1024);
        big.frame(
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":format!("{{\"content\":\"{half}")}}}),
            &mut out,
        )
        .unwrap();
        let events = big
            .frame(
                json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":format!("{half}\"}}")}}}),
                &mut out,
            )
            .unwrap();
        assert!(events.is_empty());
        assert_eq!(big.claude_input_parse_attempts, 0);
        assert!(big.claude_tools[&1].overflowed);
        assert!(big.claude_tools[&1].partial.is_empty());
        let events = big
            .frame(
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"big","name":"Write","input":{"file_path":"huge.txt","content":"ok"}}]}}),
                &mut out,
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert!(big.claude_tools.is_empty());
        assert!(big.tools["big"].input.contains("huge.txt"));
    }

    #[test]
    fn displaced_and_completed_messages_keep_only_new_text_on_snapshot_replay() {
        let mut p = protocol(Kind::Codex);
        let mut out = Vec::new();
        for i in 0..=MAX_EMITTED_ENTRIES {
            p.frame(json!({"method":"item/agentMessage/delta","params":{"itemId":i.to_string(),"delta":"こんにちは"}}), &mut out).unwrap();
        }
        assert!(!p.emitted.contains_key("0"));
        let final_frame = json!({"method":"item/completed","params":{"item":{"id":"0","type":"agentMessage","text":"こんにちは!"}}});
        let events = p.frame(final_frame.clone(), &mut out).unwrap();
        assert!(events.contains(&Event::Text("!".into())));
        assert!(p.frame(final_frame, &mut out).unwrap().is_empty());
        p.release_turn_caches();
        assert!(p.compact_text.is_empty());
    }

    #[test]
    fn late_output_never_replaces_a_released_terminal_snapshot() {
        let mut p = protocol(Kind::Codex);
        p.defer_tool_output = true;
        let mut out = Vec::new();
        p.frame(json!({"method":"item/completed","params":{"item":{"id":"settled","type":"commandExecution","aggregatedOutput":"x".repeat(65536)}}}), &mut out).unwrap();
        assert!(p.tools["settled"].output.is_empty());
        assert!(p.frame(json!({"method":"item/commandExecution/outputDelta","params":{"itemId":"settled","delta":"late"}}), &mut out).unwrap().is_empty());
        assert!(p.deferred_tool_deltas.is_empty());
        assert!(p.tool_outputs.is_empty());
    }

    #[test]
    fn completed_tool_and_message_caches_stay_bounded_after_two_thousand_tools() {
        let large_output = "o".repeat(crate::tool::OUTPUT_LIMIT + 4096);
        let large_input = json!({"command": "cat huge", "payload": "p".repeat(4096)}).to_string();
        let message_body = "m".repeat(4096);

        // Codex: 2,000 completed tools + 200 completed assistant messages + sparse turn/completed replay.
        let mut codex = protocol(Kind::Codex);
        let mut out = Vec::new();
        for i in 0..2_000usize {
            let id = format!("codex-{i}");
            codex
                .frame(
                    json!({"method":"item/started","params":{"item":{"id":id,"type":"commandExecution","command":"echo run","status":"inProgress"}}}),
                    &mut out,
                )
                .unwrap();
            let completed = codex
                .frame(
                    json!({"method":"item/completed","params":{"item":{"id":id,"type":"commandExecution","status":"completed","aggregatedOutput":large_output}}}),
                    &mut out,
                )
                .unwrap();
            assert!(
                matches!(&completed[0], Event::Tool(t) if t.output.len() >= crate::tool::OUTPUT_LIMIT)
            );
            if i < 200 {
                let msg_id = format!("msg-{i}");
                codex
                    .frame(
                        json!({"method":"item/agentMessage/delta","params":{"itemId":msg_id,"delta":message_body}}),
                        &mut out,
                    )
                    .unwrap();
                codex
                    .frame(
                        json!({"method":"item/completed","params":{"item":{"id":msg_id,"type":"agentMessage","text":message_body}}}),
                        &mut out,
                    )
                    .unwrap();
            }
        }
        let retained_bytes: usize = codex
            .tools
            .values()
            .map(|t| t.input.len() + t.output.len())
            .sum::<usize>()
            + codex.emitted.values().map(String::len).sum::<usize>();
        assert!(codex.tools.len() <= MAX_COMPLETED_TOOLS);
        assert!(codex.tool_outputs.is_empty());
        assert!(codex.emitted.is_empty());
        assert!(
            retained_bytes <= 64 * 1024,
            "retained_bytes={retained_bytes}"
        );
        // Sparse turn/completed replay must not overwrite already-completed tools with empty output.
        let replay = codex
            .frame(
                json!({"method":"turn/completed","params":{"turn":{"status":"completed","items":[
                    {"id":"codex-0","type":"commandExecution","status":"completed"},
                    {"id":"codex-1999","type":"commandExecution","status":"completed"}
                ]}}}),
                &mut out,
            )
            .unwrap();
        assert!(!replay.iter().any(|e| matches!(e, Event::Tool(_))));

        // Claude: 2,000 completed tools + 200 assistant messages.
        let mut claude = protocol(Kind::Claude);
        for i in 0..2_000usize {
            let id = format!("claude-{i}");
            if i < 200 {
                claude
                    .frame(
                        json!({"type":"stream_event","event":{"type":"message_start"}}),
                        &mut out,
                    )
                    .unwrap();
                claude
                    .frame(
                        json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":message_body}}}),
                        &mut out,
                    )
                    .unwrap();
            }
            claude
                .frame(
                    json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":large_input}}]}}),
                    &mut out,
                )
                .unwrap();
            claude
                .frame(
                    json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"content":large_output}]}}),
                    &mut out,
                )
                .unwrap();
        }
        let claude_bytes: usize = claude
            .tools
            .values()
            .map(|t| t.input.len() + t.output.len())
            .sum::<usize>()
            + claude.emitted.values().map(String::len).sum::<usize>();
        assert!(claude.tools.len() <= MAX_COMPLETED_TOOLS);
        assert!(claude.claude_tools.is_empty());
        assert!(claude.emitted.len() <= 1);
        assert!(claude_bytes <= 64 * 1024, "claude_bytes={claude_bytes}");

        // Pi/OMP: 2,000 completed tools + late trailing update for an evicted tool.
        let mut omp = protocol(Kind::Omp);
        for i in 0..2_000usize {
            let id = format!("omp-{i}");
            omp.frame(
                json!({"type":"tool_execution_start","toolCallId":id,"toolName":"bash","args":{"command":"echo"}}),
                &mut out,
            )
            .unwrap();
            omp.frame(
                json!({"type":"tool_execution_end","toolCallId":id,"result":{"content":[{"text":large_output}]}}),
                &mut out,
            )
            .unwrap();
        }
        assert!(omp.tools.len() <= MAX_COMPLETED_TOOLS);
        let late = omp
            .frame(
                json!({"type":"tool_execution_update","toolCallId":"omp-0","partialResult":{"content":[{"text":"stale"}]}}),
                &mut out,
            )
            .unwrap();
        assert!(late.is_empty());
        assert!(!omp.tools.contains_key("omp-0"));

        // ACP: 2,000 completed tools + late trailing update for an evicted tool.
        let mut acp = protocol(Kind::Cursor);
        acp.acp.session_for_tests("s");
        for i in 0..2_000usize {
            let id = format!("acp-{i}");
            acp.frame(
                json!({"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":id,"title":"Run","kind":"execute","rawInput":{"command":large_input}}}}),
                &mut out,
            )
            .unwrap();
            acp.frame(
                json!({"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":id,"status":"completed","content":[{"type":"text","text":large_output}]}}}),
                &mut out,
            )
            .unwrap();
        }
        assert!(acp.tools.len() <= MAX_COMPLETED_TOOLS);
        assert!(acp.emitted.is_empty());
        let late_acp = acp
            .frame(
                json!({"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"acp-0","content":[{"type":"text","text":"stale"}]}}}),
                &mut out,
            )
            .unwrap();
        assert!(late_acp.is_empty());
        assert!(!acp.tools.contains_key("acp-0"));
        acp.defer_tool_output = true;
        let late_chunk = acp.frame(json!({"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_content_chunk","toolCallId":"acp-1999","content":[{"type":"text","text":"late"}]}}}), &mut out).unwrap();
        assert!(late_chunk.is_empty());
        assert!(acp.deferred_tool_deltas.is_empty());
    }

    #[test]
    fn release_turn_caches_clears_turn_state_while_preserving_warm_reuse_fields() {
        let mut p = protocol(Kind::Cursor);
        p.active_turn = Some("turn-1".into());
        p.acp.session_for_tests("acp-session-1");
        p.emitted.insert("k".into(), "x".repeat(4096));
        p.tools.insert("t".into(), ToolCall::new("t", "Bash"));
        p.tool_outputs.insert(
            "t".into(),
            crate::tool::OutputRing::from_existing("abc", 16),
        );
        p.claude_tools.insert(0, ClaudeToolInput::new("c".into()));
        p.settled_tools.insert("old".into());
        p.release_turn_caches();
        assert!(p.emitted.is_empty());
        assert!(p.tools.is_empty());
        assert!(p.tool_outputs.is_empty());
        assert!(p.claude_tools.is_empty());
        assert!(p.settled_tools.is_empty());
        assert_eq!(p.active_turn.as_deref(), Some("turn-1"));
        assert_eq!(p.acp_active_session(), Some("acp-session-1"));
    }
}

#[cfg(all(test, unix))]
mod process_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn fixture(script: &str) -> (tempfile::TempDir, Request) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("provider");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request = Request {
            kind: Kind::Codex,
            binary: path,
            cwd: tmp.path().into(),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
        };
        (tmp, request)
    }
    #[test]
    fn cancellation_reaps_child_and_descendant_promptly() {
        for kind in Kind::ALL {
            let (_tmp, mut request) =
                fixture("#!/bin/sh\nsleep 30 &\nprintf ready > ready\nwait\n");
            request.kind = kind;
            request.settings.access = AccessMode::ReadOnly;
            let ready = request.cwd.join("ready");
            let cancel = Arc::new(AtomicBool::new(false));
            let stop = cancel.clone();
            let timer = thread::spawn(move || {
                // Wait until the descendant exists, then measure cancellation
                // independently of provider startup and test-runner load.
                let deadline = Instant::now() + Duration::from_secs(10);
                while !ready.exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                let started = ready.exists();
                let stopped_at = Instant::now();
                stop.store(true, Ordering::Relaxed);
                (started, stopped_at)
            });
            assert_eq!(run(request, cancel, |_| Ok(())).unwrap_err(), "Stopped");
            let (started, stopped_at) = timer.join().unwrap();
            assert!(started, "{} fixture did not start", kind.label());
            assert!(
                stopped_at.elapsed() < Duration::from_secs(2),
                "{} cancellation must not wait on provider output",
                kind.label()
            );
        }
    }
    #[test]
    fn stop_does_not_wait_forever_for_an_unanswered_interrupt() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        // A Codex stand-in that starts a turn, then ignores turn/interrupt.
        let (_tmp, request) = fixture(
            r#"#!/usr/bin/env python3
import json,sys
def send(v): print(json.dumps(v),flush=True)
for line in sys.stdin:
 v=json.loads(line)
 if v.get('id')==1: send({'id':1,'result':{}})
 elif v.get('id')==2: send({'id':2,'result':{'thread':{'id':'thread'}}})
 elif v.get('id')==3:
  send({'id':3,'result':{'turn':{'id':'turn'}}})
  open('ready','w').close()
"#,
        );
        let ready = request.cwd.join("ready");
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let timer = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let started = ready.exists();
            let stopped_at = Instant::now();
            stop.store(true, Ordering::Relaxed);
            (started, stopped_at)
        });
        assert_eq!(run(request, cancel, |_| Ok(())).unwrap_err(), "Stopped");
        let (started, stopped_at) = timer.join().unwrap();
        assert!(started, "fixture did not start a turn");
        assert!(stopped_at.elapsed() >= STOP_ACK_GRACE - Duration::from_millis(100));
        assert!(stopped_at.elapsed() < STOP_ACK_GRACE + Duration::from_secs(3));
    }
    #[test]
    fn perf_replay_streams_a_whole_claude_turn() {
        // scripts/perf/fake-claude-stream.py stands in for `claude` when
        // profiling; it has to keep speaking the protocol this parser reads.
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/perf/fake-claude-stream.py");
        let tmp = tempfile::tempdir().unwrap();
        let mut request = Request {
            kind: Kind::Claude,
            binary: script,
            cwd: tmp.path().into(),
            prompt: "stream".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
        };
        request
            .settings
            .environment
            .insert("REPLAY_SECONDS".into(), "0.4".into());
        request
            .settings
            .environment
            .insert("REPLAY_INTERVAL_MS".into(), "10".into());
        let (mut text, mut done) = (String::new(), false);
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                match event {
                    Event::Text(t) => text.push_str(&t),
                    Event::Done => done = true,
                    _ => {}
                }
            }
            Ok(())
        })
        .unwrap();
        assert!(done, "the replay's result must end the turn");
        assert_eq!(text.chars().count(), 40 * 16);
        assert!(text.starts_with("## Step 1: tighten the frame loop"));
    }
    #[test]
    fn crash_preserves_coalesced_partial_text() {
        // Read initialization before exiting so startup cannot race a closed stdin.
        let (_tmp, request) = fixture(
            "#!/bin/sh\nIFS= read -r init\nprintf '%s\\n' '{\"method\":\"item/agentMessage/delta\",\"params\":{\"itemId\":\"a\",\"delta\":\"partial\"}}'\n",
        );
        let mut text = String::new();
        let result = run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::Text(t) = event {
                    text.push_str(&t);
                }
            }
            Ok(())
        });
        assert!(result.unwrap_err().contains("exited"));
        assert_eq!(text, "partial");
    }
    #[test]
    fn large_history_and_tool_frames_complete_the_turn() {
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import json, sys
payload = 'x' * (3 * 1024 * 1024) + 'end'
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    value = json.loads(line)
    if value.get('id') == 1:
        send({'id': 1, 'result': {}})
    elif value.get('id') == 2:
        assert value['method'] == 'thread/resume'
        send({'id': 2, 'result': {'thread': {'id': 'large-thread', 'turns': [
            {'items': [{'id': 'history', 'type': 'agentMessage', 'text': payload}]}
        ]}}})
    elif value.get('id') == 3:
        send({'method': 'item/started', 'params': {'item': {
            'id': 'large-tool', 'type': 'commandExecution', 'command': 'large output', 'status': 'inProgress'
        }}})
        send({'method': 'item/completed', 'params': {'item': {
            'id': 'large-tool', 'type': 'commandExecution', 'status': 'completed', 'aggregatedOutput': payload
        }}})
        send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'answer', 'delta': 'Complete'}})
        send({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
"#,
        );
        request.provider_id = Some("large-thread".into());
        let mut text = String::new();
        let mut output = String::new();
        let mut done = false;
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                match event {
                    Event::Text(delta) => text.push_str(&delta),
                    Event::Tool(tool)
                        if tool.id == "large-tool" && tool.state == ToolState::Completed =>
                    {
                        output = tool.output;
                    }
                    Event::Done => done = true,
                    _ => {}
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(text, "Complete");
        assert!(output.ends_with("end"));
        assert!(done);
    }

    #[test]
    fn malformed_line_recovers_without_replaying_or_losing_following_output() {
        let (_tmp, request) = fixture(
            r#"#!/bin/sh
IFS= read -r init
printf '%s\n' 'welcome' '{"method":"item/agentMessage/delta","params":{"itemId":"a","delta":"A"}}' '{broken' '{"method":"item/agentMessage/delta","params":{"itemId":"a","delta":"B"}}' '{broken' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
"#,
        );
        let mut received = Vec::new();
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            received.extend(events);
            Ok(())
        })
        .unwrap();
        let text: String = received
            .iter()
            .filter_map(|event| match event {
                Event::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "AB");
        assert_eq!(
            received
                .iter()
                .filter(|event| matches!(event, Event::Done))
                .count(),
            1
        );
        assert_eq!(
            received
                .iter()
                .filter(|event| matches!(event, Event::Status(s) if s.contains("malformed")))
                .count(),
            2
        );
    }

    #[test]
    fn plain_text_from_hooks_and_extensions_does_not_stop_the_turn() {
        let (_tmp, request) = fixture(
            r#"#!/bin/sh
IFS= read -r init
printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"a","delta":"A"}}' 'a hook ran' 'and said two things' '{"method":"item/agentMessage/delta","params":{"itemId":"a","delta":"B"}}' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
"#,
        );
        let mut text = String::new();
        let mut complaints = 0;
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in &events {
                match event {
                    Event::Text(s) => text.push_str(s),
                    Event::Status(s) if s.contains("malformed") => complaints += 1,
                    _ => {}
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(text, "AB");
        assert_eq!(complaints, 0);
    }

    #[test]
    fn consecutive_bad_frames_and_real_rpc_errors_stop_the_turn() {
        for (next, expected) in [
            ("{broken", "consecutive"),
            (r#"{"id":1,"error":{"message":"rejected"}}"#, "rejected"),
        ] {
            let (_tmp, request) = fixture(&format!(
                "#!/bin/sh\nIFS= read -r init\nprintf '%s\\n' '{{truncated' '{next}'\n"
            ));
            let error = run(request, Arc::new(AtomicBool::new(false)), |_| Ok(())).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn malformed_provider_json_fails() {
        // Exercise JSON parsing after startup, rather than a broken initialization pipe.
        let (_tmp, request) = fixture("#!/bin/sh\nIFS= read -r init\nprintf '{invalid json\\n'\n");
        let error = run(request, Arc::new(AtomicBool::new(false)), |_| Ok(())).unwrap_err();
        assert!(error.starts_with("Invalid provider JSON:"), "{error}");
    }

    #[test]
    fn ten_thousand_line_tool_output_flood_stays_batched_past_64kb() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let (_tmp, request) = fixture(
            r#"#!/usr/bin/env python3
import json, sys
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    value = json.loads(line)
    if value.get('id') == 1:
        send({'id': 1, 'result': {}})
    elif value.get('id') == 2:
        send({'id': 2, 'result': {'thread': {'id': 'flood-thread'}}})
    elif value.get('id') == 3:
        send({'method': 'item/started', 'params': {'item': {
            'id': 'flood-cmd', 'type': 'commandExecution', 'command': 'seq 1 10000', 'status': 'inProgress'
        }}})
        for i in range(10000):
            send({'method': 'item/commandExecution/outputDelta', 'params': {
                'itemId': 'flood-cmd',
                'delta': f'line-{i:05}-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n',
            }})
        send({'method': 'item/completed', 'params': {'item': {
            'id': 'flood-cmd', 'type': 'commandExecution', 'status': 'completed'
        }}})
        send({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
"#,
        );
        let mut emit_calls = 0usize;
        let mut tool_events = 0usize;
        let mut final_output = String::new();
        let mut done = false;
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            emit_calls += 1;
            for event in events {
                match event {
                    Event::Tool(tool) if tool.id == "flood-cmd" => {
                        tool_events += 1;
                        if tool.state == ToolState::Completed {
                            final_output = tool.output;
                        }
                    }
                    Event::Done => done = true,
                    _ => {}
                }
            }
            Ok(())
        })
        .unwrap();
        assert!(done);
        assert!(final_output.starts_with(crate::tool::OUTPUT_OMITTED_PREFIX));
        assert!(final_output.contains("line-09999"));
        assert!(
            final_output.len()
                <= crate::tool::OUTPUT_OMITTED_PREFIX.len() + crate::tool::OUTPUT_LIMIT
        );
        // 10,000 lines (~760 KiB) must coalesce into dozens of batches, not 9,000+.
        assert!(emit_calls < 200, "too many emit batches: {emit_calls}");
        assert!(
            tool_events < 200,
            "too many uncoalesced tool events: {tool_events}"
        );
    }
}
