//! The Tauri editor's CodeMirror/Lezer analysis, without a web view. The bundled
//! parsers and editorLint.ts run in a bounded interpreter on a background worker.
//! Languages with a Tree-sitter grammar are analysed natively by editor_syntax.
use gpui::SharedString;
use rquickjs::{Context, Function, Promise, Runtime};
use serde::Deserialize;
use std::{
    ops::Range,
    sync::{Arc, OnceLock, Weak, mpsc},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Analysis {
    pub diagnostics: Vec<Diagnostic>,
    pub changes: Vec<Change>,
    pub folds: Vec<Fold>,
    pub tokens: Vec<Token>,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Token {
    pub from: usize,
    pub to: usize,
    pub kind: SharedString,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Diagnostic {
    pub from: usize,
    pub to: usize,
    pub severity: String,
    pub message: String,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Change {
    pub kind: String,
    pub from: usize,
    pub to: usize,
    pub deleted: usize,
    pub original: String,
    pub old_line: usize,
    pub tokens: Vec<Token>,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Fold {
    pub from: usize,
    pub to: usize,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Completion {
    pub label: String,
    pub detail: String,
    pub kind: String,
    pub from: usize,
    pub to: usize,
    pub insert: String,
    pub cursor: usize,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct SearchMatch {
    pub from: usize,
    pub to: usize,
    pub insert: String,
}
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub invalid: bool,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Formatted {
    pub formatted: String,
    #[serde(rename = "cursorOffset")]
    pub cursor: usize,
}
fn byte(source: &str, offset: usize) -> usize {
    let mut units = 0;
    for (at, ch) in source.char_indices() {
        if units >= offset {
            return at;
        }
        units += ch.len_utf16();
    }
    source.len()
}
fn utf16(source: &str, at: usize) -> usize {
    source[..at].encode_utf16().count()
}
const SHORT: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_secs(60);
type Reply = Result<String, String>;
type Call = Box<dyn FnOnce(&Context) -> rquickjs::Result<String> + Send>;
struct Job {
    format: bool,
    budget: Duration,
    owner: Option<Weak<()>>,
    call: Call,
    reply: mpsc::Sender<Reply>,
}

// The VM stays on one OS thread. Time spent descheduled by a busy host
// must not consume the parser's work budget.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn thread_cpu_time() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the output pointer is valid for one timespec.
    (unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) } == 0)
        .then(|| Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn thread_cpu_time() -> Option<Duration> {
    None
}

fn timed_out(budget: Duration, cpu: Option<Duration>, wall: Duration) -> bool {
    cpu.is_some_and(|used| used >= budget) || wall >= (budget * 4).max(Duration::from_secs(30))
}

struct Vm {
    context: Context,
    runtime: Runtime,
    loaded: [bool; 2],
}
impl Vm {
    fn new() -> Result<Self, String> {
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(256 * 1024 * 1024);
        runtime.set_max_stack_size(4 * 1024 * 1024);
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        Ok(Self {
            context,
            runtime,
            loaded: [false; 2],
        })
    }
    fn run(&mut self, job: Job) -> (mpsc::Sender<Reply>, Reply) {
        let budget = job.budget;
        let start = Instant::now();
        let cpu_start = thread_cpu_time();
        let owner = job.owner;
        // QuickJS can leave an interrupted promise pending. Remember why
        // execution stopped even when finish() reports WouldBlock.
        let interrupted = Arc::new(OnceLock::new());
        let reason = interrupted.clone();
        self.runtime.set_interrupt_handler(Some(Box::new(move || {
            if owner.as_ref().is_some_and(|w| w.strong_count() == 0) {
                reason.get_or_init(|| "cancelled");
            } else if start.elapsed() >= budget {
                // A single thread cannot have consumed the budget sooner.
                // Avoid a CPU-clock syscall on every QuickJS interrupt.
                let used = cpu_start.and_then(|t| thread_cpu_time()?.checked_sub(t));
                if timed_out(budget, used, start.elapsed()) {
                    reason.get_or_init(|| "editor JavaScript timed out");
                }
            }
            reason.get().is_some()
        })));
        let result = (|| {
            let loaded = &mut self.loaded[job.format as usize];
            if !*loaded {
                let script = if job.format {
                    include_str!("../assets/native-format.js")
                } else {
                    include_str!("../assets/native-editor.js")
                };
                self.context.with(|ctx| ctx.eval::<(), _>(script))?;
                *loaded = true;
            }
            (job.call)(&self.context)
        })();
        self.runtime.set_interrupt_handler(None);
        let reply = match interrupted.get() {
            Some(reason) => Err((*reason).to_owned()),
            None => result.map_err(|e| e.to_string()),
        };
        (job.reply, reply)
    }
}

struct Worker(mpsc::SyncSender<Job>);
impl Worker {
    fn start(idle: Duration, lifecycle: impl Fn(bool) + Send + 'static) -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel::<Job>(16);
        std::thread::Builder::new()
            .name("editor-js".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let mut vm = None;
                loop {
                    let job = match rx.recv_timeout(idle) {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if vm.take().is_some() {
                                lifecycle(false);
                            }
                            continue;
                        }
                    };
                    // Dropping the previous GPUI task invalidates both queued
                    // and running work, independently for each editor/action.
                    if job.owner.as_ref().is_some_and(|w| w.strong_count() == 0) {
                        let _ = job.reply.send(Err("cancelled".into()));
                        continue;
                    }
                    if vm.is_none() {
                        match Vm::new() {
                            Ok(new) => {
                                vm = Some(new);
                                lifecycle(true);
                            }
                            Err(e) => {
                                let _ = job.reply.send(Err(e));
                                continue;
                            }
                        }
                    }
                    let (reply, result) = vm.as_mut().unwrap().run(job);
                    // Never carry interrupted promise jobs into the next call.
                    if result.is_err() {
                        vm = None;
                        lifecycle(false);
                    }
                    let _ = reply.send(result);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self(tx))
    }
    fn shared() -> Result<&'static Self, String> {
        static WORKER: OnceLock<Result<Worker, String>> = OnceLock::new();
        WORKER
            .get_or_init(|| Self::start(IDLE, |_| {}))
            .as_ref()
            .map_err(Clone::clone)
    }
    fn call(
        &self,
        format: bool,
        budget: Duration,
        owner: Option<Weak<()>>,
        call: impl FnOnce(&Context) -> rquickjs::Result<String> + Send + 'static,
    ) -> Reply {
        let (reply, rx) = mpsc::channel();
        self.0
            .send(Job {
                format,
                budget,
                owner,
                call: Box::new(call),
                reply,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }
}
pub(crate) fn complete(
    path: &str,
    source: &str,
    at: usize,
    explicit: bool,
) -> Result<Vec<Completion>, String> {
    complete_on(Worker::shared()?, path, source, at, explicit, None)
}
pub(crate) fn latest_completion(
    path: &str,
    source: &str,
    at: usize,
    explicit: bool,
    owner: Weak<()>,
) -> Result<Vec<Completion>, String> {
    complete_on(Worker::shared()?, path, source, at, explicit, Some(owner))
}
fn complete_on(
    worker: &Worker,
    path: &str,
    source: &str,
    at: usize,
    explicit: bool,
    owner: Option<Weak<()>>,
) -> Result<Vec<Completion>, String> {
    let args = (
        path.to_owned(),
        source.to_owned(),
        utf16(source, at),
        explicit,
    );
    let json = worker.call(false, SHORT, owner, move |context| {
        context.with(|ctx| {
            let function: Function = ctx.globals().get("monocodeComplete")?;
            function.call::<_, Promise>(args)?.finish()
        })
    })?;
    let mut options: Vec<Completion> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    for option in &mut options {
        option.from = byte(source, option.from);
        option.to = byte(source, option.to);
        option.cursor = byte(&option.insert, option.cursor);
    }
    Ok(options)
}
pub(crate) fn search(
    source: &str,
    query: &str,
    replacement: &str,
    case: bool,
    word: bool,
    regex: bool,
) -> Result<SearchResult, String> {
    latest_search(source, query, replacement, case, word, regex, None)
}
pub(crate) fn latest_search(
    source: &str,
    query: &str,
    replacement: &str,
    case: bool,
    word: bool,
    regex: bool,
    owner: Option<Weak<()>>,
) -> Result<SearchResult, String> {
    let args = (
        source.to_owned(),
        query.to_owned(),
        replacement.to_owned(),
        case,
        word,
        regex,
    );
    let json = Worker::shared()?.call(false, SHORT, owner, move |context| {
        context.with(|ctx| {
            let function: Function = ctx.globals().get("monocodeSearch")?;
            function.call(args)
        })
    })?;
    let mut result: SearchResult = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    // Convert all positions in one pass, including large replace-all results.
    let offsets = byte_offsets(source);
    for m in &mut result.matches {
        m.from = offsets[m.from.min(offsets.len() - 1)];
        m.to = offsets[m.to.min(offsets.len() - 1)];
    }
    Ok(result)
}
pub(crate) fn chunk_action(
    original: &str,
    current: &str,
    at: usize,
    selection: Range<usize>,
    stage: bool,
) -> Result<Option<String>, String> {
    let args = (
        original.to_owned(),
        current.to_owned(),
        utf16(current, at),
        utf16(current, selection.start),
        utf16(current, selection.end),
        stage,
    );
    let json = Worker::shared()?.call(false, SHORT, None, move |context| {
        context.with(|ctx| {
            let function: Function = ctx.globals().get("monocodeChunkAction")?;
            function.call(args)
        })
    })?;
    serde_json::from_str(&json).map_err(|e| e.to_string())
}
pub(crate) fn format(path: &str, source: &str, at: usize) -> Result<Option<Formatted>, String> {
    transform("monocodeFormat", path, source, at)
}
pub(crate) fn emmet(path: &str, source: &str, at: usize) -> Result<Option<Formatted>, String> {
    transform("monocodeEmmet", path, source, at)
}
fn transform(
    name: &'static str,
    path: &str,
    source: &str,
    at: usize,
) -> Result<Option<Formatted>, String> {
    let args = (path.to_owned(), source.to_owned(), utf16(source, at));
    let json = Worker::shared()?.call(name == "monocodeFormat", SHORT, None, move |context| {
        context.with(|ctx| {
            let function: Function = ctx.globals().get(name)?;
            function.call::<_, Promise>(args)?.finish()
        })
    })?;
    let mut result: Option<Formatted> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    if let Some(result) = &mut result {
        result.cursor = byte(&result.formatted, result.cursor);
    }
    Ok(result)
}
fn byte_offsets(source: &str) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(source.len() + 1);
    for (at, ch) in source.char_indices() {
        offsets.extend(std::iter::repeat_n(at, ch.len_utf16()));
    }
    offsets.push(source.len());
    offsets
}
/// The one contiguous replacement between two texts, found by trimming their
/// common prefix and suffix. Typing, undo, reloads and IME all reduce to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Edit {
    pub start: usize,
    pub old_end: usize,
    pub new_end: usize,
}
impl Edit {
    pub(crate) fn between(old: &str, new: &str) -> Option<Self> {
        if old == new {
            return None;
        }
        let (a, b) = (old.as_bytes(), new.as_bytes());
        let mut start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let room = a.len().min(b.len()) - start;
        let suffix = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take(room)
            .take_while(|(x, y)| x == y)
            .count();
        // The shared bytes are identical, so both texts agree on boundaries.
        while !old.is_char_boundary(start) {
            start -= 1;
        }
        let (mut old_end, mut new_end) = (a.len() - suffix, b.len() - suffix);
        while !old.is_char_boundary(old_end) {
            old_end += 1;
            new_end += 1;
        }
        Some(Self {
            start,
            old_end,
            new_end,
        })
    }
    /// Where `from..to` lands after the edit. Ranges around the edit stretch
    /// over the new text, ranges cut by it are trimmed, and ranges inside the
    /// replaced text are gone.
    pub(crate) fn map(&self, from: usize, to: usize) -> Option<(usize, usize)> {
        let shift = |at: usize| at - self.old_end + self.new_end;
        if to <= self.start {
            return Some((from, to));
        }
        if from >= self.old_end {
            return Some((shift(from), shift(to)));
        }
        let from = if from <= self.start {
            from
        } else {
            self.new_end
        };
        let to = if to >= self.old_end {
            shift(to)
        } else {
            self.start
        };
        (from < to).then_some((from, to))
    }
}
impl Analysis {
    /// Last results moved through an edit, so the buffer keeps its colours,
    /// markers and gutter until fresh analysis arrives instead of flashing.
    pub(crate) fn remapped(&self, edit: Edit) -> Self {
        let tokens = self
            .tokens
            .iter()
            .filter_map(|t| {
                let (from, to) = edit.map(t.from, t.to)?;
                Some(Token {
                    from,
                    to,
                    kind: t.kind.clone(),
                })
            })
            .collect();
        let diagnostics = self
            .diagnostics
            .iter()
            .filter_map(|d| {
                let (from, to) = edit.map(d.from, d.to)?;
                Some(Diagnostic {
                    from,
                    to,
                    ..d.clone()
                })
            })
            .collect();
        let changes = self
            .changes
            .iter()
            .filter_map(|c| {
                let (from, to) = edit.map(c.from, c.to)?;
                Some(Change {
                    from,
                    to,
                    ..c.clone()
                })
            })
            .collect();
        let folds = self
            .folds
            .iter()
            .filter_map(|f| {
                let (from, to) = edit.map(f.from, f.to)?;
                Some(Fold { from, to })
            })
            .collect();
        Self {
            diagnostics,
            changes,
            folds,
            tokens,
        }
    }
}
impl Diagnostic {
    pub fn range(&self) -> Range<usize> {
        self.from..self.to
    }
    pub fn priority(&self) -> u8 {
        match self.severity.as_str() {
            "error" => 3,
            "warning" => 2,
            "info" => 1,
            _ => 0,
        }
    }
}

pub(crate) fn analyze(
    path: &str,
    source: &str,
    original: Option<&str>,
) -> Result<Analysis, String> {
    latest_analysis(path, source, original, None)
}
/// monocodeAnalyze highlights both trees, then calls foldable for every
/// line of the current document, including empty lines. Count the latter
/// separately: a short line still needs a tree and line-number lookup.
/// Charge a second per 64 KiB parsed and per 1024 fold queries, with the
/// same hard ceiling for every language and diff size.
fn analysis_budget(source: &str, original: Option<&str>) -> Duration {
    let bytes = source.len().saturating_add(
        original
            .filter(|original| *original != source)
            .map_or(0, str::len),
    );
    let lines = source.bytes().filter(|&b| b == b'\n').count() + 1;
    let work = bytes.saturating_add(lines.saturating_mul(64));
    Duration::from_secs(work.div_ceil(64 * 1024).clamp(2, 30) as u64)
}

pub(crate) fn latest_analysis(
    path: &str,
    source: &str,
    original: Option<&str>,
    owner: Option<Weak<()>>,
) -> Result<Analysis, String> {
    let budget = analysis_budget(source, original);
    let args = (
        path.to_owned(),
        source.to_owned(),
        original.map(str::to_owned),
    );
    let json = Worker::shared()?.call(false, budget, owner, move |context| {
        context.with(|ctx| {
            let function: Function = ctx.globals().get("monocodeAnalyze")?;
            function.call::<_, Promise>(args)?.finish()
        })
    })?;
    let mut analysis: Analysis = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    // CodeMirror offsets are UTF-16, while native selection/IME uses UTF-8.
    let offsets = byte_offsets(source);
    let byte = |at: usize| offsets[at.min(offsets.len() - 1)];
    for diagnostic in &mut analysis.diagnostics {
        diagnostic.from = byte(diagnostic.from);
        diagnostic.to = byte(diagnostic.to);
    }
    for change in &mut analysis.changes {
        change.from = byte(change.from);
        change.to = byte(change.to);
        let offsets = byte_offsets(&change.original);
        for token in &mut change.tokens {
            token.from = offsets[token.from.min(offsets.len() - 1)];
            token.to = offsets[token.to.min(offsets.len() - 1)];
        }
    }
    for token in &mut analysis.tokens {
        token.from = byte(token.from);
        token.to = byte(token.to);
    }
    for fold in &mut analysis.folds {
        fold.from = byte(fold.from);
        fold.to = byte(fold.to);
    }
    Ok(analysis)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn analysis_charges_fold_lookups_only_for_the_current_document() {
        let flat = "x".repeat(128 * 1024);
        let tall = "x\n".repeat(flat.len() / 2);
        let short = Duration::from_secs(2);
        let cap = Duration::from_secs(30);
        assert_eq!(analysis_budget("x", None), short);
        assert_eq!(
            analysis_budget(&flat, None),
            analysis_budget(&flat, Some(&flat))
        );
        assert!(analysis_budget(&tall, None) > analysis_budget(&flat, None));
        assert!(analysis_budget(&flat, Some(&tall)) > analysis_budget(&flat, None));
        assert!(analysis_budget(&flat, Some(&tall)) < cap);
        assert_eq!(analysis_budget(&tall, Some(&flat)), cap);
    }

    #[test]
    fn editor_budget_excludes_descheduling_but_has_a_wall_limit() {
        let budget = Duration::from_secs(2);
        assert!(!timed_out(budget, Some(budget / 2), budget * 3));
        assert!(timed_out(budget, Some(budget), budget));
        assert!(timed_out(budget, None, Duration::from_secs(30)));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn interrupted_promise_reports_timeout_and_next_job_gets_a_clean_vm() {
        let worker = Worker::start(IDLE, |_| {}).unwrap();
        worker
            .call(false, SHORT, None, |_| Ok(String::new()))
            .unwrap();
        let error = worker
            .call(false, Duration::ZERO, None, |context| {
                context.with(|ctx| {
                    ctx.eval::<Promise, _>("Promise.resolve().then(() => { for (;;) {} })")?
                        .finish()
                })
            })
            .unwrap_err();
        assert_eq!(error, "editor JavaScript timed out");
        assert!(
            !complete_on(&worker, "a.ts", "cons", 4, true, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn frontend_parsers_report_real_syntax_errors_and_keep_grammar_gap_filters() {
        for (path, source) in [
            ("a.tsx", "export const App = () => <div>hello</div>;"),
            (
                "a.ts",
                "const isKey = (x: unknown): x is [string, number] => true;",
            ),
            ("a.css", "@source '../src';"),
            ("a.rs", "fn main() { let Some(a) = None else { return }; }"),
        ] {
            assert!(
                analyze(path, source, None).unwrap().diagnostics.is_empty(),
                "{path}"
            );
        }
        for (path, source) in [
            ("a.json", "{\"x\": }"),
            ("a.js", "const x = ;"),
            ("a.py", "def broken(:\n pass"),
        ] {
            let errors = analyze(path, source, None).unwrap().diagnostics;
            assert!(!errors.is_empty(), "{path}");
            assert!(errors.iter().all(|d| d.from < d.to
                && source.is_char_boundary(d.from)
                && source.is_char_boundary(d.to)));
        }
    }
    #[test]
    fn frontend_chunks_and_diagnostics_keep_unicode_byte_positions() {
        let source = "const emoji = '🙂';\nconst x = ;\n";
        let result = analyze("a.js", source, Some("const emoji = '🙂';\nconst x = 1;\n")).unwrap();
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].kind, "mod");
        assert_eq!(result.changes[0].from, source.find("const x").unwrap());
        assert!(result.diagnostics[0].from >= source.find("const x").unwrap());
        assert!(source.is_char_boundary(result.diagnostics[0].to));
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    #[test]
    fn search_and_replace_share_codemirror_unicode_captures_and_word_boundaries() {
        let source = "🙂 café CAFE caféine\nCAFÉ";
        let found = search(source, "café", "tea", false, true, false).unwrap();
        assert_eq!(found.matches.len(), 2);
        assert_eq!(&source[found.matches[0].from..found.matches[0].to], "café");
        assert_eq!(&source[found.matches[1].from..found.matches[1].to], "CAFÉ");
        let found = search(source, "(caf)(é)", "$2$1", false, true, true).unwrap();
        assert_eq!(found.matches[0].insert, "écaf");
        assert!(search(source, "[", "", false, false, true).unwrap().invalid);
        assert!(
            search(source, "^", "x", false, false, true)
                .unwrap()
                .matches
                .is_empty()
        );
        assert_eq!(
            search("a\\nb", "a\\nb", "$1", true, false, false)
                .unwrap()
                .matches[0]
                .insert,
            "$1"
        );
    }
    #[test]
    fn prettier_and_emmet_keep_cursor_bytes_and_the_frontend_defaults() {
        let source = "const emoji='🙂';const value={x:1}";
        let result = format("a.ts", source, source.find("value").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            result.formatted,
            "const emoji = \"🙂\";\nconst value = { x: 1 };\n"
        );
        assert!(result.formatted[result.cursor..].starts_with("value"));
        for (path, source) in [
            ("a.json", "{\"x\":1}"),
            ("a.css", "a{color:red}"),
            ("a.html", "<div><p>hello</p></div>"),
            ("a.md", "# heading\n\nhello   world"),
        ] {
            assert!(format(path, source, 0).unwrap().is_some(), "{path}");
        }
        assert!(format("a.json", "{bad", 0).unwrap().is_none());
        assert!(format("a.rs", "fn main(){}", 0).unwrap().is_none());
        let result = emmet("a.tsx", ".container>span", 15).unwrap().unwrap();
        assert!(result.formatted.contains("className=\"container\""));
        assert!(result.formatted[result.cursor..].starts_with("</span>"));
    }
    #[test]
    fn hundred_completions_share_vm_then_idle_releases_it() {
        let (tx, events) = mpsc::channel();
        let worker = Worker::start(Duration::from_secs(1), move |live| {
            let _ = tx.send(live);
        })
        .unwrap();
        for _ in 0..100 {
            let values = complete_on(&worker, "a.ts", "cons", 4, true, None).unwrap();
            assert!(values.iter().any(|value| value.label == "const"));
        }
        assert!(events.recv().unwrap());
        assert!(events.try_recv().is_err());
        assert!(!events.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(complete_on(&worker, "a.ts", "cons", 4, true, Some(Weak::new())).is_err());
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn completions_snippets_and_folds_use_the_frontend_languages() {
        let options = complete("a.ts", "// 🙂\ncons", "// 🙂\ncons".len(), true).unwrap();
        let keyword = options.iter().find(|o| o.label == "const").unwrap();
        assert_eq!(keyword.from, "// 🙂\n".len());
        assert!(options.iter().all(|o| o.insert.is_char_boundary(o.cursor)));
        let source = "fn main() {\n    let emoji = \"🙂\";\n}\n";
        let analysis = analyze("a.rs", source, None).unwrap();
        assert!(!analysis.folds.is_empty());
        assert!(
            analysis
                .folds
                .iter()
                .all(|f| source.is_char_boundary(f.from) && source.is_char_boundary(f.to))
        );
        assert!(
            !analyze("a.md", "# Heading\n\nparagraph\n\n## Next\ntext", None)
                .unwrap()
                .folds
                .is_empty()
        );
    }
    #[test]
    fn tokens_and_folds_cover_files_past_the_initial_parse_viewport() {
        let source = "function f() {\n  return 1;\n}\n".repeat(200);
        let analysis = analyze("a.ts", &source, None).unwrap();
        let last = analysis.tokens.iter().map(|t| t.to).max().unwrap();
        assert!(
            last > source.len() - 20,
            "tokens stop at {last} of {}",
            source.len()
        );
        assert_eq!(analysis.folds.len(), 200);
    }
    #[test]
    fn large_tsx_analysis_highlights_the_end_of_the_current_and_original_file() {
        let source = include_str!("../../../src/app/App.tsx");
        let original = format!("{source}\nexport const previousHighlightTail = \"tail\";\n");
        let analysis = analyze("App.tsx", source, Some(&original)).unwrap();
        let last = analysis
            .tokens
            .iter()
            .map(|token| token.to)
            .max()
            .unwrap_or(0);
        assert!(
            last > source.len() - 1_024,
            "highlighting stops at {last} of {} bytes",
            source.len()
        );
        let tail = analysis
            .changes
            .iter()
            .find(|change| change.original.contains("previousHighlightTail"))
            .unwrap();
        assert!(
            tail.tokens
                .iter()
                .any(|token| token.kind == "var(--syntax-keyword)")
        );
        assert!(
            tail.tokens
                .iter()
                .any(|token| token.kind == "var(--syntax-string)")
        );
        assert!(
            analysis
                .tokens
                .iter()
                .all(|token| source.is_char_boundary(token.from)
                    && source.is_char_boundary(token.to))
        );
        assert!(
            analysis
                .folds
                .iter()
                .any(|fold| fold.to > source.len() - 1_024)
        );
    }
    #[test]
    fn hunk_actions_preserve_eof_newlines_and_selected_line_scope() {
        for (original, current) in [
            ("a\nb\n", "a\nx\nb\n"),
            ("a", "a\nx"),
            ("🙂\nb\n", "🙂\nc\n"),
            ("old\n", ""),
            ("", "new"),
        ] {
            let changes = analyze("a.txt", current, Some(original)).unwrap().changes;
            let at = changes[0].from;
            assert_eq!(
                chunk_action(original, current, at, at..at, false)
                    .unwrap()
                    .as_deref(),
                Some(original)
            );
            assert_eq!(
                chunk_action(original, current, at, at..at, true)
                    .unwrap()
                    .as_deref(),
                Some(current)
            );
        }
        let original = "one\ntwo\nthree\n";
        let current = "ONE\nTWO\nthree\n";
        assert_eq!(
            chunk_action(original, current, 0, 0..3, true)
                .unwrap()
                .as_deref(),
            Some("ONE\ntwo\nthree\n")
        );
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;

    #[test]
    fn edits_trim_shared_text_on_character_boundaries() {
        assert_eq!(Edit::between("abc", "abc"), None);
        assert_eq!(
            Edit::between("let a;", "let ab;"),
            Some(Edit {
                start: 5,
                old_end: 5,
                new_end: 6
            })
        );
        // é and è share their first UTF-8 byte; the edit covers whole chars.
        assert_eq!(
            Edit::between("aéb", "aèb"),
            Some(Edit {
                start: 1,
                old_end: 3,
                new_end: 3
            })
        );
    }

    #[test]
    fn remapping_keeps_colours_through_an_edit() {
        let token = |from, to| Token {
            from,
            to,
            kind: "var(--syntax-string)".into(),
        };
        let analysis = Analysis {
            tokens: vec![token(0, 3), token(4, 9), token(10, 12)],
            ..Default::default()
        };
        // Typing inside the middle token stretches it; later ones shift.
        let typed = Edit::between("let \"abc\" x;", "let \"abXc\" x;").unwrap();
        let spans: Vec<_> = analysis
            .remapped(typed)
            .tokens
            .iter()
            .map(|t| (t.from, t.to))
            .collect();
        assert_eq!(spans, [(0, 3), (4, 10), (11, 13)]);
        // Deleting a token's whole text drops it.
        let gone = Edit {
            start: 4,
            old_end: 9,
            new_end: 4,
        };
        assert_eq!(analysis.remapped(gone).tokens.len(), 2);
    }
}
