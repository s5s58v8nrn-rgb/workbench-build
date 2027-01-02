//! Every visual's script runs on one thread of its own, so that a slow program
//! never costs the interface a frame. Views send events and get trees back.
use monocode_core::visual::{Node, VisualDocument, VisualRuntime};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

/// Interpreters kept across all conversations. A visual beyond this keeps its
/// last picture and starts over when it is used again.
pub(super) const BUDGET: usize = 24;

pub(super) type Reply = async_channel::Receiver<Result<Node, String>>;

#[derive(Default)]
struct ProgramFlags {
    evicted: AtomicBool,
    restarted: AtomicBool,
}

enum Job {
    Open(
        u64,
        VisualDocument,
        Arc<ProgramFlags>,
        async_channel::Sender<Result<Node, String>>,
    ),
    Restart(u64, async_channel::Sender<Result<Node, String>>),
    Event(
        u64,
        String,
        Value,
        async_channel::Sender<Result<Node, String>>,
    ),
    Close(u64),
}

static WORKER: LazyLock<mpsc::Sender<Job>> = LazyLock::new(|| {
    let (jobs, queue) = mpsc::channel();
    let started = std::thread::Builder::new()
        .name("visual-scripts".into())
        // Trees are decoded and checked recursively.
        .stack_size(4 * 1024 * 1024)
        .spawn(move || {
            let mut programs = Programs::new(BUDGET);
            while let Ok(job) = queue.recv() {
                // One program must not take the others' thread down.
                let run = std::panic::AssertUnwindSafe(|| programs.run(job));
                if std::panic::catch_unwind(run).is_err() {
                    log::error!("a visual script panicked");
                }
            }
        });
    if let Err(error) = started {
        log::error!("could not start the visual script thread: {error}");
    }
    jobs
});

/// One view's program. Its interpreter goes when this is dropped.
pub(super) struct Program {
    id: u64,
    flags: Arc<ProgramFlags>,
}
impl Program {
    pub(super) fn open(document: VisualDocument) -> (Self, Reply) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let flags = Arc::new(ProgramFlags::default());
        let (reply, tree) = async_channel::bounded(1);
        let _ = WORKER.send(Job::Open(id, document, flags.clone(), reply));
        (Self { id, flags }, tree)
    }
    pub(super) fn restart(&self) -> Reply {
        let (reply, tree) = async_channel::bounded(1);
        let _ = WORKER.send(Job::Restart(self.id, reply));
        tree
    }
    pub(super) fn event(&self, handler: String, value: Value) -> Reply {
        let (reply, tree) = async_channel::bounded(1);
        let _ = WORKER.send(Job::Event(self.id, handler, value, reply));
        tree
    }
    pub(super) fn is_evicted(&self) -> bool {
        self.flags.evicted.load(Ordering::Acquire)
    }
    pub(super) fn take_restarted(&self) -> bool {
        self.flags.restarted.swap(false, Ordering::AcqRel)
    }
}
impl Drop for Program {
    fn drop(&mut self) {
        let _ = WORKER.send(Job::Close(self.id));
    }
}

/// Wait for a tree. Tests run their executor by hand and cannot see the script
/// thread, so they wait for it here.
pub(super) async fn tree(reply: Reply) -> Result<Node, String> {
    let received = if cfg!(test) {
        reply.recv_blocking()
    } else {
        reply.recv().await
    };
    received.unwrap_or_else(|_| Err("Visual runtime is unavailable".into()))
}

struct Loaded {
    source: String,
    /// None once the budget went to other visuals.
    runtime: Option<VisualRuntime>,
    used: u64,
    flags: Arc<ProgramFlags>,
}
struct Programs {
    loaded: HashMap<u64, Loaded>,
    budget: usize,
    clock: u64,
}
impl Programs {
    fn new(budget: usize) -> Self {
        Self {
            loaded: HashMap::new(),
            budget,
            clock: 0,
        }
    }
    fn run(&mut self, job: Job) {
        match job {
            Job::Open(id, document, flags, reply) => {
                // The view scrolled away before its turn came.
                if reply.is_closed() {
                    return;
                }
                let tree = document.validate().and_then(|()| {
                    self.loaded.insert(
                        id,
                        Loaded {
                            source: document.source,
                            runtime: None,
                            used: 0,
                            flags,
                        },
                    );
                    self.start(id)
                });
                let _ = reply.try_send(tree);
            }
            Job::Restart(id, reply) => {
                if reply.is_closed() {
                    return;
                }
                let tree = self.start(id);
                let _ = reply.try_send(tree);
            }
            Job::Event(id, handler, value, reply) => {
                if reply.is_closed() {
                    return;
                }
                self.clock += 1;
                let tree = match self.loaded.get_mut(&id) {
                    None => Err("Visual runtime is unavailable".into()),
                    Some(Loaded {
                        runtime: Some(runtime),
                        used,
                        ..
                    }) => {
                        *used = self.clock;
                        runtime.dispatch(&handler, value)
                    }
                    // Its state went with the interpreter: show it afresh and
                    // mark that a restart happened so the view notifies the user.
                    Some(_) => {
                        let result = self.start(id);
                        if result.is_ok()
                            && let Some(program) = self.loaded.get(&id)
                        {
                            program.flags.restarted.store(true, Ordering::Release);
                        }
                        result
                    }
                };
                let _ = reply.try_send(tree);
            }
            Job::Close(id) => {
                self.loaded.remove(&id);
            }
        }
    }
    fn start(&mut self, id: u64) -> Result<Node, String> {
        self.clock += 1;
        while self.running() >= self.budget.max(1) {
            let Some(oldest) = self
                .loaded
                .values_mut()
                .filter(|program| program.runtime.is_some())
                .min_by_key(|program| program.used)
            else {
                break;
            };
            oldest.runtime = None;
            oldest.flags.evicted.store(true, Ordering::Release);
        }
        let program = self
            .loaded
            .get_mut(&id)
            .ok_or("Visual runtime is unavailable")?;
        let mut runtime = VisualRuntime::new(&program.source)?;
        let tree = runtime.render()?;
        program.runtime = Some(runtime);
        program.used = self.clock;
        program.flags.evicted.store(false, Ordering::Release);
        Ok(tree)
    }
    fn running(&self) -> usize {
        self.loaded
            .values()
            .filter(|program| program.runtime.is_some())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COUNTER: &str = "const s=visual.state({count:0}); return () => visual.column([visual.text(s.count),visual.button('Add',()=>s.count++)]);";

    fn open(programs: &mut Programs, id: u64, source: &str) -> Result<Node, String> {
        open_with_flags(programs, id, source).0
    }
    fn open_with_flags(
        programs: &mut Programs,
        id: u64,
        source: &str,
    ) -> (Result<Node, String>, Arc<ProgramFlags>) {
        let (reply, tree) = async_channel::bounded(1);
        let flags = Arc::new(ProgramFlags::default());
        let document = VisualDocument {
            id: format!("visual-{id}"),
            title: "Counter".into(),
            source: source.into(),
        };
        programs.run(Job::Open(id, document, flags.clone(), reply));
        (tree.try_recv().unwrap(), flags)
    }
    fn press(programs: &mut Programs, id: u64, shown: &Node) -> Result<Node, String> {
        let Node::Column { children, .. } = shown else {
            panic!("expected a column")
        };
        let Node::Button { handler, .. } = &children[1] else {
            panic!("expected a button")
        };
        let (reply, tree) = async_channel::bounded(1);
        programs.run(Job::Event(id, handler.clone(), Value::Null, reply));
        tree.try_recv().unwrap()
    }
    fn count(tree: &Node) -> &str {
        match tree {
            Node::Column { children, .. } => match &children[0] {
                Node::Text { text, .. } => text,
                _ => panic!("expected text"),
            },
            _ => panic!("expected a column"),
        }
    }

    #[test]
    fn interpreters_are_bounded_across_conversations_and_restart_when_used() {
        let mut programs = Programs::new(2);
        let first = open(&mut programs, 1, COUNTER).unwrap();
        let first = press(&mut programs, 1, &first).unwrap();
        assert_eq!(count(&first), "1");
        for id in 2..=10 {
            open(&mut programs, id, COUNTER).unwrap();
            assert!(programs.running() <= 2);
        }
        // The visual lost its interpreter. Using it starts it over, without an
        // error and without sending the old picture's event to the new program.
        let again = press(&mut programs, 1, &first).unwrap();
        assert_eq!(count(&again), "0");
        assert_eq!(programs.running(), 2);
        let again = press(&mut programs, 1, &again).unwrap();
        assert_eq!(count(&again), "1");
        for id in 1..=10 {
            programs.run(Job::Close(id));
        }
        assert!(programs.loaded.is_empty());
    }

    #[test]
    fn a_program_that_runs_too_long_leaves_the_others_working() {
        let mut programs = Programs::new(4);
        let shown = open(&mut programs, 1, COUNTER).unwrap();
        let endless = open(
            &mut programs,
            2,
            "while(true){} return () => visual.text('No');",
        );
        assert!(endless.unwrap_err().contains("time budget"));
        assert_eq!(
            count(&press(&mut programs, 1, &shown).unwrap()),
            "1",
            "a failed program must not stop the next one"
        );
    }

    #[test]
    fn a_view_that_left_before_its_turn_starts_no_interpreter() {
        let mut programs = Programs::new(4);
        let (reply, tree) = async_channel::bounded(1);
        drop(tree);
        let document = VisualDocument {
            id: "gone".into(),
            title: "Gone".into(),
            source: COUNTER.into(),
        };
        programs.run(Job::Open(
            1,
            document,
            Arc::new(ProgramFlags::default()),
            reply,
        ));
        assert!(programs.loaded.is_empty());
    }

    #[test]
    fn eviction_sets_evicted_flag_and_restart_restores_live_state() {
        let mut programs = Programs::new(2);
        let (first, flags) = open_with_flags(&mut programs, 1, COUNTER);
        let first = press(&mut programs, 1, &first.unwrap()).unwrap();
        assert_eq!(count(&first), "1");
        assert!(!flags.evicted.load(Ordering::Acquire));

        open(&mut programs, 2, COUNTER).unwrap();
        open(&mut programs, 3, COUNTER).unwrap();
        assert!(flags.evicted.load(Ordering::Acquire));

        // Explicit restart clears `evicted` so the next click dispatches cleanly.
        let (reply, tree) = async_channel::bounded(1);
        programs.run(Job::Restart(1, reply));
        let restarted = tree.try_recv().unwrap().unwrap();
        assert_eq!(count(&restarted), "0");
        assert!(!flags.evicted.load(Ordering::Acquire));
        assert!(!flags.restarted.load(Ordering::Acquire));
        let clicked = press(&mut programs, 1, &restarted).unwrap();
        assert_eq!(count(&clicked), "1");
    }
}
