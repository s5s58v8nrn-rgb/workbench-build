//! Native OpenCode HTTP/SSE transport, ported from the Tauri adapter.
//! v1 owns a local `serve` child; v2 connects to OpenCode's managed service,
//! except for threads with app access, which need their own `serve` child.
use super::*;
use std::collections::VecDeque;
use std::sync::OnceLock;
mod client;
mod events;
use client::Client;

enum Wire {
    /// Look at the cancel flag, controls and publications again.
    Wake,
    Connected,
    Frame(Value),
    Ended(String),
    Admitted(Result<Option<String>, String>),
    Steered(crate::follow_up::Message, Result<Option<String>, String>),
}
struct StreamStop {
    stopped: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<std::net::TcpStream>>>,
}
impl Drop for StreamStop {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(socket) = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}
struct Server {
    child: std::process::Child,
    url: String,
    password: Option<String>,
    _registration: process::Registration,
    _account: crate::accounts::Tracked,
}
impl Drop for Server {
    fn drop(&mut self) {
        process::terminate(&mut self.child);
    }
}
struct Idle {
    token: u64,
    server: Server,
    session: String,
    account_id: String,
    cwd: PathBuf,
    key: String,
    at: Instant,
    owner: Option<i64>,
}
pub(super) struct RetiredIdle(#[allow(dead_code)] Vec<Idle>);
fn idle() -> &'static Mutex<Vec<Idle>> {
    static IDLE: OnceLock<Mutex<Vec<Idle>>> = OnceLock::new();
    IDLE.get_or_init(Default::default)
}
pub(super) fn configure(limit: usize) {
    if parked::idle_limit() != limit.min(5) {
        parked::configure(limit);
    }
}
pub(super) fn has_idle() -> bool {
    !idle().lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}
pub(super) fn idle_entries() -> Vec<(u64, Instant, Option<i64>)> {
    idle()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|entry| (entry.token, entry.at, entry.owner))
        .collect()
}
pub(super) fn take_idle_for_retire(tokens: &std::collections::HashSet<u64>) -> RetiredIdle {
    let mut pool = idle().lock().unwrap_or_else(|e| e.into_inner());
    let mut retired = Vec::new();
    let mut index = 0;
    while index < pool.len() {
        if tokens.contains(&pool[index].token) {
            retired.push(pool.remove(index));
        } else {
            index += 1;
        }
    }
    RetiredIdle(retired)
}
pub(super) fn reap_expired_idle(ttl: Duration) -> Option<Duration> {
    let limit = parked::idle_limit();
    let (retired, next) = {
        let mut pool = idle().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut next: Option<Duration> = None;
        let mut index = 0;
        while index < pool.len() {
            let elapsed = pool[index].at.elapsed();
            if limit == 0
                || elapsed >= ttl
                || pool[index].server.child.try_wait().ok().flatten().is_some()
            {
                retired.push(pool.remove(index));
            } else {
                let remaining = ttl.saturating_sub(elapsed);
                next = Some(match next {
                    Some(cur) => cur.min(remaining),
                    None => remaining,
                });
                index += 1;
            }
        }
        (retired, next)
    };
    drop(retired);
    next
}
pub(super) fn discard_worktree(cwd: &Path) {
    let retired = {
        let mut pool = idle().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut index = 0;
        while index < pool.len() {
            if crate::files::is_equal_or_inside(
                &pool[index].cwd.to_string_lossy(),
                &cwd.to_string_lossy(),
            ) {
                retired.push(pool.remove(index));
            } else {
                index += 1;
            }
        }
        retired
    };
    drop(retired);
}
pub(super) fn forget_session(provider_id: &str, account_id: &str, cwd: &Path) {
    events::forget_session(provider_id, account_id, cwd);
    let retired = {
        let mut pool = idle().lock().unwrap_or_else(|e| e.into_inner());
        let mut retired = Vec::new();
        let mut index = 0;
        while index < pool.len() {
            if pool[index].session == provider_id
                && pool[index].account_id == account_id
                && pool[index].cwd == cwd
            {
                retired.push(pool.remove(index));
            } else {
                index += 1;
            }
        }
        retired
    };
    drop(retired);
}
fn park(mut server: Server, request: &Request, session: String) {
    if parked::idle_limit() == 0 || !matches!(server.child.try_wait(), Ok(None)) {
        return;
    }
    process::mark_idle(server.child.id(), true);
    {
        let mut pool = idle().lock().unwrap_or_else(|e| e.into_inner());
        pool.push(Idle {
            token: parked::next_token(),
            server,
            session,
            account_id: request.settings.account.id.clone(),
            cwd: request.cwd.clone(),
            key: parked::key(request),
            at: Instant::now(),
            owner: process::owner(),
        });
    }
    parked::enforce_idle_limit();
    parked::wake_watch();
}
fn command(request: &Request) -> Result<Command, String> {
    let mut command = Command::new(&request.binary);
    crate::scm::shell::apply_gui_env(&mut command);
    command.envs(&request.settings.environment);
    request.settings.account.apply(request.kind, &mut command)?;
    command
        .current_dir(&request.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process::isolate(&mut command);
    Ok(command)
}
const MAX_COMMAND_BYTES: usize = 8 * 1024 * 1024;

fn read_command_output(stream: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    stream
        .take(MAX_COMMAND_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read OpenCode command output: {e}"))?;
    if bytes.len() > MAX_COMMAND_BYTES {
        return Err(format!(
            "OpenCode command output exceeded {MAX_COMMAND_BYTES} byte limit"
        ));
    }
    // A non-UTF-8 banner must not discard the version line.
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn exec(request: &Request, args: &[&str], cancel: &AtomicBool) -> Result<String, String> {
    let mut child = command(request)?
        .args(args)
        .spawn()
        .map_err(|e| e.to_string())?;
    let _registration = process::register(child.id());
    let _account = crate::accounts::track(child.id(), request.kind, &request.settings.account);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let readers = [
        thread::spawn(move || read_command_output(stdout)),
        thread::spawn(move || read_command_output(stderr)),
    ];
    let started = Instant::now();
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("Stopped".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Ok(())
                } else {
                    Err(format!("OpenCode {} failed", args.join(" ")))
                };
            }
            Err(error) => break Err(error.to_string()),
            _ => {}
        }
        if started.elapsed() >= Duration::from_secs(30) {
            break Err(format!("OpenCode {} timed out", args.join(" ")));
        }
        thread::sleep(TICK);
    };
    process::terminate(&mut child);
    let [stdout, stderr] = readers.map(|reader| {
        reader
            .join()
            .map_err(|_| "OpenCode command reader stopped".to_owned())
            .and_then(|output| output)
    });
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    let mut text = stdout?;
    text.push_str(&stderr?);
    result.map(|_| text.clone()).map_err(|error: String| {
        if text.trim().is_empty() {
            error
        } else {
            format!("{error}: {}", text.trim())
        }
    })
}
#[derive(Clone, PartialEq, Eq)]
struct BinaryStamp {
    resolved: PathBuf,
    modified: std::time::SystemTime,
    len: u64,
}
struct CachedGeneration {
    binary: PathBuf,
    stamp: BinaryStamp,
    v2: bool,
}
fn version_cache() -> &'static Mutex<Vec<CachedGeneration>> {
    static CACHE: OnceLock<Mutex<Vec<CachedGeneration>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}
fn binary_stamp(binary: &Path) -> Option<BinaryStamp> {
    if !binary.is_absolute() {
        return None;
    }
    let meta = std::fs::metadata(binary).ok()?;
    let modified = meta.modified().ok()?;
    let resolved = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    Some(BinaryStamp {
        resolved,
        modified,
        len: meta.len(),
    })
}
fn parse_generation(output: &str) -> Result<bool, String> {
    // No word boundaries: `v1.14.20` and ANSI-colored output must still match,
    // as with the Tauri parser.
    static VERSION_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = VERSION_RE.get_or_init(|| regex::Regex::new(r"(\d+)\.(\d+)\.(\d+)").unwrap());
    let version = re.captures(output).ok_or_else(|| {
        format!(
            "Unable to determine OpenCode version from {:?}. MonoCode requires v1.14.19 or newer.",
            output.trim().chars().take(200).collect::<String>()
        )
    })?;
    let components: Vec<u64> = (1..=3).map(|ix| version[ix].parse().unwrap_or(0)).collect();
    match components[0] {
        1 if components.as_slice() >= [1, 14, 19].as_slice() => Ok(false),
        2 if components.as_slice() >= [2, 0, 15].as_slice() => Ok(true),
        1 => Err(format!(
            "OpenCode v{} is too old. Upgrade to v1.14.19 or newer.",
            &version[0]
        )),
        2 => Err(format!(
            "OpenCode v{} is too old. Upgrade to v2.0.15 or newer.",
            &version[0]
        )),
        _ => Err(format!(
            "OpenCode v{} is not supported. MonoCode supports OpenCode v1 and v2.",
            &version[0]
        )),
    }
}
fn generation(request: &Request, cancel: &AtomicBool) -> Result<bool, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    let stamp = binary_stamp(&request.binary);
    if let Some(stamp) = &stamp {
        let mut cache = version_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = cache
            .iter()
            .position(|entry| entry.binary == request.binary && entry.stamp == *stamp)
        {
            let entry = cache.remove(index);
            let v2 = entry.v2;
            cache.push(entry);
            return Ok(v2);
        }
    }
    let output = exec(request, &["--version"], cancel)?;
    let v2 = parse_generation(&output)?;
    if let Some(stamp) = stamp {
        if binary_stamp(&request.binary).as_ref() == Some(&stamp) {
            let mut cache = version_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|entry| entry.binary != request.binary);
            cache.push(CachedGeneration {
                binary: request.binary.clone(),
                stamp,
                v2,
            });
            if cache.len() > 64 {
                cache.remove(0);
            }
        }
    }
    Ok(v2)
}
fn service_url(output: &str) -> Option<String> {
    static SERVICE_URL_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = SERVICE_URL_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)^https?://(?:127\.0\.0\.1|localhost):\d+/?$").unwrap()
    });
    output
        .lines()
        .map(str::trim)
        .find(|line| re.is_match(line))
        .map(|line| line.trim_end_matches('/').into())
}
/// OpenCode's shared v2 service is started once, outside any thread, so its
/// shell tools never see a thread's app credentials. Threads with app access
/// (/operator and Monos) run their own `serve` child instead.
fn shared_service(request: &Request, v2: bool) -> bool {
    v2 && !request
        .settings
        .environment
        .contains_key("MONOCODE_APP_ENDPOINT")
}
fn serve_command(
    request: &Request,
    port: u16,
    v2: bool,
) -> Result<(Command, Option<String>), String> {
    let mut command = command(request)?;
    // v2 `serve` requires Basic auth; choose the password instead of parsing it.
    // OpenCode prefers OPENCODE_PASSWORD over OPENCODE_SERVER_PASSWORD, so set
    // the former to override any inherited value the client would not know.
    let password = v2.then(|| uuid::Uuid::new_v4().simple().to_string());
    if let Some(password) = &password {
        command.env("OPENCODE_PASSWORD", password);
    }
    command.args(["serve", "--hostname=127.0.0.1", &format!("--port={port}")]);
    Ok((command, password))
}
fn server_url(reader: &mut impl BufRead) -> Result<Option<String>, String> {
    loop {
        let bytes = match parked::read_line_limited(reader, parked::MAX_LINE_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(None),
            Err(parked::LineReadError::Exceeded { limit }) => {
                return Err(format!(
                    "OpenCode server startup line exceeded {limit} byte limit"
                ));
            }
            Err(parked::LineReadError::Io(error)) => return Err(error),
        };
        let line = String::from_utf8_lossy(&bytes);
        if line.to_ascii_lowercase().contains("listening") {
            if let Some(url) = line
                .split_whitespace()
                .find(|part| part.starts_with("http://") || part.starts_with("https://"))
            {
                return Ok(Some(url.trim_end_matches([',', '.', ';']).to_owned()));
            }
        }
    }
}

fn connect(
    request: &Request,
    cancel: &AtomicBool,
    v2: bool,
) -> Result<(Client, Option<Server>), String> {
    let directory = request.cwd.to_string_lossy().into_owned();
    if shared_service(request, v2) {
        let mut url = exec(request, &["service", "status"], cancel)
            .ok()
            .and_then(|output| service_url(&output));
        if url.is_none() {
            url = service_url(&exec(request, &["service", "start"], cancel)?);
            if url.is_none() {
                url = service_url(&exec(request, &["service", "status"], cancel)?);
            }
        }
        let url = url.ok_or("OpenCode background service did not report a local URL.")?;
        let password = exec(request, &["service", "get", "password"], cancel)?
            .trim()
            .to_owned();
        if password.is_empty() {
            return Err("OpenCode background service did not report a password.".into());
        }
        return Ok((Client::new(url, directory, true, Some(password)), None));
    }
    if let Some(id) = request.provider_id.as_deref() {
        let found = {
            let mut pool = idle().lock().unwrap_or_else(|e| e.into_inner());
            let key = parked::key(request);
            pool.iter()
                .position(|idle| idle.session == id && idle.key == key)
                .map(|index| pool.remove(index))
        };
        if let Some(mut found) = found {
            if parked::idle_limit() > 0
                && found.at.elapsed() < parked::IDLE_TTL
                && matches!(found.server.child.try_wait(), Ok(None))
            {
                process::mark_idle(found.server.child.id(), false);
                return Ok((
                    Client::new(
                        found.server.url.clone(),
                        directory,
                        v2,
                        found.server.password.clone(),
                    ),
                    Some(found.server),
                ));
            }
        }
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    drop(listener);
    let (mut command, password) = serve_command(request, port, v2)?;
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let registration = process::register(child.id());
    let account = crate::accounts::track(child.id(), request.kind, &request.settings.account);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    // Each pipe reports at most one result. Keep draining server logs
    // in fixed-size chunks after startup, even if a log has no newline.
    let (send, receive) = mpsc::sync_channel(2);
    for stream in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)] {
        let send = send.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stream);
            match server_url(&mut reader) {
                Ok(Some(url)) => {
                    let _ = send.send(Ok(url));
                }
                Err(error) => {
                    let _ = send.send(Err(error));
                }
                Ok(None) => return,
            }
            drop(send);
            let _ = std::io::copy(&mut reader, &mut std::io::sink());
        });
    }
    drop(send);
    let mut server = Server {
        child,
        url: String::new(),
        password,
        _registration: registration,
        _account: account,
    };
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Stopped".into());
        }
        match receive.recv_timeout(TICK) {
            Ok(Err(error)) => return Err(error),
            Ok(Ok(url)) => {
                server.url = url.clone();
                let client = Client::new(url, directory, v2, server.password.clone());
                return Ok((client, Some(server)));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("OpenCode server exited before reporting a URL".into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !matches!(server.child.try_wait(), Ok(None)) {
                    return Err("OpenCode server exited before it was ready".into());
                }
            }
        }
        if started.elapsed() >= Duration::from_secs(30) {
            return Err("OpenCode server startup timed out".into());
        }
    }
}

pub(super) fn run(
    mut request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<mpsc::Receiver<Control>>,
    probe: bool,
    compact: bool,
    before_prompt: impl FnOnce() -> Result<(), String>,
    mut emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<Option<Value>, String> {
    let v2 = generation(&request, &cancel)?;
    if probe {
        return catalog(&request, &cancel, v2).map(Some);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    request.prompt = commands::prepare_prompt(
        Kind::OpenCode,
        request
            .settings
            .prepared_prompt
            .as_deref()
            .unwrap_or(&request.prompt),
        &request.cwd.to_string_lossy(),
        &request.settings.attachments,
    )?;
    let (client, mut server) = connect(&request, &cancel, v2)?;
    before_prompt()?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    let session = client.session(&request)?;
    if request.provider_id.is_some() {
        let _ = client.repair_unsupported_file_turn(&session);
    }
    request.provider_id = Some(session.clone());
    emit(vec![Event::SessionId(session.clone())])?;
    let mut state = events::State::new(request.clone(), session.clone(), compact);
    let (frames, send, receive) =
        client::event_channel(client::MAX_SSE_QUEUE_FRAMES, client::MAX_SSE_QUEUE_BYTES);
    let stop = StreamStop {
        stopped: Arc::new(AtomicBool::new(false)),
        socket: Arc::new(Mutex::new(None)),
    };
    client.events(frames, stop.stopped.clone(), stop.socket.clone());
    let controls = controls.map(|controls| {
        let send = send.clone();
        forward_controls(controls, move || send.wake())
    });
    let visuals = crate::visual_bridge::configured(&request.settings.environment);
    let publication = send.clone();
    let visuals_wake = visuals
        && crate::visual_bridge::wake_on_publish(
            &request.settings.environment,
            Arc::new(move || publication.wake()),
        );
    let idle = if visuals && !visuals_wake {
        TICK
    } else if controls.is_some() {
        IDLE
    } else {
        IDLE_POLLED
    };
    let started = Instant::now();
    let mut connected = false;
    let mut steering = false;
    let mut queue = VecDeque::new();
    let result = (|| -> Result<(), String> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Stopped".into());
            }
            if let Some(controls) = &controls {
                while let Ok(control) = controls.try_recv() {
                    if let Decision::Steer(message) = control.decision {
                        queue.push_back(message);
                    } else {
                        let events = state.respond(&client, control)?;
                        if !events.is_empty() {
                            emit(events)?;
                        }
                    }
                }
            }
            if connected && state.admitted && !steering {
                if let Some(message) = queue.pop_front() {
                    steering = true;
                    let client = client.clone();
                    let session = session.clone();
                    let mut request = request.clone();
                    let send = send.clone();
                    thread::spawn(move || {
                        request.settings.attachments = message.attachments.clone();
                        let result = commands::prepare_prompt(
                            Kind::OpenCode,
                            message.prepared_prompt.as_deref().unwrap_or(&message.text),
                            &request.cwd.to_string_lossy(),
                            &message.attachments,
                        )
                        .and_then(|prompt| {
                            request.prompt = prompt;
                            client.prompt(&request, &session, true, false)
                        });
                        send.receipt(Wire::Steered(message, result));
                    });
                }
            }
            match receive.recv_timeout(idle) {
                Ok(Wire::Wake) => {}
                Ok(Wire::Connected) => {
                    connected = true;
                    let client = client.clone();
                    let request = request.clone();
                    let session = session.clone();
                    let send = send.clone();
                    thread::spawn(move || {
                        send.receipt(Wire::Admitted(
                            client.prompt(&request, &session, false, compact),
                        ));
                    });
                }
                Ok(Wire::Frame(event)) => {
                    let events = state.frame(&client, event, controls.is_some())?;
                    if !events.is_empty() {
                        emit(events)?;
                    }
                }
                Ok(Wire::Admitted(result)) => {
                    state.admit(result?);
                    if compact && !v2 {
                        return emit(vec![Event::Done]);
                    }
                    if !compact {
                        emit(vec![Event::Ready])?;
                    }
                }
                Ok(Wire::Steered(message, result)) => {
                    steering = false;
                    match result {
                        Ok(_) => {
                            state.protocol.text_key = None;
                            emit(vec![Event::FollowUp(message)])?;
                        }
                        Err(error) => emit(vec![Event::FollowUpFailed {
                            id: message.id,
                            error,
                        }])?,
                    }
                }
                Ok(Wire::Ended(error)) => return Err(error),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("OpenCode event stream ended unexpectedly.".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Give buffered text and the stream's precise error priority.
                    if let Some(server) = server.as_mut() {
                        if !matches!(server.child.try_wait(), Ok(None)) {
                            return Err("OpenCode server exited".into());
                        }
                    }
                }
            }
            if state.reconcile_due(Instant::now()) {
                let events = state.reconcile(&client);
                if !events.is_empty() {
                    emit(events)?;
                }
            }
            if let Some(result) = state.terminal.take() {
                result?;
                return emit(vec![Event::Done]);
            }
            if visuals {
                emit(Vec::new())?;
            }
            if !connected && started.elapsed() >= Duration::from_secs(30) {
                return Err("OpenCode event stream startup timed out".into());
            }
            if compact && started.elapsed() >= Duration::from_secs(30 * 60) {
                return Err("OpenCode compaction timed out".into());
            }
            if request.settings.text_only && started.elapsed() >= Duration::from_secs(45) {
                return Err("Background text request timed out".into());
            }
        }
    })();
    // Release both a full queue and a silent reader before abort HTTP calls.
    drop(receive);
    drop(stop);
    if result.is_err() {
        state.cancel(&client);
    }
    // Stop aborts the prompt while retaining the local HTTP server, just as
    // cancelOpenCodeTurn does. A transport failure still retires its server.
    if result.is_ok() || cancel.load(Ordering::Relaxed) {
        if let Some(server) = server.take() {
            park(server, &request, session);
        }
    }
    result.map(|_| None)
}

fn catalog(request: &Request, cancel: &AtomicBool, v2: bool) -> Result<Value, String> {
    let mut models = Vec::new();
    let mut agents = Vec::new();
    if v2 {
        let (mut client, _) = connect(request, cancel, true)?;
        client.directory.clear();
        let raw = client.request("GET", &client.path("/model"), None)?;
        let providers = client.request("GET", &client.path("/provider"), None)?;
        let raw_agents = client
            .request("GET", &client.path("/agent"), None)
            .unwrap_or_else(|_| json!([]));
        for agent in raw_agents.as_array().into_iter().flatten() {
            let id = agent["id"]
                .as_str()
                .or_else(|| agent["name"].as_str())
                .unwrap_or("");
            let primary = agent["mode"]
                .as_str()
                .is_none_or(|mode| matches!(mode, "primary" | "all"));
            if primary
                && !id.is_empty()
                && agent["hidden"] != true
                && !matches!(id, "compaction" | "summary" | "title")
            {
                agents.push(json!({"value":id,"name":agent["name"].as_str().unwrap_or(id)}));
            }
        }
        for row in raw.as_array().into_iter().flatten() {
            let Some(provider) = row["providerID"].as_str() else {
                continue;
            };
            let Some(raw_id) = row["id"].as_str().or_else(|| row["modelID"].as_str()) else {
                continue;
            };
            if row["enabled"] == false {
                continue;
            }
            let id = raw_id
                .strip_prefix(&format!("{provider}/"))
                .unwrap_or(raw_id);
            let provider_name = providers
                .as_array()
                .into_iter()
                .flatten()
                .find(|p| p["id"] == provider)
                .and_then(|p| p["name"].as_str())
                .unwrap_or(provider);
            models.push(catalog_row(
                &format!("{provider}/{id}"),
                row,
                Some(provider_name),
                &agents,
            ));
        }
    } else {
        if let Ok(output) = exec(request, &["agent", "list"], cancel) {
            static AGENT_LINE_RE: OnceLock<regex::Regex> = OnceLock::new();
            let re =
                AGENT_LINE_RE.get_or_init(|| regex::Regex::new(r"^(.+)\s+\((\S+)\)\s*$").unwrap());
            for line in output.lines() {
                if let Some(row) = re.captures(line) {
                    let id = row[1].trim();
                    if matches!(&row[2], "primary" | "all")
                        && !matches!(id, "compaction" | "summary" | "title")
                    {
                        agents.push(json!({"value":id,"name":id}));
                    }
                }
            }
        }
        let output = exec(request, &["models", "--verbose"], cancel)?;
        static MODEL_SLUG_RE: OnceLock<regex::Regex> = OnceLock::new();
        let slug = MODEL_SLUG_RE.get_or_init(|| regex::Regex::new(r"^(\S+/\S+)\s*$").unwrap());
        let mut current: Option<String> = None;
        let mut json = String::new();
        for line in output.lines() {
            let next = slug.captures(line).map(|row| row[1].to_owned());
            if next.is_some() {
                if let Some(id) = current.take() {
                    if let Ok(row) = serde_json::from_str::<Value>(&json) {
                        models.push(catalog_row(&id, &row, None, &agents));
                    }
                }
                json.clear();
                current = next;
            } else if current.is_some() {
                json.push_str(line);
                json.push('\n');
            }
        }
        if let Some(id) = current {
            if let Ok(row) = serde_json::from_str::<Value>(&json) {
                models.push(catalog_row(&id, &row, None, &agents));
            }
        }
    }
    models.sort_by_key(|row| row["name"].as_str().unwrap_or("").to_lowercase());
    Ok(json!({"availableModels":models}))
}
fn catalog_row(id: &str, row: &Value, provider: Option<&str>, agents: &[Value]) -> Value {
    let mut variants: Vec<Value> = if let Some(rows) = row["variants"].as_array() {
        rows.iter()
            .filter_map(|row| row["id"].as_str().map(|id| json!({"value":id,"name":id})))
            .collect()
    } else {
        row["variants"]
            .as_object()
            .into_iter()
            .flat_map(|rows| rows.keys())
            .map(|id| json!({"value":id,"name":id}))
            .collect()
    };
    let order = [
        "none",
        "minimal",
        "low",
        "medium",
        "high",
        "xhigh",
        "extra-high",
        "max",
        "ultra",
    ];
    variants.sort_by_key(|row| {
        let value = row["value"].as_str().unwrap_or("").to_lowercase();
        (
            order
                .iter()
                .position(|rank| *rank == value)
                .unwrap_or(usize::MAX),
            value,
        )
    });
    let mut config = Vec::new();
    let provider_id = id.split('/').next().unwrap_or("");
    if !variants.is_empty() {
        let preferred = if provider_id == "anthropic" || provider_id.starts_with("google") {
            ["high", ""]
        } else {
            ["medium", "high"]
        };
        let selected = preferred
            .iter()
            .find_map(|preferred| variants.iter().find(|row| row["value"] == *preferred))
            .unwrap_or(&variants[0])["value"]
            .clone();
        config.push(json!({"id":"variant","name":"Variant","type":"select","currentValue":selected,"options":variants}));
    }
    if !agents.is_empty() {
        let selected = agents
            .iter()
            .find(|row| row["value"] == "build")
            .unwrap_or(&agents[0])["value"]
            .clone();
        config.push(json!({"id":"agent","name":"Agent","type":"select","currentValue":selected,"options":agents}));
    }
    let name = row["name"].as_str().unwrap_or(id);
    let name = provider
        .map(|provider| format!("{name} · {provider}"))
        .unwrap_or_else(|| name.into());
    json!({"modelId":id,"name":name,"configOptions":config})
}
pub(super) fn rewind(
    request: &Request,
    _before_turn: Option<&str>,
) -> Result<String, rewind::RewindError> {
    let cancel = AtomicBool::new(false);
    let session = request
        .provider_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or("The conversation has no saved provider session to rewind")?;
    // Retire every warm launch configuration for this binding before changing
    // durable history, including a process parked with an older model.
    forget_session(session, &request.settings.account.id, &request.cwd);
    let v2 = generation(request, &cancel)?;
    let (client, server) = connect(request, &cancel, v2)?;
    let messages = client.request(
        "GET",
        &client.path(&format!("/session/{}/message", client::encode(session))),
        None,
    )?;
    let mut candidates: Vec<_> = messages
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let info = row.get("info").unwrap_or(row);
            if info["role"] == "user" || info["type"] == "user" {
                info["id"]
                    .as_str()
                    .map(|id| (id.to_owned(), info["time"]["created"].as_f64()))
            } else {
                None
            }
        })
        .collect();
    if candidates.iter().all(|(_, time)| time.is_some()) {
        candidates.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    }
    let message = candidates
        .last()
        .map(|(id, _)| id)
        .ok_or("OpenCode did not expose the last user message")?;
    let result = client.revert(session, message);
    result.map_err(|message| rewind::RewindError {
        message,
        provider_may_have_changed: true,
    })?;
    // A reverted history must never be resumed by the old warm generation.
    drop(server);
    Ok(session.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_access_threads_skip_the_shared_v2_service() {
        let mut request = Request {
            kind: Kind::OpenCode,
            binary: PathBuf::from("opencode"),
            cwd: PathBuf::from("/project"),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Settings::default(),
        };
        assert!(shared_service(&request, true));
        assert!(!shared_service(&request, false));
        request
            .settings
            .environment
            .insert("MONOCODE_APP_ENDPOINT".into(), "127.0.0.1:1".into());
        assert!(!shared_service(&request, true));
    }

    #[test]
    fn serve_password_overrides_an_inherited_opencode_password() {
        let mut request = Request {
            kind: Kind::OpenCode,
            binary: PathBuf::from("opencode"),
            cwd: PathBuf::from("/project"),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Settings::default(),
        };
        request
            .settings
            .environment
            .insert("OPENCODE_PASSWORD".into(), "inherited".into());
        let (command, password) = serve_command(&request, 4096, true).unwrap();
        let password = password.expect("v2 serve needs a password");
        assert_ne!(password, "inherited");
        let sent = command
            .get_envs()
            .find(|(key, _)| *key == "OPENCODE_PASSWORD")
            .and_then(|(_, value)| value);
        assert_eq!(sent, Some(std::ffi::OsStr::new(&password)));

        let (command, password) = serve_command(&request, 4096, false).unwrap();
        assert_eq!(password, None);
        let sent = command
            .get_envs()
            .find(|(key, _)| *key == "OPENCODE_PASSWORD")
            .and_then(|(_, value)| value);
        assert_eq!(sent, Some(std::ffi::OsStr::new("inherited")));
    }

    #[cfg(unix)]
    #[test]
    fn opencode_idle_reuse_is_not_killed_by_stale_token_or_earlier_expiry() {
        const CHILD: &str = "MONOCODE_OPENCODE_IDLE_REUSE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "provider::opencode::tests::opencode_idle_reuse_is_not_killed_by_stale_token_or_earlier_expiry",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let request = Request {
            kind: Kind::OpenCode,
            binary: dir.path().join("never-start-a-real-server"),
            cwd: dir.path().into(),
            prompt: "hello".into(),
            provider_id: Some("ses-reuse".into()),
            model: None,
            settings: Settings::default(),
        };
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 60"]);
        process::isolate(&mut cmd);
        let child = cmd.spawn().unwrap();
        let pid = child.id();
        let server = Server {
            _registration: process::register(pid),
            _account: crate::accounts::track(pid, Kind::OpenCode, &request.settings.account),
            child,
            url: "http://127.0.0.1:1".into(),
            password: None,
        };

        parked::configure(2);
        parked::keep(Vec::new());
        park(server, &request, "ses-reuse".into());
        let first_token = idle_entries()[0].0;

        // Simulate 20 rapid take + re-park cycles on the same server process:
        // each re-park receives a fresh token and timestamp without spawning a
        // dedicated 3-minute sleep thread.
        let mut latest_token = first_token;
        for _ in 0..20 {
            let (_, taken) = connect(&request, &AtomicBool::new(false), false).unwrap();
            let taken = taken.unwrap();
            assert_eq!(taken.child.id(), pid);
            assert!(idle_entries().is_empty());
            park(taken, &request, "ses-reuse".into());
            let entries = idle_entries();
            assert_eq!(entries.len(), 1);
            assert_ne!(entries[0].0, latest_token);
            latest_token = entries[0].0;
        }

        // A stale eviction decision referencing the initial park token must not
        // kill the reused server.
        let stale = std::collections::HashSet::from([first_token]);
        drop(take_idle_for_retire(&stale));
        assert_eq!(idle_entries().len(), 1);
        assert_eq!(idle_entries()[0].0, latest_token);

        // Not expired before TTL, and reaped once past TTL.
        assert!(reap_expired_idle(Duration::from_secs(180)).is_some());
        assert_eq!(idle_entries().len(), 1);
        assert!(reap_expired_idle(Duration::ZERO).is_none());
        assert!(idle_entries().is_empty());

        parked::configure(0);
    }

    #[cfg(unix)]
    #[test]
    fn generation_caches_by_path_and_mtime_and_invalidates_on_change() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let write_script = |path: &Path, trace: &Path, version: &str| {
            std::fs::write(
                path,
                format!(
                    "#!/bin/sh\nprintf 'hit\\n' >> '{}'\nprintf '{}\\n'\n",
                    trace.display(),
                    version
                ),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let bin_a = dir.path().join("opencode-a");
        let trace_a = dir.path().join("trace-a");
        write_script(&bin_a, &trace_a, "v1.14.20");

        let bin_b = dir.path().join("opencode-b");
        let trace_b = dir.path().join("trace-b");
        write_script(&bin_b, &trace_b, "v2.0.15");

        let make_request = |binary: &Path| Request {
            kind: Kind::OpenCode,
            binary: binary.to_path_buf(),
            cwd: dir.path().into(),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Settings::default(),
        };
        let req_a = make_request(&bin_a);
        let req_b = make_request(&bin_b);
        let cancel = AtomicBool::new(false);

        // 10 consecutive checks for the same path+mtime invoke --version once.
        for _ in 0..10 {
            assert!(!generation(&req_a, &cancel).unwrap());
        }
        assert_eq!(
            std::fs::read_to_string(&trace_a).unwrap().lines().count(),
            1
        );

        // A second path caches independently.
        for _ in 0..3 {
            assert!(generation(&req_b, &cancel).unwrap());
        }
        assert_eq!(
            std::fs::read_to_string(&trace_b).unwrap().lines().count(),
            1
        );

        // Updating the binary and its mtime invalidates the cache and re-caches v2.
        write_script(&bin_a, &trace_a, "v2.0.15");
        let future = std::time::SystemTime::now() + Duration::from_secs(5);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&bin_a)
            .unwrap()
            .set_modified(future)
            .unwrap();
        assert!(generation(&req_a, &cancel).unwrap());
        assert!(generation(&req_a, &cancel).unwrap());
        assert_eq!(
            std::fs::read_to_string(&trace_a).unwrap().lines().count(),
            2
        );

        // Cancelled requests still report Stopped even when cached.
        assert_eq!(
            generation(&req_a, &AtomicBool::new(true)).unwrap_err(),
            "Stopped"
        );

        // Failed probes are not cached and recover on the next call.
        let bin_flaky = dir.path().join("opencode-flaky");
        let trace_flaky = dir.path().join("trace-flaky");
        let marker = dir.path().join("flaky-once");
        std::fs::write(
            &bin_flaky,
            format!(
                "#!/bin/sh\nprintf 'hit\\n' >> '{}'\nif [ ! -f '{}' ]; then touch '{}'; exit 1; fi\nprintf 'v2.0.15\\n'\n",
                trace_flaky.display(),
                marker.display(),
                marker.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin_flaky, std::fs::Permissions::from_mode(0o700)).unwrap();
        let req_flaky = make_request(&bin_flaky);
        assert!(generation(&req_flaky, &cancel).is_err());
        assert!(generation(&req_flaky, &cancel).unwrap());
        assert!(generation(&req_flaky, &cancel).unwrap());
        assert_eq!(
            std::fs::read_to_string(&trace_flaky)
                .unwrap()
                .lines()
                .count(),
            2
        );
    }

    #[test]
    fn startup_and_command_readers_report_runaway_output() {
        let mut banner =
            BufReader::with_capacity(3, &b"banner\nListening on http://127.0.0.1:4321,\n"[..]);
        assert_eq!(
            server_url(&mut banner).unwrap().as_deref(),
            Some("http://127.0.0.1:4321")
        );
        let mut runaway = BufReader::new(std::io::repeat(b'x').take(1 << 30));
        let error = server_url(&mut runaway).unwrap_err();
        assert!(error.contains("startup line exceeded"), "{error}");
        let error = read_command_output(std::io::repeat(b'x').take(1 << 30)).unwrap_err();
        assert!(error.contains("command output exceeded"), "{error}");
    }
}
