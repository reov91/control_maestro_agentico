//! Local read-only viewer and human-handoff operator channel.
//!
//! The viewer binds only `127.0.0.1` (remote access must go through an
//! authenticated tunnel such as SSH, WireGuard or Tailscale).  It exposes:
//!
//! * `GET /` and `GET /api/*` and `GET /frame.bmp`: read-only observation.
//! * `GET /operator?token=...` (operator token kept by the CLI, never returned
//!   to the agent), `POST /operator/input` and `POST /operator/release`: human
//!   takeover channel active only while a session is in `handoff` state.
//!
//! There is deliberately no route that lets an HTTP client move or type
//! unless it presents the operator token AND the agent has explicitly entered
//! handoff.  Releasing control from the operator page sets the session back
//! to `active` so the agent can continue.

use crate::host::HostDesktop;
use crate::{control_state_name, ToolError, CONTROL_ACTIVE, CONTROL_HANDOFF};
use agent_core::{random_hex, DisplayEndpoint, TargetId};
use desktop_linux::ExplicitConnection;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024;

pub(crate) enum ViewBackend {
    Witness {
        endpoint: DisplayEndpoint,
        target: TargetId,
    },
    Host {
        host: Arc<Mutex<HostDesktop>>,
    },
}

pub(crate) struct ViewSession {
    label: Option<String>,
    mode: String,
    backend: ViewBackend,
    control: Arc<AtomicU8>,
}

impl ViewSession {
    pub(crate) fn new_witness(
        label: Option<String>,
        mode: &str,
        endpoint: DisplayEndpoint,
        target: TargetId,
        control: Arc<AtomicU8>,
    ) -> Self {
        Self {
            label,
            mode: mode.to_string(),
            backend: ViewBackend::Witness { endpoint, target },
            control,
        }
    }

    pub(crate) fn new_host(
        label: Option<String>,
        mode: &str,
        host: Arc<Mutex<HostDesktop>>,
        control: Arc<AtomicU8>,
    ) -> Self {
        Self {
            label,
            mode: mode.to_string(),
            backend: ViewBackend::Host { host },
            control,
        }
    }

    fn clone_session(&self) -> Self {
        let backend = match &self.backend {
            ViewBackend::Witness { endpoint, target } => ViewBackend::Witness {
                endpoint: endpoint.clone(),
                target: target.clone(),
            },
            ViewBackend::Host { host } => ViewBackend::Host {
                host: Arc::clone(host),
            },
        };
        Self {
            label: self.label.clone(),
            mode: self.mode.clone(),
            backend,
            control: Arc::clone(&self.control),
        }
    }
}

/// Shared registry between `AgentServer` and the viewer thread.
pub(crate) struct ViewerShared {
    sessions: Mutex<HashMap<String, ViewSession>>,
    operator_token: String,
}

impl ViewerShared {
    pub(crate) fn add(&self, session_id: &str, session: ViewSession) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(session_id.to_string(), session);
    }

    pub(crate) fn remove(&self, session_id: &str) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(session_id);
    }

    pub(crate) fn clear(&self) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clear();
    }

    fn get(&self, session_id: &str) -> Option<ViewSession> {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(session_id).map(ViewSession::clone_session)
    }

    fn list(&self) -> Vec<Value> {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ids: Vec<&String> = guard.keys().collect();
        ids.sort();
        ids.into_iter()
            .map(|id| {
                let session = &guard[id];
                let control_state = control_state_name(session.control.load(Ordering::Acquire));
                match &session.backend {
                    ViewBackend::Witness { target, .. } => json!({
                        "session": id,
                        "label": session.label,
                        "mode": session.mode,
                        "display": target.display,
                        "window": target.window,
                        "pid": target.pid,
                        "control_state": control_state
                    }),
                    ViewBackend::Host { host } => {
                        let guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        let (width, height) = guard.screen_size();
                        json!({
                            "session": id,
                            "label": session.label,
                            "mode": session.mode,
                            "screen": {"width": width, "height": height},
                            "control_state": control_state
                        })
                    }
                }
            })
            .collect()
    }
}

/// Handle to a running viewer thread.  Dropping it stops the thread.
pub struct Viewer {
    shared: Arc<ViewerShared>,
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Viewer {
    pub fn start(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let operator_token =
            random_hex(16).map_err(|error| io::Error::other(format!("operator token: {error}")))?;
        let shared = Arc::new(ViewerShared {
            sessions: Mutex::new(HashMap::new()),
            operator_token,
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shared = Arc::clone(&shared);
        let thread_shutdown = Arc::clone(&shutdown);
        let join = thread::spawn(move || {
            while !thread_shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let _ = handle_connection(stream, &thread_shared);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            shared,
            addr,
            shutdown,
            join: Some(join),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub fn operator_url(&self) -> String {
        format!(
            "http://{}/operator?token={}",
            self.addr, self.shared.operator_token
        )
    }

    pub fn operator_token(&self) -> &str {
        &self.shared.operator_token
    }

    pub(crate) fn shared(&self) -> Arc<ViewerShared> {
        Arc::clone(&self.shared)
    }

    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn handle_connection(mut stream: TcpStream, shared: &ViewerShared) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break Some(position);
        }
        if buffer.len() >= MAX_HEADER_BYTES {
            break None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                break None;
            }
            Err(error) => return Err(error),
        }
    };
    let Some(header_end) = header_end else {
        return respond_json(
            &mut stream,
            400,
            json!({"ok": false, "error": "bad_request"}),
        );
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return respond_json(
            &mut stream,
            400,
            json!({"ok": false, "error": "bad_request"}),
        );
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_target = parts.next().unwrap_or("").to_string();
    if method.is_empty() || raw_target.is_empty() {
        return respond_json(
            &mut stream,
            400,
            json!({"ok": false, "error": "bad_request"}),
        );
    }
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return respond_json(
            &mut stream,
            413,
            json!({"ok": false, "error": "body_too_large"}),
        );
    }
    let mut body = buffer[header_end + 4..].to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }

    let (path_part, query_part) = raw_target
        .split_once('?')
        .map_or((raw_target.as_str(), ""), |(path, query)| (path, query));
    let request = Request {
        method,
        path: path_part.to_string(),
        query: parse_query(query_part),
        headers,
        body,
    };
    route(&mut stream, shared, &request)
}

fn route(stream: &mut TcpStream, shared: &ViewerShared, request: &Request) -> io::Result<()> {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => respond_bytes(
            stream,
            200,
            "text/html; charset=utf-8",
            READ_ONLY_HTML.as_bytes(),
        ),
        ("GET", "/operator") => {
            if operator_authorized(shared, request) {
                respond_bytes(
                    stream,
                    200,
                    "text/html; charset=utf-8",
                    OPERATOR_HTML.as_bytes(),
                )
            } else {
                respond_json(stream, 403, json!({"ok": false, "error": "forbidden"}))
            }
        }
        ("GET", "/api/sessions") => respond_json(
            stream,
            200,
            json!({
                "ok": true,
                "read_only": true,
                "sessions": shared.list()
            }),
        ),
        ("GET", "/api/state") => get_state(stream, shared, request),
        ("GET", "/frame.bmp") => get_frame(stream, shared, request),
        ("POST", "/operator/input") => operator_input(stream, shared, request),
        ("POST", "/operator/release") => operator_release(stream, shared, request),
        ("GET", _) | ("POST", _) => {
            respond_json(stream, 404, json!({"ok": false, "error": "not_found"}))
        }
        _ => respond_json(
            stream,
            405,
            json!({"ok": false, "error": "method_not_allowed"}),
        ),
    }
}

fn connect_view_witness(
    mode: &str,
    endpoint: &DisplayEndpoint,
) -> Result<ExplicitConnection, desktop_linux::DesktopError> {
    if mode == "shared" {
        ExplicitConnection::connect_explicit_shared(endpoint)
    } else {
        ExplicitConnection::connect_explicit(endpoint)
    }
}

fn get_state(stream: &mut TcpStream, shared: &ViewerShared, request: &Request) -> io::Result<()> {
    let Some(session_id) = request.query.get("session") else {
        return respond_json(
            stream,
            400,
            json!({"ok": false, "error": "missing_session"}),
        );
    };
    let Some(session) = shared.get(session_id) else {
        return respond_json(
            stream,
            404,
            json!({"ok": false, "error": "unknown_session"}),
        );
    };
    let control = control_state_name(session.control.load(Ordering::Acquire));
    match &session.backend {
        ViewBackend::Host { host } => {
            let guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (width, height) = guard.screen_size();
            let state = json!({
                "mode": session.mode,
                "control_state": control,
                "screen": {"width": width, "height": height},
                "clicks_sent": guard.clicks_sent(),
                "chars_sent": guard.chars_sent(),
                "verified_by": "screen-capture"
            });
            respond_json(
                stream,
                200,
                json!({
                    "ok": true,
                    "read_only": true,
                    "session": session_id,
                    "control_state": control,
                    "mode": session.mode,
                    "state": state
                }),
            )
        }
        ViewBackend::Witness { endpoint, target } => {
            match connect_view_witness(&session.mode, endpoint) {
                Ok(connection) => match connection.observe_witness(target) {
                    Ok(observation) => {
                        let mut state = crate::observation_json(&observation);
                        if let Some(object) = state.as_object_mut() {
                            object.insert("mode".to_string(), json!(session.mode));
                            object.insert("control_state".to_string(), json!(control));
                        }
                        respond_json(
                            stream,
                            200,
                            json!({
                                "ok": true,
                                "read_only": true,
                                "session": session_id,
                                "control_state": control,
                                "mode": session.mode,
                                "state": state
                            }),
                        )
                    }
                    Err(error) => {
                        let tool = ToolError::from(error);
                        respond_json(
                            stream,
                            503,
                            json!({"ok": false, "error": tool.code, "message": tool.message}),
                        )
                    }
                },
                Err(error) => {
                    let tool = ToolError::from(error);
                    respond_json(
                        stream,
                        503,
                        json!({"ok": false, "error": tool.code, "message": tool.message}),
                    )
                }
            }
        }
    }
}

fn get_frame(stream: &mut TcpStream, shared: &ViewerShared, request: &Request) -> io::Result<()> {
    let Some(session_id) = request.query.get("session") else {
        return respond_json(
            stream,
            400,
            json!({"ok": false, "error": "missing_session"}),
        );
    };
    let Some(session) = shared.get(session_id) else {
        return respond_json(
            stream,
            404,
            json!({"ok": false, "error": "unknown_session"}),
        );
    };
    let result = match &session.backend {
        ViewBackend::Witness { endpoint, target } => connect_view_witness(&session.mode, endpoint)
            .and_then(|connection| connection.capture_target_bmp(target))
            .map_err(ToolError::from),
        ViewBackend::Host { host } => {
            let guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.capture_bmp().map_err(ToolError::from)
        }
    };
    match result {
        Ok(bmp) => respond_bytes(stream, 200, "image/bmp", &bmp),
        Err(tool) => respond_json(
            stream,
            503,
            json!({"ok": false, "error": tool.code, "message": tool.message}),
        ),
    }
}

fn operator_authorized(shared: &ViewerShared, request: &Request) -> bool {
    let supplied = request
        .headers
        .get("x-operator-token")
        .map(String::as_str)
        .or_else(|| request.query.get("token").map(String::as_str));
    supplied == Some(shared.operator_token.as_str())
}

fn operator_input(
    stream: &mut TcpStream,
    shared: &ViewerShared,
    request: &Request,
) -> io::Result<()> {
    if !operator_authorized(shared, request) {
        return respond_json(stream, 403, json!({"ok": false, "error": "forbidden"}));
    }
    let Some(session_id) = request.query.get("session") else {
        return respond_json(
            stream,
            400,
            json!({"ok": false, "error": "missing_session"}),
        );
    };
    let Some(session) = shared.get(session_id) else {
        return respond_json(
            stream,
            404,
            json!({"ok": false, "error": "unknown_session"}),
        );
    };
    let current = session.control.load(Ordering::Acquire);
    if current != CONTROL_HANDOFF {
        return respond_json(
            stream,
            409,
            json!({
                "ok": false,
                "error": "not_in_handoff",
                "control_state": control_state_name(current)
            }),
        );
    }
    let action: Value = match serde_json::from_slice(&request.body) {
        Ok(value) => value,
        Err(_) => {
            return respond_json(stream, 400, json!({"ok": false, "error": "invalid_json"}));
        }
    };
    let kind = action.get("type").and_then(Value::as_str).unwrap_or("");
    if let ViewBackend::Host { host } = &session.backend {
        let mut guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = match kind {
            "move_by" => {
                let dx = action.get("dx").and_then(Value::as_i64).unwrap_or(i64::MAX);
                let dy = action.get("dy").and_then(Value::as_i64).unwrap_or(i64::MAX);
                if dx == i64::MAX || dy == i64::MAX || dx.abs() > 5000 || dy.abs() > 5000 {
                    return respond_json(
                        stream,
                        400,
                        json!({"ok": false, "error": "invalid_delta"}),
                    );
                }
                guard
                    .move_by(dx as i32, dy as i32)
                    .map(|_| json!({"moved": {"dx": dx, "dy": dy}}))
                    .map_err(ToolError::from)
            }
            "click" => {
                let Some(button) = action.get("button").and_then(Value::as_u64) else {
                    return respond_json(
                        stream,
                        400,
                        json!({"ok": false, "error": "missing_button"}),
                    );
                };
                if button > u8::MAX as u64 {
                    return respond_json(
                        stream,
                        400,
                        json!({"ok": false, "error": "invalid_button"}),
                    );
                }
                guard
                    .click(button as u8)
                    .map(|_| json!({"clicks_sent": guard.clicks_sent()}))
                    .map_err(ToolError::from)
            }
            "text" => {
                let text = action.get("text").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() || !text.is_ascii() || text.len() > 4096 {
                    return respond_json(
                        stream,
                        400,
                        json!({"ok": false, "error": "invalid_text"}),
                    );
                }
                guard
                    .type_text(text)
                    .map(|_| json!({"chars_sent": guard.chars_sent()}))
                    .map_err(ToolError::from)
            }
            _ => {
                return respond_json(
                    stream,
                    400,
                    json!({"ok": false, "error": "unknown_operator_action"}),
                );
            }
        };
        return match result {
            Ok(receipt) => respond_json(
                stream,
                200,
                json!({
                    "ok": true,
                    "operator": true,
                    "session": session_id,
                    "control_state": "handoff",
                    "result": receipt
                }),
            ),
            Err(tool) => respond_json(
                stream,
                400,
                json!({"ok": false, "error": tool.code, "message": tool.message}),
            ),
        };
    }
    let ViewBackend::Witness { endpoint, target } = &session.backend else {
        unreachable!();
    };
    let mut connection = match connect_view_witness(&session.mode, endpoint) {
        Ok(connection) => connection,
        Err(error) => {
            let tool = ToolError::from(error);
            return respond_json(
                stream,
                503,
                json!({"ok": false, "error": tool.code, "message": tool.message}),
            );
        }
    };
    let result = match kind {
        "move" => {
            let Some(x) = action.get("x").and_then(Value::as_u64) else {
                return respond_json(stream, 400, json!({"ok": false, "error": "missing_x"}));
            };
            let Some(y) = action.get("y").and_then(Value::as_u64) else {
                return respond_json(stream, 400, json!({"ok": false, "error": "missing_y"}));
            };
            if x > u16::MAX as u64 || y > u16::MAX as u64 {
                return respond_json(
                    stream,
                    400,
                    json!({"ok": false, "error": "coordinate_out_of_bounds"}),
                );
            }
            connection
                .move_pointer(target, x as u16, y as u16)
                .map(|receipt| json!({"pointer": {"x": receipt.pointer.0, "y": receipt.pointer.1}}))
        }
        "click" => {
            let Some(button) = action.get("button").and_then(Value::as_u64) else {
                return respond_json(stream, 400, json!({"ok": false, "error": "missing_button"}));
            };
            if button > u8::MAX as u64 {
                return respond_json(stream, 400, json!({"ok": false, "error": "invalid_button"}));
            }
            connection
                .click(target, button as u8)
                .map(|receipt| json!({"clicks": receipt.clicks, "rev": receipt.rev}))
        }
        "text" => {
            let text = action.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() || !text.is_ascii() || text.len() > 4096 {
                return respond_json(stream, 400, json!({"ok": false, "error": "invalid_text"}));
            }
            connection
                .type_text(target, text)
                .map(|receipt| json!({"observed_text": receipt.observed_text, "rev": receipt.rev}))
        }
        _ => {
            return respond_json(
                stream,
                400,
                json!({"ok": false, "error": "unknown_operator_action"}),
            );
        }
    };
    match result {
        Ok(receipt) => respond_json(
            stream,
            200,
            json!({
                "ok": true,
                "operator": true,
                "session": session_id,
                "control_state": "handoff",
                "result": receipt
            }),
        ),
        Err(error) => {
            let tool = ToolError::from(error);
            respond_json(
                stream,
                400,
                json!({"ok": false, "error": tool.code, "message": tool.message}),
            )
        }
    }
}

fn operator_release(
    stream: &mut TcpStream,
    shared: &ViewerShared,
    request: &Request,
) -> io::Result<()> {
    if !operator_authorized(shared, request) {
        return respond_json(stream, 403, json!({"ok": false, "error": "forbidden"}));
    }
    let Some(session_id) = request.query.get("session") else {
        return respond_json(
            stream,
            400,
            json!({"ok": false, "error": "missing_session"}),
        );
    };
    let Some(session) = shared.get(session_id) else {
        return respond_json(
            stream,
            404,
            json!({"ok": false, "error": "unknown_session"}),
        );
    };
    let current = session.control.load(Ordering::Acquire);
    if current != CONTROL_HANDOFF {
        return respond_json(
            stream,
            409,
            json!({
                "ok": false,
                "error": "not_in_handoff",
                "control_state": control_state_name(current)
            }),
        );
    }
    session.control.store(CONTROL_ACTIVE, Ordering::Release);
    respond_json(
        stream,
        200,
        json!({"ok": true, "control_state": "active", "session": session_id}),
    )
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = hex_value(bytes[index + 1]);
                let low = hex_value(bytes[index + 2]);
                if let (Some(high), Some(low)) = (high, low) {
                    output.push(high * 16 + low);
                    index += 3;
                } else {
                    output.push(bytes[index]);
                    index += 1;
                }
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn respond_json(stream: &mut TcpStream, status: u16, value: Value) -> io::Result<()> {
    let body = serde_json::to_vec(&value).map_err(|error| io::Error::other(error.to_string()))?;
    respond_bytes(stream, status, "application/json; charset=utf-8", &body)
}

fn respond_bytes(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

const READ_ONLY_HTML: &str = r##"<!doctype html>
<html lang="es"><head><meta charset="utf-8"><title>Control Maestro · Visor solo lectura</title>
<style>body{font-family:system-ui,sans-serif;background:#15181d;color:#e6e6e6;margin:20px}button,select,input{font:inherit;margin:4px}img{max-width:100%;border:1px solid #444;image-rendering:pixelated;background:#000}.badge{display:inline-block;padding:4px 10px;border-radius:999px;background:#1e6b3a;font-weight:700;margin-right:8px}.op{background:#8a5a00}.box{display:flex;gap:20px;flex-wrap:wrap}.panel{min-width:260px}pre{background:#0e1013;padding:10px;border-radius:6px;overflow:auto;max-height:300px}</style></head>
<body><h1>Control Maestro · <span id="badge" class="badge">SOLO LECTURA</span></h1>
<p>Visor local de sesiones privadas/compartidas. Este endpoint no envía entrada. El enlace de operador se usa solo durante un handoff solicitado.</p>
<div class="box"><div class="panel"><label>Sesión: <select id="sessions"></select></label><div><img id="frame" alt="último frame de la sesión"></div></div>
<div class="panel"><h2>Estado</h2><pre id="state">(sin datos)</pre><p id="msg"></p></div></div>
<script>
let current=null;
async function loadSessions(){try{const r=await fetch('/api/sessions');const d=await r.json();const s=document.getElementById('sessions');const keep=current;s.innerHTML='';(d.sessions||[]).forEach(x=>{const o=document.createElement('option');o.value=x.session;o.textContent=x.session+(x.label?' · '+x.label:'')+' · '+x.mode+' · '+x.control_state;s.appendChild(o)});if(keep&&[...s.options].some(o=>o.value===keep))s.value=keep;else if(s.options.length)current=s.options[0].value;s.onchange=()=>{current=s.value};if(!s.options.length)current=null;}catch(e){}}
async function tick(){if(current){try{const r=await fetch('/api/state?session='+encodeURIComponent(current));const d=await r.json();document.getElementById('msg').textContent=d.ok?'':'Error: '+(d.error||r.status);if(d.ok){document.getElementById('state').textContent=JSON.stringify(d.state,null,2);document.getElementById('badge').textContent='SOLO LECTURA';document.getElementById('frame').src='/frame.bmp?session='+encodeURIComponent(current)+'&t='+Date.now();}}catch(e){}}}
loadSessions();setInterval(loadSessions,1500);setInterval(tick,300);tick();
</script></body></html>
"##;

const OPERATOR_HTML: &str = r##"<!doctype html>
<html lang="es"><head><meta charset="utf-8"><title>Control Maestro · Operador humano</title>
<style>body{font-family:system-ui,sans-serif;background:#1b1410;color:#f2e9df;margin:20px}button,select,input{font:inherit;margin:4px}img{max-width:100%;border:2px solid #d9822b;background:#000;image-rendering:pixelated;cursor:crosshair}.badge{display:inline-block;padding:4px 10px;border-radius:999px;background:#9a3d00;font-weight:700;margin-right:8px}.box{display:flex;gap:20px;flex-wrap:wrap}.panel{min-width:280px}pre{background:#0e0b09;padding:10px;border-radius:6px;overflow:auto;max-height:280px}</style></head>
<body><h1>Control Maestro · <span class="badge">OPERADOR HUMANO</span></h1>
<p><b>Handoff:</b> el agente está bloqueado mientras esta sesión esté en estado <code>handoff</code>. El token de operador es secreto; compártelo solo por tu túnel privado (SSH/WireGuard/Tailscale).</p>
<div class="box"><div class="panel"><label>Sesión: <select id="sessions"></select></label><div><img id="frame" alt="frame de la sesión" title="Clic: mover y pulsar botón 1. Clic derecho: botón 3."></div>
<p><input id="text" placeholder="texto ASCII" autocomplete="off"><button id="send">Escribir</button></p>
<p><button id="release">Devolver control al agente</button></p><p id="msg"></p></div>
<div class="panel"><h2>Estado</h2><pre id="state">(sin datos)</pre></div></div>
<script>
const token=new URLSearchParams(location.search).get('token')||'';
let current=null;let state=null;
function op(path,body){return fetch(path+'?session='+encodeURIComponent(current),{method:'POST',headers:{'Content-Type':'application/json','X-Operator-Token':token},body:JSON.stringify(body||{})}).then(async r=>({status:r.status,data:await r.json()}));}
async function loadSessions(){try{const r=await fetch('/api/sessions');const d=await r.json();const s=document.getElementById('sessions');const keep=current;s.innerHTML='';(d.sessions||[]).forEach(x=>{const o=document.createElement('option');o.value=x.session;o.textContent=x.session+(x.label?' · '+x.label:'')+' · '+x.mode+' · '+x.control_state;s.appendChild(o)});if(keep&&[...s.options].some(o=>o.value===keep))s.value=keep;else if(s.options.length)current=s.options[0].value;s.onchange=()=>{current=s.value};if(!s.options.length)current=null;}catch(e){}}
async function tick(){if(!current)return;try{const r=await fetch('/api/state?session='+encodeURIComponent(current));const d=await r.json();state=d;if(d.ok){document.getElementById('state').textContent=JSON.stringify(d.state,null,2);document.getElementById('msg').textContent=d.control_state==='handoff'?'Puedes operar: el agente está bloqueado.':'Estado: '+d.control_state+' (los controles solo actúan en handoff).';document.getElementById('frame').src='/frame.bmp?session='+encodeURIComponent(current)+'&t='+Date.now();}}catch(e){}}
const img=document.getElementById('frame');
img.addEventListener('click',async e=>{const r=img.getBoundingClientRect();const x=Math.round((e.clientX-r.left)/r.width*img.naturalWidth);const y=Math.round((e.clientY-r.top)/r.height*img.naturalHeight);const a=await op('/operator/input',{type:'move',x,y});const b=await op('/operator/input',{type:'click',button:1});document.getElementById('msg').textContent=a.ok&&b.ok?'Acción enviada':'No permitido: '+((b.data||a.data)?.error||'error');});
img.addEventListener('contextmenu',async e=>{e.preventDefault();const r=img.getBoundingClientRect();const x=Math.round((e.clientX-r.left)/r.width*img.naturalWidth);const y=Math.round((e.clientY-r.top)/r.height*img.naturalHeight);await op('/operator/input',{type:'move',x,y});await op('/operator/input',{type:'click',button:3});});
document.getElementById('send').addEventListener('click',async()=>{const text=document.getElementById('text').value;if(!text)return;const d=await op('/operator/input',{type:'text',text});document.getElementById('msg').textContent=d.ok?'Texto enviado':'No permitido: '+(d.data?.error||'error');if(d.ok)document.getElementById('text').value='';});
document.getElementById('release').addEventListener('click',async()=>{const d=await op('/operator/release',{});document.getElementById('msg').textContent=d.ok?'Control devuelto al agente.':('Error: '+(d.data?.error||'error'));});
loadSessions();setInterval(loadSessions,1500);setInterval(tick,300);tick();
</script></body></html>
"##;
