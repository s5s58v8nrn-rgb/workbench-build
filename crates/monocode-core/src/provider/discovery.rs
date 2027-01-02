//! Some unrelated programs also install `pi`, `omp`, `fx` or `grok`. As in the
//! legacy binary resolver, verify their CLI contract before marking them installed.
use super::*;
use std::sync::{Arc, Condvar, OnceLock};
use std::time::Instant;

const NEGATIVE_TTL: Duration = Duration::from_secs(30);

struct CacheEntry {
    modified: Option<std::time::SystemTime>,
    valid: bool,
    checked_at: Instant,
}
struct ProbeFlight {
    result: Mutex<Option<bool>>,
    ready: Condvar,
}
impl ProbeFlight {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            result: Mutex::new(None),
            ready: Condvar::new(),
        })
    }
    fn finish(&self, valid: bool) {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(valid);
            self.ready.notify_all();
        }
    }
    fn wait(&self) -> bool {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = self.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.unwrap_or(false)
    }
}
#[derive(Default)]
struct DiscoveryState {
    cache: HashMap<(Kind, PathBuf), CacheEntry>,
    in_flight: HashMap<(Kind, PathBuf), Arc<ProbeFlight>>,
}

pub(super) fn matches(kind: Kind, path: &Path) -> bool {
    if kind == Kind::Cursor {
        if path.components().any(|p| p.as_os_str() == ".grok") {
            return false;
        }
        if path.file_stem().is_some_and(|name| name == "agent") {
            // Inspect only one symlink hop, as in the Tauri resolver. Never
            // mistake Grok's unrelated `agent` shim for Cursor.
            return std::fs::read_link(path).ok().is_some_and(|target| {
                target
                    .to_string_lossy()
                    .to_lowercase()
                    .contains("cursor-agent")
            });
        }
    }
    if !matches!(kind, Kind::Pi | Kind::Omp | Kind::Fx | Kind::Grok) {
        return true;
    }
    static STATE: OnceLock<Mutex<DiscoveryState>> = OnceLock::new();
    let state = STATE.get_or_init(Default::default);
    matches_with(state, kind, path, || probe_help(kind, path))
}

fn matches_with(
    state: &Mutex<DiscoveryState>,
    kind: Kind,
    path: &Path,
    probe: impl FnOnce() -> bool,
) -> bool {
    let key = (kind, path.to_path_buf());
    let modified = path.metadata().ok().and_then(|m| m.modified().ok());
    let flight = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.cache.get(&key) {
            if entry.modified == modified {
                if entry.valid {
                    return true;
                }
                if entry.checked_at.elapsed() < NEGATIVE_TTL {
                    return false;
                }
            }
        }
        if let Some(existing) = guard.in_flight.get(&key) {
            let waiter = Arc::clone(existing);
            drop(guard);
            return waiter.wait();
        }
        let created = ProbeFlight::new();
        guard.in_flight.insert(key.clone(), Arc::clone(&created));
        created
    };
    struct FlightGuard<'a> {
        state: &'a Mutex<DiscoveryState>,
        key: (Kind, PathBuf),
        flight: Arc<ProbeFlight>,
        active: bool,
    }
    impl Drop for FlightGuard<'_> {
        fn drop(&mut self) {
            if !self.active {
                return;
            }
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .in_flight
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.flight))
            {
                guard.in_flight.remove(&self.key);
            }
            drop(guard);
            self.flight.finish(false);
        }
    }
    let mut flight_guard = FlightGuard {
        state,
        key: key.clone(),
        flight: Arc::clone(&flight),
        active: true,
    };
    let valid = probe();
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .in_flight
            .get(&key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &flight))
        {
            guard.in_flight.remove(&key);
        }
        guard.cache.insert(
            key,
            CacheEntry {
                modified,
                valid,
                checked_at: Instant::now(),
            },
        );
    }
    flight.finish(valid);
    flight_guard.active = false;
    valid
}

fn probe_help(kind: Kind, path: &Path) -> bool {
    let mut command = Command::new(path);
    command
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::scm::shell::apply_gui_env(&mut command);
    process::isolate_background(&mut command);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let _registration = process::register(child.id());
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.take(64 * 1024).read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let text = rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
    process::terminate(&mut child);
    drop(rx);
    let _ = reader.join();
    help_matches(kind, &text.to_lowercase())
}
fn help_matches(kind: Kind, text: &str) -> bool {
    match kind {
        Kind::Pi | Kind::Omp => text.contains("--mode") && text.contains("rpc"),
        Kind::Fx => {
            text.contains("acp") && (text.contains("fx.sh") || text.contains("coding agent"))
        }
        Kind::Grok => text.contains("agent") && (text.contains("x.ai") || text.contains("grok")),
        _ => true,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unrelated_binaries_with_the_same_name() {
        assert!(!help_matches(
            Kind::Fx,
            "fx: command-line json processing tool"
        ));
        assert!(help_matches(
            Kind::Fx,
            "fx: coding agent. acp stdio. https://fx.sh"
        ));
        assert!(!help_matches(
            Kind::Pi,
            "pi: print digits of pi --precision"
        ));
        assert!(help_matches(Kind::Pi, "pi --mode rpc"));
        assert!(help_matches(Kind::Grok, "grok build: x.ai agent stdio"));
    }

    #[test]
    fn coalesces_concurrent_probes_and_caches_negative_results() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        };
        let state = Mutex::new(DiscoveryState::default());
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("pi");
        std::fs::write(&bin, "stub").unwrap();
        let calls = AtomicUsize::new(0);
        let barrier = Barrier::new(8);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                handles.push(scope.spawn(|| {
                    barrier.wait();
                    matches_with(&state, Kind::Pi, &bin, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(20));
                        false
                    })
                }));
            }
            for handle in handles {
                assert!(!handle.join().unwrap());
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Subsequent call within NEGATIVE_TTL reuses cached failure without probing.
        let again = matches_with(&state, Kind::Pi, &bin, || {
            calls.fetch_add(1, Ordering::SeqCst);
            true
        });
        assert!(!again);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
