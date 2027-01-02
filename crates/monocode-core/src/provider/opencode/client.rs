//! OpenCode's versioned HTTP API, matching opencodeClient.ts.
use super::*;
use base64::Engine;
use std::sync::Condvar;

const MAX_SSE_LINE_BYTES: usize = parked::MAX_LINE_BYTES;
const MAX_SSE_EVENT_BYTES: usize = MAX_SSE_LINE_BYTES;
pub(super) const MAX_SSE_QUEUE_FRAMES: usize = 64;
pub(super) const MAX_SSE_QUEUE_BYTES: usize = MAX_SSE_EVENT_BYTES;
const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
const MAX_HEADER_TOTAL_BYTES: usize = 256 * 1024;
const MAX_CHUNK_HEADER_BYTES: usize = 8 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

enum SseItem {
    Connected,
    // Parse on dequeue. A small JSON payload may expand into a large tree.
    Frame(Box<str>),
    Ended(String),
}
#[derive(Default)]
struct EventQueueState {
    // The turn loop runs one HTTP submission at a time. Reserve a slot even
    // when SSE is full and remember how many frames precede the receipt.
    receipt: Option<(usize, Wire)>,
    sse: VecDeque<SseItem>,
    sse_bytes: usize,
    woken: bool,
    sse_sender_gone: bool,
    closed: bool,
}
struct EventQueueShared {
    state: Mutex<EventQueueState>,
    max_frames: usize,
    max_bytes: usize,
    readable: Condvar,
    writable: Condvar,
}
impl EventQueueShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, EventQueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(super) struct EventSender(Arc<EventQueueShared>);
#[derive(Clone)]
pub(super) struct EventControl(Arc<EventQueueShared>);
pub(super) struct EventReceiver(Arc<EventQueueShared>);

pub(super) fn event_channel(
    max_frames: usize,
    max_bytes: usize,
) -> (EventSender, EventControl, EventReceiver) {
    assert!(max_frames > 0 && max_bytes > 0);
    let shared = Arc::new(EventQueueShared {
        state: Mutex::new(EventQueueState::default()),
        max_frames,
        max_bytes,
        readable: Condvar::new(),
        writable: Condvar::new(),
    });
    (
        EventSender(shared.clone()),
        EventControl(shared.clone()),
        EventReceiver(shared),
    )
}

impl EventSender {
    fn push(&self, item: SseItem) -> Result<(), ()> {
        let bytes = match &item {
            SseItem::Frame(data) => data.len(),
            _ => 0,
        };
        debug_assert!(bytes <= self.0.max_bytes);
        let mut state = self.0.lock();
        while !state.closed
            && (state.sse.len() >= self.0.max_frames
                || state.sse_bytes.saturating_add(bytes) > self.0.max_bytes)
        {
            state = self
                .0
                .writable
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        if state.closed {
            return Err(());
        }
        state.sse_bytes = state.sse_bytes.saturating_add(bytes);
        state.sse.push_back(item);
        drop(state);
        self.0.readable.notify_one();
        Ok(())
    }
    fn send_connected(&self) -> Result<(), ()> {
        self.push(SseItem::Connected)
    }
    fn send_frame(&self, data: String) -> Result<(), ()> {
        self.push(SseItem::Frame(data.into_boxed_str()))
    }
    fn send_ended(&self, error: String) -> Result<(), ()> {
        self.push(SseItem::Ended(error))
    }
}
impl Drop for EventSender {
    fn drop(&mut self) {
        self.0.lock().sse_sender_gone = true;
        self.0.readable.notify_one();
    }
}

impl EventControl {
    pub fn wake(&self) {
        let mut state = self.0.lock();
        state.woken = true;
        drop(state);
        self.0.readable.notify_one();
    }
    pub fn receipt(&self, wire: Wire) {
        let mut state = self.0.lock();
        if state.closed {
            return;
        }
        debug_assert!(state.receipt.is_none());
        state.receipt = Some((state.sse.len(), wire));
        drop(state);
        self.0.readable.notify_one();
    }
    fn close(&self) {
        let mut state = self.0.lock();
        state.closed = true;
        let sse = std::mem::take(&mut state.sse);
        let receipt = state.receipt.take();
        state.sse_bytes = 0;
        drop(state);
        self.0.writable.notify_all();
        self.0.readable.notify_all();
        drop(sse);
        drop(receipt);
    }
}

impl EventReceiver {
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Wire, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.0.lock();
        loop {
            // Stop, decisions and publications only need a coalesced wake.
            // Keep HTTP receipts, transcript data and EOF in arrival order.
            if std::mem::take(&mut state.woken) {
                return Ok(Wire::Wake);
            }
            if matches!(state.receipt, Some((0, _))) {
                return Ok(state.receipt.take().unwrap().1);
            }
            if let Some(item) = state.sse.pop_front() {
                if let Some((ahead, _)) = &mut state.receipt {
                    *ahead -= 1;
                }
                if let SseItem::Frame(data) = &item {
                    state.sse_bytes -= data.len();
                }
                drop(state);
                self.0.writable.notify_one();
                match item {
                    SseItem::Connected => return Ok(Wire::Connected),
                    SseItem::Frame(data) => {
                        if let Ok(event) = serde_json::from_str(data.trim_end()) {
                            return Ok(Wire::Frame(event));
                        }
                        state = self.0.lock();
                        continue;
                    }
                    SseItem::Ended(error) => return Ok(Wire::Ended(error)),
                }
            }
            if state.sse_sender_gone || state.closed {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            state = self
                .0
                .readable
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}
impl Drop for EventReceiver {
    fn drop(&mut self) {
        EventControl(self.0.clone()).close();
    }
}

fn read_line_limited_string<R: BufRead>(
    reader: &mut R,
    limit: usize,
    context: &str,
) -> Result<Option<String>, String> {
    match parked::read_line_limited(reader, limit) {
        Ok(Some(bytes)) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| format!("{context} contained invalid UTF-8: {e}")),
        Ok(None) => Ok(None),
        Err(parked::LineReadError::Exceeded { limit }) => {
            Err(format!("{context} exceeded {limit} byte limit"))
        }
        Err(parked::LineReadError::Io(err)) => Err(err),
    }
}

fn read_body_limited(reader: impl Read, limit: usize) -> Result<String, String> {
    let mut bytes = Vec::new();
    reader
        .take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit {
        return Err(format!(
            "OpenCode HTTP response exceeded {limit} byte limit"
        ));
    }
    String::from_utf8(bytes).map_err(|e| format!("OpenCode HTTP response was not valid UTF-8: {e}"))
}

fn read_error_body(reader: impl Read, limit: usize) -> String {
    let mut bytes = Vec::new();
    let _ = reader
        .take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes);
    let truncated = bytes.len() > limit;
    if truncated {
        bytes.truncate(limit);
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str("… (truncated)");
    }
    text
}

fn read_http_handshake<R: BufRead>(
    reader: &mut R,
    max_line_bytes: usize,
    max_total_bytes: usize,
) -> Result<bool, String> {
    let status =
        read_line_limited_string(reader, max_line_bytes, "OpenCode event stream status line")?
            .ok_or_else(|| "OpenCode event stream closed during startup".to_owned())?;
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(format!("OpenCode event stream failed: {}", status.trim()));
    }
    let mut total_bytes = status.len();
    if total_bytes > max_total_bytes {
        return Err(format!(
            "OpenCode event stream headers exceeded {max_total_bytes} byte limit"
        ));
    }
    let mut chunked = false;
    loop {
        let Some(line) =
            read_line_limited_string(reader, max_line_bytes, "OpenCode event stream header")?
        else {
            return Err("OpenCode event stream closed during startup".into());
        };
        total_bytes = total_bytes.saturating_add(line.len());
        if total_bytes > max_total_bytes {
            return Err(format!(
                "OpenCode event stream headers exceeded {max_total_bytes} byte limit"
            ));
        }
        if line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            chunked = true;
        }
    }
    Ok(chunked)
}

fn read_sse_events<R: BufRead>(
    reader: &mut R,
    send: &EventSender,
    stop: &AtomicBool,
    max_line_bytes: usize,
    max_event_bytes: usize,
) -> Result<(), String> {
    let max_event_bytes = max_event_bytes.min(send.0.max_bytes);
    let mut data = String::new();
    while !stop.load(Ordering::Relaxed) {
        // Allow for "data: " and CRLF. Do not allocate another full-size
        // line when a multi-line event is already near its limit.
        let remaining = max_event_bytes - data.len();
        let line_limit = max_line_bytes.min(remaining.saturating_add(8));
        let line = match parked::read_line_limited(reader, line_limit) {
            Ok(Some(bytes)) => String::from_utf8(bytes)
                .map_err(|e| format!("OpenCode event stream line contained invalid UTF-8: {e}"))?,
            Ok(None) => return Err("OpenCode event stream ended unexpectedly.".into()),
            Err(parked::LineReadError::Exceeded { .. }) if line_limit < max_line_bytes => {
                return Err(format!(
                    "OpenCode event exceeded {max_event_bytes} byte limit"
                ))
            }
            Err(parked::LineReadError::Exceeded { limit }) => {
                return Err(format!(
                    "OpenCode event stream line exceeded {limit} byte limit"
                ))
            }
            Err(parked::LineReadError::Io(error)) => return Err(error),
        };
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if data.trim().is_empty() {
                data.clear();
            } else if send.send_frame(std::mem::take(&mut data)).is_err() {
                break;
            }
        } else if let Some(part) = line.strip_prefix("data:") {
            let part = part.strip_prefix(' ').unwrap_or(part);
            let added = part.len().saturating_add(1);
            if added > remaining {
                return Err(format!(
                    "OpenCode event exceeded {max_event_bytes} byte limit"
                ));
            }
            if data.len() + added > data.capacity() {
                let target = data
                    .capacity()
                    .saturating_mul(2)
                    .max(data.len() + added)
                    .min(max_event_bytes);
                data.reserve_exact(target - data.len());
            }
            data.push_str(part);
            data.push('\n');
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Client {
    pub url: String,
    pub directory: String,
    pub v2: bool,
    pub password: Option<String>,
    agent: ureq::Agent,
}
impl Client {
    pub fn new(url: String, directory: String, v2: bool, password: Option<String>) -> Self {
        Self {
            url,
            directory,
            v2,
            password,
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(15))
                .build(),
        }
    }
    pub fn path(&self, path: &str) -> String {
        if self.v2 {
            format!("/api{path}")
        } else {
            path.into()
        }
    }
    fn wire(&self, method: &str, path: &str) -> ureq::Request {
        let mut request = self.agent.request(
            method,
            &format!("{}{}", self.url.trim_end_matches('/'), path),
        );
        if !self.directory.is_empty() {
            request = request
                .query("directory", &self.directory)
                .set("x-opencode-directory", &encode(&self.directory));
        }
        if let Some(password) = &self.password {
            let auth =
                base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
            request = request.set("Authorization", &format!("Basic {auth}"));
        }
        request
    }
    pub fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        self.request_timeout(method, path, body, Duration::from_secs(30))
    }
    pub fn request_timeout(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let wire = self.wire(method, path).timeout(timeout);
        let response = if let Some(body) = body {
            wire.set("Content-Type", "application/json")
                .send_string(&body.to_string())
        } else {
            wire.call()
        };
        let response = match response {
            Ok(response) => response,
            Err(ureq::Error::Status(code, response)) => {
                let body = read_error_body(response.into_reader(), MAX_ERROR_BODY_BYTES);
                return Err(format!("OpenCode HTTP {code}: {body}"));
            }
            Err(error) => return Err(format!("OpenCode HTTP request failed: {error}")),
        };
        let text = read_body_limited(response.into_reader(), MAX_HTTP_BODY_BYTES)?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        let mut value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("OpenCode returned invalid JSON: {e}"))?;
        if value.get("data").is_some() {
            value = value["data"].take();
        }
        Ok(value)
    }
    pub fn events(
        &self,
        send: EventSender,
        stop: Arc<AtomicBool>,
        shutdown: Arc<Mutex<Option<std::net::TcpStream>>>,
    ) {
        let client = self.clone();
        thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                // Own a clone of the loopback socket so Stop/Done can close a
                // silent SSE stream without imposing an active read deadline.
                let body = client.event_body(&shutdown, &stop)?;
                if send.send_connected().is_err() {
                    return Ok(());
                }
                let mut reader = BufReader::new(body);
                read_sse_events(
                    &mut reader,
                    &send,
                    &stop,
                    MAX_SSE_LINE_BYTES,
                    MAX_SSE_EVENT_BYTES,
                )
            })();
            if let Err(error) = result {
                if !stop.load(Ordering::Relaxed) {
                    let _ = send.send_ended(error);
                }
            }
        });
    }
    fn event_body(
        &self,
        shutdown: &Mutex<Option<std::net::TcpStream>>,
        stop: &AtomicBool,
    ) -> Result<HttpBody, String> {
        use std::net::ToSocketAddrs;
        let mut url = url::Url::parse(&format!(
            "{}{}",
            self.url.trim_end_matches('/'),
            self.path("/event")
        ))
        .map_err(|e| e.to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("OpenCode's event service must use HTTP or HTTPS".into());
        }
        if !self.directory.is_empty() {
            url.query_pairs_mut()
                .append_pair("directory", &self.directory);
        }
        let host = url.host_str().ok_or("OpenCode event URL has no host")?;
        let port = url
            .port_or_known_default()
            .ok_or("OpenCode event URL has no port")?;
        let addresses = (host, port).to_socket_addrs().map_err(|e| e.to_string())?;
        let mut socket = addresses
            .filter_map(|address| {
                std::net::TcpStream::connect_timeout(&address, Duration::from_secs(15)).ok()
            })
            .next()
            .ok_or("Could not connect to OpenCode's event service")?;
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .map_err(|e| e.to_string())?;
        socket
            .set_write_timeout(Some(Duration::from_secs(15)))
            .map_err(|e| e.to_string())?;
        *shutdown.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(socket.try_clone().map_err(|e| e.to_string())?);
        if stop.load(Ordering::Relaxed) {
            let _ = socket.shutdown(std::net::Shutdown::Both);
            return Err("Stopped".into());
        }
        let mut socket = if url.scheme() == "https" {
            // Match ureq's default TLS backend and trust roots, keeping normal
            // certificate and hostname verification for the local service.
            let roots = ureq::rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let config = ureq::rustls::ClientConfig::builder_with_provider(
                ureq::rustls::crypto::ring::default_provider().into(),
            )
            .with_protocol_versions(&[&ureq::rustls::version::TLS12, &ureq::rustls::version::TLS13])
            .map_err(|e| format!("Could not configure OpenCode event TLS: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
            let name = ureq::rustls::pki_types::ServerName::try_from(host.to_owned())
                .map_err(|e| format!("Invalid OpenCode event TLS hostname: {e}"))?;
            let mut connection = ureq::rustls::ClientConnection::new(Arc::new(config), name)
                .map_err(|e| e.to_string())?;
            connection
                .complete_io(&mut socket)
                .map_err(|e| format!("OpenCode event TLS handshake failed: {e}"))?;
            EventSocket::Tls(Box::new(ureq::rustls::StreamOwned::new(connection, socket)))
        } else {
            EventSocket::Plain(socket)
        };
        let target = url
            .query()
            .map(|query| format!("{}?{query}", url.path()))
            .unwrap_or_else(|| url.path().into());
        let mut headers = format!(
            "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: text/event-stream\r\nConnection: close\r\n"
        );
        if !self.directory.is_empty() {
            headers.push_str(&format!(
                "x-opencode-directory: {}\r\n",
                encode(&self.directory)
            ));
        }
        if let Some(password) = &self.password {
            let auth =
                base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
            headers.push_str(&format!("Authorization: Basic {auth}\r\n"));
        }
        headers.push_str("\r\n");
        socket
            .write_all(headers.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(socket);
        let chunked =
            read_http_handshake(&mut reader, MAX_HEADER_LINE_BYTES, MAX_HEADER_TOTAL_BYTES)?;
        // Only the handshake is bounded. Quiet active streams remain open.
        reader
            .get_ref()
            .socket()
            .set_read_timeout(None)
            .map_err(|e| e.to_string())?;
        Ok(HttpBody {
            reader,
            chunked,
            remaining: 0,
            separator: false,
            ended: false,
        })
    }
    pub fn session(&self, request: &Request) -> Result<String, String> {
        let permissions = self.permissions(request);
        if let Some(id) = &request.provider_id {
            match self.request("GET", &self.path(&format!("/session/{}", encode(id))), None) {
                Ok(session) => {
                    let directory = session["directory"]
                        .as_str()
                        .or_else(|| session["location"]["directory"].as_str());
                    let mut resolved = session["id"].as_str().unwrap_or(id).to_owned();
                    if directory.is_some_and(|directory| {
                        normalize_directory(directory) != normalize_directory(&self.directory)
                    }) {
                        let fork = match self.request(
                            "POST",
                            &self.path(&format!("/session/{}/fork", encode(id))),
                            Some(json!({})),
                        ) {
                            Err(error)
                                if error.contains("HTTP 404")
                                    || error.contains("empty_session") =>
                            {
                                return self.create_session(permissions);
                            }
                            result => result?,
                        };
                        resolved = fork["id"]
                            .as_str()
                            .ok_or("OpenCode fork returned no session id")?
                            .into();
                        if self.v2 {
                            let moved = self
                                .request(
                                    "POST",
                                    &self.path(&format!("/session/{}/move", encode(&resolved))),
                                    Some(json!({"directory":self.directory,"delivery":"queue"})),
                                )
                                .and_then(|_| {
                                    self.request(
                                        "GET",
                                        &self.path(&format!("/session/{}", encode(&resolved))),
                                        None,
                                    )
                                });
                            if !moved
                                .as_ref()
                                .ok()
                                .and_then(|v| {
                                    v["location"]["directory"]
                                        .as_str()
                                        .or_else(|| v["directory"].as_str())
                                })
                                .is_some_and(|directory| {
                                    normalize_directory(directory)
                                        == normalize_directory(&self.directory)
                                })
                            {
                                let _ = self.request(
                                    "DELETE",
                                    &self.path(&format!("/session/{}", encode(&resolved))),
                                    None,
                                );
                                return Err(
                                    "OpenCode did not move the forked session into this workspace"
                                        .into(),
                                );
                            }
                        }
                    }
                    let _ = self.request(
                        "PATCH",
                        &self.path(&format!("/session/{}", encode(&resolved))),
                        Some(permissions),
                    );
                    return Ok(resolved);
                }
                Err(error) if error.contains("HTTP 404") || error.contains("empty_session") => {}
                Err(error) => return Err(error),
            }
        }
        self.create_session(permissions)
    }
    fn create_session(&self, permissions: Value) -> Result<String, String> {
        let mut body = permissions;
        if self.v2 {
            body["location"] = json!({"directory":self.directory});
        }
        let session = self.request("POST", &self.path("/session"), Some(body))?;
        session["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "OpenCode returned no session id".into())
    }
    pub fn revert(&self, session: &str, message: &str) -> Result<(), String> {
        let base = format!("/session/{}", encode(session));
        if self.v2 {
            self.request(
                "POST",
                &self.path(&format!("{base}/revert/stage")),
                Some(json!({"messageID":message})),
            )?;
            self.request("POST", &self.path(&format!("{base}/revert/commit")), None)?;
        } else {
            self.request(
                "POST",
                &format!("{base}/revert"),
                Some(json!({"messageID":message})),
            )?;
        }
        Ok(())
    }
    pub fn repair_unsupported_file_turn(&self, session: &str) -> Result<(), String> {
        let messages = self.request(
            "GET",
            &self.path(&format!("/session/{}/message", encode(session))),
            None,
        )?;
        let rows: Vec<_> = messages.as_array().into_iter().flatten().collect();
        static MEDIA_RE: OnceLock<regex::Regex> = OnceLock::new();
        let media = MEDIA_RE.get_or_init(|| {
            regex::Regex::new(r#"(?i)file part media type\s+([^\s'\"`]+)"#).unwrap()
        });
        let mut failures = Vec::new();
        for row in &rows {
            let info = row.get("info").unwrap_or(row);
            if info["role"] != "assistant" && info["type"] != "assistant" {
                continue;
            }
            let error = events::error_message(&info["error"]);
            if !error.to_lowercase().contains("functionality not supported") {
                continue;
            }
            let Some(mime) = media
                .captures(&error)
                .map(|capture| capture[1].to_lowercase())
            else {
                continue;
            };
            let Some(parent) = info["parentID"].as_str() else {
                continue;
            };
            let Some(created) = info["time"]["created"].as_f64() else {
                continue;
            };
            let rejected = rows
                .iter()
                .find(|row| row["info"]["id"] == parent || row["id"] == parent)
                .is_some_and(|row| {
                    row["parts"].as_array().into_iter().flatten().any(|part| {
                        part["type"] == "file"
                            && part["mime"]
                                .as_str()
                                .is_some_and(|value| value.to_lowercase() == mime)
                    })
                });
            if !rejected {
                continue;
            }
            let later_success = rows.iter().any(|row| {
                let info = row.get("info").unwrap_or(row);
                (info["role"] == "assistant" || info["type"] == "assistant")
                    && info["error"].is_null()
                    && info["time"]["created"]
                        .as_f64()
                        .is_some_and(|time| time > created)
            });
            if !later_success {
                failures.push((parent.to_owned(), created));
            }
        }
        failures.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        if let Some((message, _)) = failures.first() {
            self.revert(session, message)?;
        }
        Ok(())
    }
    fn permissions(&self, request: &Request) -> Value {
        let mut rules = if request.settings.access == AccessMode::FullAccess {
            vec![("*", "allow")]
        } else {
            vec![("*", "ask"), ("question", "allow")]
        };
        if matches!(
            request.settings.access,
            AccessMode::AutoAcceptEdits | AccessMode::Auto
        ) {
            rules.push(("edit", "allow"));
        }
        if request.settings.access == AccessMode::Auto {
            rules.push(("read", "allow"));
        }
        let rows: Vec<_> = rules
            .into_iter()
            .map(|(permission, action)| {
                if self.v2 {
                    json!({"action":permission,"resource":"*","effect":action})
                } else {
                    json!({"permission":permission,"pattern":"*","action":action})
                }
            })
            .collect();
        if self.v2 {
            json!({"permissions":rows})
        } else {
            json!({"permission":rows})
        }
    }
    pub fn prompt(
        &self,
        request: &Request,
        session: &str,
        steer: bool,
        compact: bool,
    ) -> Result<Option<String>, String> {
        let model = request.model.as_deref().ok_or("OpenCode models use provider/model ids. Wait for the catalog to load, then pick a model.")?;
        let (provider, model) = model.split_once('/').filter(|(p,m)| !p.is_empty() && !m.is_empty())
            .ok_or("OpenCode models use provider/model ids. Wait for the catalog to load, then pick a model.")?;
        let base = format!("/session/{}", encode(session));
        let variant = request.settings.model_settings.get("variant");
        if self.v2 {
            let mut selected = json!({"providerID":provider,"id":model});
            if let Some(variant) = variant {
                selected["variant"] = variant.clone().into();
            }
            self.request(
                "POST",
                &self.path(&format!("{base}/model")),
                Some(json!({"model":selected})),
            )?;
        }
        if compact {
            let result = if self.v2 {
                self.request(
                    "POST",
                    &self.path(&format!("{base}/compact")),
                    Some(json!({"delivery":"queue"})),
                )?
            } else {
                self.request_timeout(
                    "POST",
                    &format!("{base}/summarize"),
                    Some(json!({"providerID":provider,"modelID":model})),
                    Duration::from_secs(30 * 60),
                )?
            };
            return Ok(result["id"].as_str().map(str::to_owned));
        }
        let agent = if request.settings.plan || request.settings.access == AccessMode::ReadOnly {
            "plan"
        } else {
            request
                .settings
                .model_settings
                .get("agent")
                .map(String::as_str)
                .filter(|agent| *agent != "plan")
                .unwrap_or("build")
        };
        let parts = parts(request)?;
        let result = if self.v2 {
            self.request(
                "POST",
                &self.path(&format!("{base}/agent")),
                Some(json!({"agent":agent})),
            )?;
            let files: Vec<_> = parts
                .iter()
                .filter(|part| part["type"] == "file")
                .map(|part| json!({"uri":part["url"],"name":part["filename"]}))
                .collect();
            let text = parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            self.request(
                "POST",
                &self.path(&format!("{base}/prompt")),
                Some(
                    json!({"text":text,"files":files,"delivery":if steer {"steer"} else {"queue"}}),
                ),
            )?
        } else {
            let mut body = json!({"model":{"providerID":provider,"modelID":model},"agent":agent,"parts":parts});
            if let Some(variant) = variant {
                body["variant"] = variant.clone().into();
            }
            self.request("POST", &format!("{base}/prompt_async"), Some(body))?
        };
        Ok(result["id"].as_str().map(str::to_owned))
    }
    pub fn abort(&self, session: &str) {
        let base = format!("/session/{}", encode(session));
        if self.v2 {
            let _ = self.request(
                "POST",
                &format!("{}?resume=false", self.path(&format!("{base}/interrupt"))),
                None,
            );
        } else {
            let _ = self.request("POST", &format!("{base}/abort"), Some(json!({})));
        }
    }
    pub fn permission(&self, session: &str, id: &str, allow: bool) -> Result<(), String> {
        let reply = if allow { "once" } else { "reject" };
        let (path, body) = if self.v2 {
            (
                self.path(&format!(
                    "/session/{}/permission/{}/reply",
                    encode(session),
                    encode(id)
                )),
                json!({"decision":reply}),
            )
        } else {
            (
                format!("/permission/{}/reply", encode(id)),
                json!({"reply":reply}),
            )
        };
        self.request("POST", &path, Some(body)).map(|_| ())
    }
}
pub(super) fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}
fn normalize_directory(value: &str) -> String {
    value.replace('\\', "/").trim_end_matches('/').into()
}
fn parts(request: &Request) -> Result<Vec<Value>, String> {
    let mut parts = Vec::new();
    if !request.prompt.is_empty() {
        parts.push(json!({"type":"text","text":request.prompt}));
    }
    for path in &request.settings.attachments {
        let mime = crate::composer::image_mime(path)
            .map(str::to_owned)
            .or_else(|| {
                std::fs::read(path)
                    .ok()
                    .filter(|bytes| !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok())
                    .map(|_| "text/plain".into())
            });
        if let Some(mime) = mime {
            let file = url::Url::from_file_path(path)
                .map_err(|_| "OpenCode attachment path must be absolute")?;
            parts.push(json!({"type":"file","mime":mime,"filename":path.file_name().unwrap_or_default().to_string_lossy(),"url":file.as_str()}));
        }
    }
    Ok(parts)
}

enum EventSocket {
    Plain(std::net::TcpStream),
    Tls(Box<ureq::rustls::StreamOwned<ureq::rustls::ClientConnection, std::net::TcpStream>>),
}
impl EventSocket {
    fn socket(&self) -> &std::net::TcpStream {
        match self {
            Self::Plain(socket) => socket,
            Self::Tls(stream) => &stream.sock,
        }
    }
}
impl Read for EventSocket {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(socket) => socket.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}
impl Write for EventSocket {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(socket) => socket.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(socket) => socket.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}
struct HttpBody<R: Read = EventSocket> {
    reader: BufReader<R>,
    chunked: bool,
    remaining: usize,
    separator: bool,
    ended: bool,
}
impl<R: Read> Read for HttpBody<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() || self.ended {
            return Ok(0);
        }
        if !self.chunked {
            return self.reader.read(buffer);
        }
        if self.remaining == 0 {
            if self.separator {
                let mut crlf = [0; 2];
                self.reader.read_exact(&mut crlf)?;
                self.separator = false;
            }
            let size_bytes =
                match parked::read_line_limited(&mut self.reader, MAX_CHUNK_HEADER_BYTES) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "OpenCode event stream ended within a chunk",
                        ));
                    }
                    Err(parked::LineReadError::Exceeded { limit }) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "OpenCode event stream chunk header exceeded {limit} byte limit"
                            ),
                        ));
                    }
                    Err(parked::LineReadError::Io(err)) => {
                        return Err(std::io::Error::new(std::io::ErrorKind::Other, err));
                    }
                };
            let size = std::str::from_utf8(&size_bytes).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "OpenCode event stream sent an invalid chunk",
                )
            })?;
            self.remaining = usize::from_str_radix(size.trim().split(';').next().unwrap_or(""), 16)
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "OpenCode event stream sent an invalid chunk",
                    )
                })?;
            if self.remaining == 0 {
                self.ended = true;
                return Ok(0);
            }
        }
        let length = buffer.len().min(self.remaining);
        let bytes = self.reader.read(&mut buffer[..length])?;
        if bytes == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "OpenCode event stream ended within a chunk",
            ));
        }
        self.remaining -= bytes;
        if self.remaining == 0 {
            self.separator = true;
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_reader_preserves_multiline_events_and_rejects_oversized_lines_and_events() {
        // Multi-line SSE event within limits is delivered cleanly.
        let (tx, _ctrl, rx) = event_channel(8, 4096);
        let stop = AtomicBool::new(false);
        let mut cursor = BufReader::new(std::io::Cursor::new(
            b"data: {\"type\":\"session.text.delta\",\n\
              data: \"properties\":{\"delta\":\"hi\"}}\n\n\
              data: ping\n\n\
              data: {\"type\":\"session.idle\"}\n\n",
        ));
        let err = read_sse_events(&mut cursor, &tx, &stop, 1024, 1024).unwrap_err();
        assert!(err.contains("ended unexpectedly"), "{err}");
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            Wire::Frame(v) => {
                assert_eq!(v["type"], "session.text.delta");
                assert_eq!(v["properties"]["delta"], "hi");
            }
            _ => panic!("expected first SSE frame"),
        }
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            Wire::Frame(v) => assert_eq!(v["type"], "session.idle"),
            _ => panic!("expected second SSE frame"),
        }

        // Single huge SSE line without newline stops before reading full stream.
        struct CountingReader<R> {
            inner: R,
            read_bytes: usize,
        }
        impl<R: Read> Read for CountingReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.read_bytes += n;
                Ok(n)
            }
        }
        let (tx, _ctrl, _rx) = event_channel(8, 16384);
        let mut huge = BufReader::with_capacity(
            4096,
            CountingReader {
                inner: std::io::repeat(b'a').take(64 * 1024 * 1024),
                read_bytes: 0,
            },
        );
        let err = read_sse_events(&mut huge, &tx, &stop, 8192, 16384).unwrap_err();
        assert!(err.contains("exceeded 8192 byte limit"), "{err}");
        assert!(
            huge.get_ref().read_bytes <= 8192 + 8192,
            "oversized SSE line read too much: {}",
            huge.get_ref().read_bytes
        );

        // Multi-line SSE event with small lines whose combined data exceeds
        // max_event_bytes reports an explicit error without losing prior frames.
        let mut payload = String::from("data: {\"type\":\"first\"}\n\n");
        for _ in 0..20 {
            payload.push_str("data: ");
            payload.push_str(&"x".repeat(100));
            payload.push('\n');
        }
        payload.push('\n');
        let (tx, _ctrl, rx) = event_channel(8, 4096);
        let mut reader = BufReader::new(std::io::Cursor::new(payload.into_bytes()));
        let err = read_sse_events(&mut reader, &tx, &stop, 512, 1024).unwrap_err();
        assert!(err.contains("exceeded 1024 byte limit"), "{err}");
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            Wire::Frame(v) => assert_eq!(v["type"], "first"),
            _ => panic!("prior valid frame must not be dropped"),
        }

        // HTTP handshake header flood and oversized chunk header fail explicitly.
        let mut headers = String::from("HTTP/1.1 200 OK\r\n");
        for i in 0..40 {
            headers.push_str(&format!("X-Pad-{i}: {}\r\n", "y".repeat(64)));
        }
        headers.push_str("\r\n");
        let mut header_reader = BufReader::new(std::io::Cursor::new(headers.into_bytes()));
        let err = read_http_handshake(&mut header_reader, 1024, 512).unwrap_err();
        assert!(err.contains("exceeded 512 byte limit"), "{err}");

        let bad_chunk = format!(
            "5;{}\r\nhello\r\n0\r\n\r\n",
            "z".repeat(MAX_CHUNK_HEADER_BYTES + 32)
        );
        let mut body = HttpBody {
            reader: BufReader::new(std::io::Cursor::new(bad_chunk.as_bytes())),
            chunked: true,
            remaining: 0,
            separator: false,
            ended: false,
        };
        let mut buf = [0u8; 16];
        let err = body.read(&mut buf).unwrap_err();
        assert!(err.to_string().contains("exceeded"), "{err}");

        // Valid chunked body still decodes cleanly.
        let mut ok_body = HttpBody {
            reader: BufReader::new(std::io::Cursor::new(
                b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n" as &[u8],
            )),
            chunked: true,
            remaining: 0,
            separator: false,
            ended: false,
        };
        let mut decoded = String::new();
        ok_body.read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, "hello world");

        // HTTP response body cap fails explicitly without silently truncating JSON.
        let oversized = vec![b'a'; 128];
        let err = read_body_limited(std::io::Cursor::new(oversized), 64).unwrap_err();
        assert!(err.contains("exceeded 64 byte limit"), "{err}");
    }

    #[test]
    fn event_channel_bounds_backpressure_keeps_controls_unblocked_and_closes_cleanly() {
        let (tx, control, rx) = event_channel(2, 1024);
        tx.send_frame(json!({"seq": 1}).to_string()).unwrap();
        tx.send_frame(json!({"seq": 2}).to_string()).unwrap();

        let pushed_third = Arc::new(AtomicBool::new(false));
        let flag = pushed_third.clone();
        let producer = thread::spawn(move || {
            let first = tx.send_frame(json!({"seq": 3}).to_string());
            flag.store(true, Ordering::Release);
            let second = tx.send_frame(json!({"seq": 4}).to_string());
            (first, second)
        });
        thread::sleep(Duration::from_millis(30));
        assert!(
            !pushed_third.load(Ordering::Acquire),
            "bounded SSE queue must apply backpressure at capacity"
        );

        // Controls, wakes, and prompt receipts never block or starve behind full SSE.
        control.wake();
        control.receipt(Wire::Admitted(Ok(Some("inbox-1".into()))));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Ok(Wire::Wake)
        ));

        // Draining SSE preserves exact FIFO order and releases backpressure.
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Ok(Wire::Frame(ref v)) if v["seq"] == 1
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !pushed_third.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(pushed_third.load(Ordering::Acquire));

        // Closing releases the producer even when a receipt is pending.
        control.close();
        assert_eq!(producer.join().unwrap(), (Ok(()), Err(())));
    }

    #[test]
    fn receipts_do_not_overtake_text_and_a_full_byte_budget_allows_approval_and_stop() {
        let (tx, control, rx) = event_channel(8, 18);
        tx.send_frame(r#"{"seq":1}"#.into()).unwrap();
        let message = crate::follow_up::Message {
            id: "follow-up".into(),
            ..Default::default()
        };
        control.receipt(Wire::Steered(message, Ok(None)));
        tx.send_frame(r#"{"seq":2}"#.into()).unwrap();
        let producer = thread::spawn(move || tx.send_frame(r#"{"seq":3}"#.into()));
        let wait = Duration::from_secs(3);
        let (decisions, incoming) = mpsc::channel();
        let wake = control.clone();
        let forwarded = forward_controls(incoming, move || wake.wake());
        decisions
            .send(Control {
                id: "approval".into(),
                decision: Decision::Allow,
            })
            .unwrap();
        // Wait for forwarding without consuming SSE. Frame capacity is 8,
        // but these two 9-byte events already exhaust the byte budget.
        let deadline = Instant::now() + wait;
        while !control.0.lock().woken && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(control.0.lock().sse_bytes, 18);
        assert_eq!(control.0.lock().sse.len(), 2);
        assert!(!producer.is_finished());
        assert!(matches!(rx.recv_timeout(wait), Ok(Wire::Wake)));
        assert_eq!(forwarded.try_recv().unwrap().id, "approval");
        assert!(matches!(rx.recv_timeout(wait), Ok(Wire::Frame(v)) if v["seq"] == 1));
        assert!(
            matches!(rx.recv_timeout(wait), Ok(Wire::Steered(m, Ok(None))) if m.id == "follow-up")
        );
        assert!(matches!(rx.recv_timeout(wait), Ok(Wire::Frame(v)) if v["seq"] == 2));
        assert!(matches!(rx.recv_timeout(wait), Ok(Wire::Frame(v)) if v["seq"] == 3));
        producer.join().unwrap().unwrap();
        assert!(matches!(
            rx.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn slow_sse_consumer_drains_in_order_before_disconnect_then_reconnects() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let wait = Duration::from_secs(5);
        let server = thread::spawn(move || {
            for round in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(wait)).unwrap();
                socket.set_write_timeout(Some(wait)).unwrap();
                let mut request = BufReader::new(&socket);
                while let Some(line) = parked::read_line_limited(&mut request, 4096).unwrap() {
                    if line == b"\r\n" {
                        break;
                    }
                }
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                    .unwrap();
                let count = if round == 0 { 1000 } else { 1 };
                for seq in 0..count {
                    write!(
                        socket,
                        "data: {{\"round\":{round},\r\ndata: \"seq\":{seq}}}\r\n\r\n"
                    )
                    .unwrap();
                }
            }
        });
        let client = Client::new(url, String::new(), true, None);
        for round in 0..2 {
            let (tx, control, rx) = event_channel(3, 96);
            let stop = StreamStop {
                stopped: Arc::new(AtomicBool::new(false)),
                socket: Arc::new(Mutex::new(None)),
            };
            client.events(tx, stop.stopped.clone(), stop.socket.clone());
            assert!(matches!(rx.recv_timeout(wait), Ok(Wire::Connected)));
            let count = if round == 0 { 1000 } else { 1 };
            for seq in 0..count {
                if seq % 100 == 0 {
                    thread::sleep(Duration::from_millis(2));
                }
                {
                    let state = control.0.lock();
                    assert!(state.sse.len() <= 3 && state.sse_bytes <= 96);
                }
                assert!(matches!(rx.recv_timeout(wait),
                    Ok(Wire::Frame(v)) if v["round"] == round && v["seq"] == seq));
            }
            assert!(
                matches!(rx.recv_timeout(wait), Ok(Wire::Ended(error)) if error.contains("ended unexpectedly"))
            );
            assert!(matches!(
                rx.recv_timeout(wait),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ));
        }
        server.join().unwrap();
    }

    #[test]
    fn cancelling_a_saturated_sse_stream_releases_its_reader() {
        let (tx, control, rx) = event_channel(1, 128);
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let (done, result) = mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let mut stream = BufReader::with_capacity(2, &b"data: 1\n\ndata: 2\n\ndata: 3\n\n"[..]);
            done.send(read_sse_events(&mut stream, &tx, &flag, 64, 64))
                .unwrap();
        });
        let wait = Duration::from_secs(3);
        let deadline = Instant::now() + wait;
        while control.0.lock().sse.is_empty() && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(control.0.lock().sse.len(), 1);
        stopped.store(true, Ordering::Relaxed);
        control.wake();
        assert!(matches!(rx.recv_timeout(wait), Ok(Wire::Wake)));
        drop(rx);
        assert_eq!(result.recv_timeout(wait).unwrap(), Ok(()));
        reader.join().unwrap();
    }
}
