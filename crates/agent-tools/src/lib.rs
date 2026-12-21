//! Agent-facing JSON-lines tool server over private and shared Xvfb sessions.
//!
//! The server is stateful per process: one JSON request per line on stdin,
//! one JSON response per line on stdout.  Sessions are owned by the server and
//! cleaned up on `shutdown`, on EOF or on drop.
//!
//! Interaction modes (selected per session with `open_session`):
//!
//! * `private` (default): a new private `Xvfb` server with temporary auth
//!   and its own witness window.
//! * `shared`: an explicit, previously configured display endpoint and
//!   witness token (representing an existing desktop).  Requires
//!   `"consent": true`; the external display is never owned or killed by the
//!   server.
//!
//! Human control: an optional local read-only viewer ([viewer::Viewer]) can be
//! started with [`AgentServer::start_viewer`].  The agent can request
//! `handoff_session` to block its own input while a human operator uses the
//! viewer's token-protected operator channel; the operator releases control
//! to resume the agent.  This is the safe path for human verification
//! challenges, not automatic CAPTCHA solving.
//!
//! There is no real-desktop fallback and no reconnect after `session_lost`.

use agent_core::{random_hex, DisplayEndpoint, TargetId};
use desktop_linux::{
    ClickReceipt, DesktopError, ExplicitConnection, InputReceipt, PointerReceipt,
    WitnessObservation,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use session::{CleanupReport, SessionConfig, SessionError, XvfbSession};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub mod host;
pub mod mcp;
pub mod viewer;

pub use viewer::Viewer;

pub const PROTOCOL: &str = "control-maestro-agent/2";
pub const MAX_LINE_BYTES: usize = 64 * 1024;
pub const MAX_SESSIONS: usize = 8;
pub const MAX_TEXT_CHARS: usize = 4_096;

pub(crate) const CONTROL_ACTIVE: u8 = 0;
pub(crate) const CONTROL_PAUSED: u8 = 1;
pub(crate) const CONTROL_HANDOFF: u8 = 2;

pub(crate) fn control_state_name(state: u8) -> &'static str {
    match state {
        CONTROL_ACTIVE => "active",
        CONTROL_PAUSED => "paused",
        CONTROL_HANDOFF => "handoff",
        _ => "unknown",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InteractionMode {
    #[default]
    Private,
    Shared,
    SharedHost,
}

impl InteractionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            InteractionMode::Private => "private",
            InteractionMode::Shared => "shared",
            InteractionMode::SharedHost => "shared-host",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
enum ModeParam {
    #[default]
    Private,
    Shared,
    #[serde(rename = "shared-host")]
    SharedHost,
}

impl From<ModeParam> for InteractionMode {
    fn from(value: ModeParam) -> Self {
        match value {
            ModeParam::Private => InteractionMode::Private,
            ModeParam::Shared => InteractionMode::Shared,
            ModeParam::SharedHost => InteractionMode::SharedHost,
        }
    }
}

/// Explicit target on an already-existing display used by `shared` mode.
#[derive(Clone, Debug)]
pub struct SharedTarget {
    pub endpoint: DisplayEndpoint,
    pub token: String,
}

impl SharedTarget {
    pub fn new(endpoint: DisplayEndpoint, token: impl Into<String>) -> Self {
        Self {
            endpoint,
            token: token.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message)
    }
}

impl From<DesktopError> for ToolError {
    fn from(error: DesktopError) -> Self {
        let code = match &error {
            DesktopError::UnsafeEndpoint(_) => "unsafe_endpoint",
            DesktopError::ConnectFailed(_) => "connect_failed",
            DesktopError::XtestUnavailable(_) => "xtest_unavailable",
            DesktopError::Keymap(_) => "keymap_unavailable",
            DesktopError::SessionLost(_) => "session_lost",
            DesktopError::Protocol(_) => "x11_protocol_error",
            DesktopError::TargetMismatch(_) => "target_mismatch",
            DesktopError::TargetGone(_) => "target_gone",
            DesktopError::TargetNotViewable(_) => "target_not_viewable",
            DesktopError::CoordinateOutOfBounds(_) => "coordinate_out_of_bounds",
            DesktopError::UnsupportedCharacter(_) => "unsupported_character",
            DesktopError::InvalidButton(_) => "invalid_button",
            DesktopError::VerificationFailed { .. } => "verification_failed",
            DesktopError::EvidenceTimeout { .. } => "evidence_timeout",
        };
        Self::new(code, error.to_string())
    }
}

impl From<host::HostError> for ToolError {
    fn from(error: host::HostError) -> Self {
        let code = match &error {
            host::HostError::NoSession => "host_unavailable",
            host::HostError::UinputOpen(_) | host::HostError::UinputIoctl(_) => {
                "uinput_unavailable"
            }
            host::HostError::Capture(_) => "capture_failed",
            host::HostError::UnsupportedCharacter(_) => "unsupported_character",
            host::HostError::InvalidButton(_) => "invalid_button",
            host::HostError::Calibration(_) => "calibration_failed",
            host::HostError::NotCalibrated => "not_calibrated",
            host::HostError::OutOfBounds(..) => "coordinate_out_of_bounds",
            host::HostError::Io(_) => "io_error",
        };
        Self::new(code, error.to_string())
    }
}

impl From<SessionError> for ToolError {
    fn from(error: SessionError) -> Self {
        let code = match &error {
            SessionError::Io(_) => "io_error",
            SessionError::ToolNotFound(_) => "tool_not_found",
            SessionError::Auth(_) => "auth_failed",
            SessionError::XvfbStart(_) => "xvfb_start_failed",
            SessionError::Timeout(..) => "session_timeout",
            SessionError::NoFreeDisplay => "no_free_display",
            SessionError::Stopped => "session_stopped",
        };
        Self::new(code, error.to_string())
    }
}

struct OwnedPrivate {
    session: XvfbSession,
    witness_pid: u32,
}

struct AgentSession {
    label: Option<String>,
    mode: InteractionMode,
    conn: Option<ExplicitConnection>,
    target: Option<TargetId>,
    owned: Option<OwnedPrivate>,
    control: Arc<AtomicU8>,
    /// True when `open_session` was called with consent for shared mode.
    shared_consent: bool,
    host: Option<Arc<Mutex<host::HostDesktop>>>,
}

enum StopOutcome {
    Private(CleanupReport),
    SharedPreserved,
}

impl AgentSession {
    fn stop(self) -> StopOutcome {
        let AgentSession {
            conn,
            owned,
            control,
            host,
            ..
        } = self;
        control.store(CONTROL_ACTIVE, Ordering::Release);
        drop(conn);
        drop(host);
        if let Some(owned) = owned {
            let mut session = owned.session;
            StopOutcome::Private(session.stop())
        } else {
            StopOutcome::SharedPreserved
        }
    }
}

struct AuditLog {
    file: File,
}

impl AuditLog {
    fn write_entry(&mut self, entry: &Value) {
        if let Ok(line) = serde_json::to_string(entry) {
            let _ = self.file.write_all(line.as_bytes());
            let _ = self.file.write_all(b"\n");
            let _ = self.file.flush();
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ServerStats {
    requests: u64,
    succeeded: u64,
    failed: u64,
}

/// Stateful tool server.  It owns every private session it opens and only
/// connects to shared displays configured explicitly by the user.
pub struct AgentServer {
    witness_bin: PathBuf,
    config: SessionConfig,
    sessions: HashMap<String, AgentSession>,
    next_session_id: u64,
    stats: ServerStats,
    max_sessions: usize,
    shared_target: Option<SharedTarget>,
    host_enabled: bool,
    pause_file: Option<PathBuf>,
    kill_file: Option<PathBuf>,
    audit: Option<AuditLog>,
    viewer: Option<Arc<viewer::ViewerShared>>,
}

impl AgentServer {
    pub fn new(witness_bin: impl Into<PathBuf>, config: SessionConfig) -> Self {
        Self {
            witness_bin: witness_bin.into(),
            config,
            sessions: HashMap::new(),
            next_session_id: 1,
            stats: ServerStats::default(),
            max_sessions: MAX_SESSIONS,
            shared_target: None,
            host_enabled: false,
            pause_file: None,
            kill_file: None,
            audit: None,
            viewer: None,
        }
    }

    pub fn with_max_sessions(mut self, max_sessions: usize) -> Self {
        self.max_sessions = max_sessions.max(1);
        self
    }

    /// Configure the existing display/target used by `mode: "shared"`.
    pub fn with_shared_target(mut self, target: SharedTarget) -> Self {
        self.shared_target = Some(target);
        self
    }

    /// Enable `mode: "shared-host"`: real host desktop control (KDE Wayland
    /// via uinput + spectacle when `open_session` is called with consent).
    pub fn with_host_target(mut self) -> Self {
        self.host_enabled = true;
        self
    }

    /// While this file exists, agent input operations fail with
    /// `paused_by_user`; observation and cleanup keep working.
    pub fn with_pause_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.pause_file = Some(path.into());
        self
    }

    /// While this file exists, the next request stops all sessions and
    /// returns `emergency_stop`.  Out-of-band kill switch for the user.
    pub fn with_kill_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.kill_file = Some(path.into());
        self
    }

    /// Append one audit JSON line per request/response.  No request
    /// parameters, typed text, tokens or frame content are recorded.
    pub fn with_audit_log(mut self, path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path.as_ref())?;
        std::fs::set_permissions(path.as_ref(), std::fs::Permissions::from_mode(0o600))?;
        self.audit = Some(AuditLog { file });
        Ok(self)
    }

    /// Start the loopback-only read-only viewer and human-handoff operator
    /// channel.  The operator token is available on the returned [`Viewer`]
    /// and is never included in agent protocol responses.
    pub fn start_viewer(&mut self, port: u16) -> io::Result<Viewer> {
        let viewer = Viewer::start(port)?;
        self.viewer = Some(viewer.shared());
        Ok(viewer)
    }

    pub fn open_sessions(&self) -> usize {
        self.sessions.len()
    }

    /// Serve JSON-lines until EOF or a `shutdown` request.
    pub fn run<R: BufRead, W: Write>(&mut self, mut reader: R, mut writer: W) -> io::Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (response, shutdown) = self.handle_json(trimmed);
            serde_json::to_writer(&mut writer, &response)
                .map_err(|error| io::Error::other(error.to_string()))?;
            writer.write_all(b"\n")?;
            writer.flush()?;
            if shutdown {
                break;
            }
        }
        let _ = self.stop_all_sessions();
        Ok(())
    }

    /// Handle one JSON request line, returning `(response_json, shutdown)`.
    pub fn handle_json(&mut self, line: &str) -> (Value, bool) {
        self.stats.requests += 1;
        let started = Instant::now();
        let parsed: Option<Value> = serde_json::from_str(line).ok();
        let initial_id = parsed
            .as_ref()
            .and_then(|value| value.get("id").cloned())
            .unwrap_or(Value::Null);
        let op_audit = parsed
            .as_ref()
            .and_then(|value| value.get("op"))
            .and_then(Value::as_str)
            .unwrap_or("<invalid>")
            .to_string();
        let session_before = parsed
            .as_ref()
            .and_then(|value| value.get("session"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut mode_audit = parsed
            .as_ref()
            .and_then(|value| value.get("mode"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if mode_audit.is_none() {
            if let Some(session_id) = &session_before {
                if let Some(session) = self.sessions.get(session_id) {
                    mode_audit = Some(session.mode.as_str().to_string());
                }
            }
        }

        let (response, shutdown) = self.handle_inner(line, parsed, initial_id);
        let session_audit = session_before.or_else(|| {
            response
                .pointer("/result/session")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        if mode_audit.is_none() {
            mode_audit = response
                .pointer("/result/mode")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        self.write_audit(
            started,
            line,
            &response,
            &op_audit,
            session_audit.as_deref(),
            mode_audit.as_deref(),
        );
        (response, shutdown)
    }

    fn handle_inner(
        &mut self,
        line: &str,
        parsed: Option<Value>,
        initial_id: Value,
    ) -> (Value, bool) {
        if self.kill_file.as_ref().is_some_and(|path| path.exists()) {
            let _ = self.stop_all_sessions();
            return (
                self.finish_error(
                    initial_id,
                    ToolError::new(
                        "emergency_stop",
                        "kill file present; all sessions stopped and server terminated",
                    ),
                ),
                true,
            );
        }
        if line.len() > MAX_LINE_BYTES {
            return (
                self.finish_error(
                    initial_id,
                    ToolError::new(
                        "request_too_large",
                        format!("request line exceeds {MAX_LINE_BYTES} bytes"),
                    ),
                ),
                false,
            );
        }
        let raw = match parsed {
            Some(value) => value,
            None => {
                return (
                    self.finish_error(initial_id, ToolError::invalid("invalid JSON")),
                    false,
                );
            }
        };
        let id = raw.get("id").cloned().unwrap_or(Value::Null);
        let request: Request = match serde_json::from_value(raw) {
            Ok(request) => request,
            Err(error) => {
                return (
                    self.finish_error(
                        id,
                        ToolError::invalid(format!("invalid request envelope: {error}")),
                    ),
                    false,
                );
            }
        };
        let shutdown = request.op == "shutdown";
        let response = match self.dispatch(&request.op, Value::Object(request.params)) {
            Ok(result) => self.finish_ok(id, result),
            Err(error) => self.finish_error(id, error),
        };
        (response, shutdown)
    }

    fn finish_ok(&mut self, id: Value, result: Value) -> Value {
        self.stats.succeeded += 1;
        json!({"id": id, "ok": true, "result": result})
    }

    fn finish_error(&mut self, id: Value, error: ToolError) -> Value {
        self.stats.failed += 1;
        json!({
            "id": id,
            "ok": false,
            "error": {"code": error.code, "message": error.message}
        })
    }

    fn write_audit(
        &mut self,
        started: Instant,
        line: &str,
        response: &Value,
        op: &str,
        session: Option<&str>,
        mode: Option<&str>,
    ) {
        let Some(audit) = self.audit.as_mut() else {
            return;
        };
        let response_len = serde_json::to_string(response)
            .map(|text| text.len() + 1)
            .unwrap_or(0);
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        let entry = json!({
            "ts_ms": ts_ms,
            "id": response.get("id").cloned().unwrap_or(Value::Null),
            "op": op,
            "session": session,
            "mode": mode,
            "ok": response.get("ok").and_then(Value::as_bool).unwrap_or(false),
            "error_code": response.pointer("/error/code").and_then(Value::as_str),
            "latency_us": started.elapsed().as_micros() as u64,
            "request_bytes": line.len(),
            "response_bytes": response_len
        });
        audit.write_entry(&entry);
    }

    fn dispatch(&mut self, op: &str, params: Value) -> Result<Value, ToolError> {
        match op {
            "capabilities" => Ok(self.capabilities()),
            "stats" => Ok(self.stats_json()),
            "open_session" => self.op_open_session(parse_params(params)?),
            "list_sessions" => Ok(self.op_list_sessions()),
            "observe" => self.op_observe(parse_params(params)?),
            "move_pointer" => self.op_move_pointer(parse_params(params)?),
            "move_by" => self.op_move_by(parse_params(params)?),
            "calibrate" => self.op_calibrate(parse_params(params)?),
            "move_to" => self.op_move_to(parse_params(params)?),
            "move_path" => self.op_move_path(parse_params(params)?),
            "verify_pointer" => self.op_verify_pointer(parse_params(params)?),
            "type_text" => self.op_type_text(parse_params(params)?),
            "click" => self.op_click(parse_params(params)?),
            "pause_session" => self.op_pause_session(parse_params(params)?),
            "resume_session" => self.op_resume_session(parse_params(params)?),
            "handoff_session" => self.op_handoff_session(parse_params(params)?),
            "stop_session" => self.op_stop_session(parse_params(params)?),
            "shutdown" => Ok(self.op_shutdown()),
            other => Err(ToolError::new(
                "unknown_operation",
                format!("unknown operation: {other}"),
            )),
        }
    }

    fn capabilities(&self) -> Value {
        json!({
            "protocol": PROTOCOL,
            "transport": "stdio-jsonl",
            "ops": [
                "capabilities",
                "open_session",
                "list_sessions",
                "observe",
                "move_pointer",
                "move_by",
                "calibrate",
                "move_to",
                "move_path",
                "verify_pointer",
                "type_text",
                "click",
                "pause_session",
                "resume_session",
                "handoff_session",
                "stop_session",
                "stats",
                "shutdown"
            ],
            "modes": ["private", "shared", "shared-host"],
            "default_mode": "private",
            "shared_configured": self.shared_target.is_some(),
            "shared_host_configured": self.host_enabled,
            "handoff_available": self.viewer.is_some(),
            "isolation": "private-xvfb-only",
            "input": {
                "keyboard": "ascii-xtest",
                "pointer": "window-relative",
                "buttons": [1, 2, 3, 4, 5]
            },
            "limits": {
                "max_line_bytes": MAX_LINE_BYTES,
                "max_sessions": self.max_sessions,
                "max_text_chars": MAX_TEXT_CHARS
            },
            "human_verification": {
                "mode": "handoff-only",
                "automated_solving": false,
                "anti_bot_evasion": false
            },
            "live": {
                "mode": "simulation-only",
                "command": "agent-cli live-demo"
            }
        })
    }

    fn stats_json(&self) -> Value {
        json!({
            "protocol": PROTOCOL,
            "requests": self.stats.requests,
            // The stats response itself will succeed after this snapshot.
            "succeeded": self.stats.succeeded + 1,
            "failed": self.stats.failed,
            "open_sessions": self.sessions.len(),
            "max_sessions": self.max_sessions
        })
    }

    fn register_in_viewer(&self, session_id: &str, session: &AgentSession) {
        if let Some(viewer) = &self.viewer {
            if let Some(host) = &session.host {
                viewer.add(
                    session_id,
                    viewer::ViewSession::new_host(
                        session.label.clone(),
                        session.mode.as_str(),
                        Arc::clone(host),
                        Arc::clone(&session.control),
                    ),
                );
            } else if let (Some(conn), Some(target)) = (&session.conn, &session.target) {
                viewer.add(
                    session_id,
                    viewer::ViewSession::new_witness(
                        session.label.clone(),
                        session.mode.as_str(),
                        conn.endpoint().clone(),
                        target.clone(),
                        Arc::clone(&session.control),
                    ),
                );
            }
        }
    }

    fn unregister_from_viewer(&self, session_id: &str) {
        if let Some(viewer) = &self.viewer {
            viewer.remove(session_id);
        }
    }

    fn op_open_session(&mut self, params: OpenParams) -> Result<Value, ToolError> {
        if self.sessions.len() >= self.max_sessions {
            return Err(ToolError::new(
                "session_limit",
                format!("at most {} sessions may be open", self.max_sessions),
            ));
        }
        let mode: InteractionMode = params.mode.into();
        match mode {
            InteractionMode::Private => self.open_private_session(params.label),
            InteractionMode::Shared => self.open_shared_session(params.label, params.consent),
            InteractionMode::SharedHost => self.open_host_session(params.label, params.consent),
        }
    }

    fn open_private_session(&mut self, label: Option<String>) -> Result<Value, ToolError> {
        let mut session = XvfbSession::start(&self.config)?;
        let token = random_hex(16).map_err(|error| {
            ToolError::new("io_error", format!("generating witness token: {error}"))
        })?;
        let witness_pid = session.spawn(&self.witness_bin, &["--token", &token])?;
        let deadline = Instant::now() + self.config.startup_timeout;
        let mut last_error: String;

        let (conn, target, initial) = loop {
            match ExplicitConnection::connect_explicit(session.endpoint()) {
                Ok(conn) => match conn.find_target_by_token(&token) {
                    Ok(target) => match conn.observe_witness(&target) {
                        Ok(initial) => break (conn, target, initial),
                        Err(error) if retryable_startup(&error) => {
                            last_error = error.to_string();
                        }
                        Err(error) => return Err(error.into()),
                    },
                    Err(error) if retryable_startup(&error) => {
                        last_error = error.to_string();
                    }
                    Err(error) => return Err(error.into()),
                },
                Err(error) => {
                    last_error = error.to_string();
                }
            }
            if Instant::now() >= deadline {
                return Err(ToolError::new(
                    "startup_timeout",
                    format!(
                        "witness did not become verifiable within {:?}: {last_error}",
                        self.config.startup_timeout
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        };

        let session_id = format!("s{}", self.next_session_id);
        self.next_session_id += 1;
        let control = Arc::new(AtomicU8::new(CONTROL_ACTIVE));
        let result = json!({
            "session": session_id,
            "label": label,
            "mode": "private",
            "display": session.display_number(),
            "target": target_json(&target),
            "witness_pid": witness_pid,
            "xvfb_pid": session.xvfb_pid(),
            "isolation": "private-xvfb-only",
            "external_session_preserved": false,
            "control_state": "active",
            "initial": observation_json(&initial)
        });
        let agent_session = AgentSession {
            label,
            mode: InteractionMode::Private,
            conn: Some(conn),
            target: Some(target),
            owned: Some(OwnedPrivate {
                session,
                witness_pid,
            }),
            control,
            shared_consent: false,
            host: None,
        };
        self.register_in_viewer(&session_id, &agent_session);
        self.sessions.insert(session_id, agent_session);
        Ok(result)
    }

    fn open_shared_session(
        &mut self,
        label: Option<String>,
        consent: bool,
    ) -> Result<Value, ToolError> {
        if !consent {
            return Err(ToolError::new(
                "consent_required",
                "shared mode requires explicit \"consent\": true for this task",
            ));
        }
        if self
            .sessions
            .values()
            .any(|session| session.mode == InteractionMode::Shared)
        {
            return Err(ToolError::new(
                "shared_in_use",
                "a shared session is already open; stop it before opening another",
            ));
        }
        let shared = self.shared_target.clone().ok_or_else(|| {
            ToolError::new(
                "shared_unavailable",
                "no shared display target was configured for this server",
            )
        })?;
        let conn = ExplicitConnection::connect_explicit_shared(&shared.endpoint)?;
        let target = conn.find_target_by_token(&shared.token)?;
        let initial = conn.observe_witness(&target)?;

        let session_id = format!("s{}", self.next_session_id);
        self.next_session_id += 1;
        let control = Arc::new(AtomicU8::new(CONTROL_ACTIVE));
        let result = json!({
            "session": session_id,
            "label": label,
            "mode": "shared",
            "display": target.display,
            "target": target_json(&target),
            "witness_pid": target.pid,
            "xvfb_pid": Value::Null,
            "isolation": "shared-explicit-display",
            "external_session_preserved": true,
            "control_state": "active",
            "initial": observation_json(&initial)
        });
        let agent_session = AgentSession {
            label,
            mode: InteractionMode::Shared,
            conn: Some(conn),
            target: Some(target),
            owned: None,
            control,
            shared_consent: true,
            host: None,
        };
        self.register_in_viewer(&session_id, &agent_session);
        self.sessions.insert(session_id, agent_session);
        Ok(result)
    }

    fn open_host_session(
        &mut self,
        label: Option<String>,
        consent: bool,
    ) -> Result<Value, ToolError> {
        if !consent {
            return Err(ToolError::new(
                "consent_required",
                "shared-host mode requires explicit \"consent\": true for this task",
            ));
        }
        if !self.host_enabled {
            return Err(ToolError::new(
                "host_unavailable",
                "host shared mode is not enabled; start serve with --shared-host",
            ));
        }
        if self.sessions.values().any(|session| {
            matches!(
                session.mode,
                InteractionMode::Shared | InteractionMode::SharedHost
            )
        }) {
            return Err(ToolError::new(
                "shared_in_use",
                "a shared session is already open; stop it before opening another",
            ));
        }
        let terminal = host::HostDesktop::open()?;
        let (width, height) = terminal.screen_size();
        let host = Arc::new(Mutex::new(terminal));
        let session_id = format!("s{}", self.next_session_id);
        self.next_session_id += 1;
        let control = Arc::new(AtomicU8::new(CONTROL_ACTIVE));
        let initial = {
            let guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            host_observation_json(&control, width, height, Some(&guard))
        };
        let result = json!({
            "session": session_id,
            "label": label,
            "mode": "shared-host",
            "display": Value::Null,
            "screen": {"width": width, "height": height},
            "target": Value::Null,
            "witness_pid": Value::Null,
            "xvfb_pid": Value::Null,
            "isolation": "shared-host-wayland",
            "external_session_preserved": true,
            "consent": true,
            "control_state": "active",
            "initial": initial
        });
        let agent_session = AgentSession {
            label,
            mode: InteractionMode::SharedHost,
            conn: None,
            target: None,
            owned: None,
            control,
            shared_consent: true,
            host: Some(host),
        };
        self.register_in_viewer(&session_id, &agent_session);
        self.sessions.insert(session_id, agent_session);
        Ok(result)
    }

    fn op_list_sessions(&self) -> Value {
        let mut ids: Vec<&String> = self.sessions.keys().collect();
        ids.sort();
        let sessions: Vec<Value> = ids
            .into_iter()
            .filter_map(|id| self.sessions.get(id).map(|rig| (id, rig)))
            .map(|(id, rig)| {
                let control_state = control_state_name(rig.control.load(Ordering::Acquire));
                if let Some(host) = &rig.host {
                    let guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let (width, height) = guard.screen_size();
                    json!({
                        "session": id,
                        "label": rig.label,
                        "mode": rig.mode.as_str(),
                        "display": Value::Null,
                        "screen": {"width": width, "height": height},
                        "target": Value::Null,
                        "witness_pid": Value::Null,
                        "xvfb_pid": Value::Null,
                        "external_session_preserved": true,
                        "shared_consent": rig.shared_consent,
                        "control_state": control_state
                    })
                } else {
                    let target = rig.target.as_ref().expect("witness target");
                    json!({
                        "session": id,
                        "label": rig.label,
                        "mode": rig.mode.as_str(),
                        "display": rig.session_display(),
                        "target": target_json(target),
                        "witness_pid": rig.witness_pid(),
                        "xvfb_pid": rig.owned.as_ref().map(|owned| owned.session.xvfb_pid()),
                        "external_session_preserved": rig.mode != InteractionMode::Private,
                        "shared_consent": rig.shared_consent,
                        "control_state": control_state
                    })
                }
            })
            .collect();
        json!({"sessions": sessions})
    }

    fn session_mut(&mut self, id: &str) -> Result<&mut AgentSession, ToolError> {
        self.sessions
            .get_mut(id)
            .ok_or_else(|| ToolError::new("unknown_session", format!("unknown session: {id}")))
    }

    fn ensure_agent_can_input(&self, session_id: &str) -> Result<(), ToolError> {
        if self.pause_file.as_ref().is_some_and(|path| path.exists()) {
            return Err(ToolError::new(
                "paused_by_user",
                "pause file present; agent input operations are blocked",
            ));
        }
        let rig = self.sessions.get(session_id).ok_or_else(|| {
            ToolError::new("unknown_session", format!("unknown session: {session_id}"))
        })?;
        match rig.control.load(Ordering::Acquire) {
            CONTROL_ACTIVE => Ok(()),
            CONTROL_PAUSED => Err(ToolError::new(
                "session_paused",
                format!("session {session_id} is paused"),
            )),
            CONTROL_HANDOFF => Err(ToolError::new(
                "awaiting_human",
                format!(
                    "session {session_id} is under human operator control; agent input is blocked until release"
                ),
            )),
            _ => Err(ToolError::new("invalid_state", "unknown control state")),
        }
    }

    fn op_observe(&mut self, params: SessionParams) -> Result<Value, ToolError> {
        let rig = self.session_mut(&params.session)?;
        if let Some(host) = &rig.host {
            let guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (width, height) = guard.screen_size();
            return Ok(host_observation_json(
                &rig.control,
                width,
                height,
                Some(&guard),
            ));
        }
        let mode = rig.mode;
        let control = rig.control.load(Ordering::Acquire);
        let observation = rig
            .conn
            .as_ref()
            .expect("witness connection")
            .observe_witness(rig.target.as_ref().expect("witness target"))?;
        let mut value = observation_json(&observation);
        if let Some(object) = value.as_object_mut() {
            object.insert("mode".to_string(), json!(mode.as_str()));
            object.insert(
                "control_state".to_string(),
                json!(control_state_name(control)),
            );
        }
        Ok(value)
    }

    fn op_move_pointer(&mut self, params: MovePointerParams) -> Result<Value, ToolError> {
        self.ensure_agent_can_input(&params.session)?;
        let rig = self.session_mut(&params.session)?;
        if rig.host.is_some() {
            return Err(ToolError::new(
                "unsupported_in_mode",
                "shared-host uses relative move_by(dx, dy), not window-relative move_pointer",
            ));
        }
        let receipt: PointerReceipt = rig
            .conn
            .as_mut()
            .expect("witness connection")
            .move_pointer(
                rig.target.as_ref().expect("witness target"),
                params.x,
                params.y,
            )?;
        Ok(json!({
            "session": params.session,
            "mode": rig.mode.as_str(),
            "pointer": pointer_json(receipt.pointer)
        }))
    }

    fn op_move_by(&mut self, params: MoveByParams) -> Result<Value, ToolError> {
        self.ensure_agent_can_input(&params.session)?;
        let rig = self.session_mut(&params.session)?;
        let host = rig.host.as_ref().ok_or_else(|| {
            ToolError::new(
                "unsupported_in_mode",
                "move_by is only available in shared-host mode",
            )
        })?;
        host.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .move_by(params.dx, params.dy)?;
        Ok(json!({
            "session": params.session,
            "mode": "shared-host",
            "moved": {"dx": params.dx, "dy": params.dy}
        }))
    }

    fn op_calibrate(&mut self, params: CalibrateParams) -> Result<Value, ToolError> {
        self.ensure_agent_can_input(&params.session)?;
        let rig = self.session_mut(&params.session)?;
        let host = rig.host.as_ref().ok_or_else(|| {
            ToolError::new(
                "unsupported_in_mode",
                "calibrate is only available in shared-host mode",
            )
        })?;
        let anchor = match (params.anchor_x, params.anchor_y) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => None,
            _ => {
                return Err(ToolError::invalid(
                    "anchor_x and anchor_y must be given together",
                ))
            }
        };
        let report = host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .calibrate_pointer(anchor)?;
        let samples: Vec<Value> = report
            .samples
            .iter()
            .map(|s| {
                json!({
                    "sent_dx": s.sent_dx, "sent_dy": s.sent_dy,
                    "observed_dx": s.observed_dx, "observed_dy": s.observed_dy
                })
            })
            .collect();
        Ok(json!({
            "session": params.session,
            "mode": "shared-host",
            "calibration": {
                "anchor": {"x": report.anchor.0, "y": report.anchor.1},
                "gain_x": report.gain_x,
                "gain_y": report.gain_y,
                "rmse_px": report.rmse_px,
                "samples": samples,
                "duration_ms": report.duration_ms
            }
        }))
    }

    fn op_move_to(&mut self, params: MoveToParams) -> Result<Value, ToolError> {
        self.ensure_agent_can_input(&params.session)?;
        let rig = self.session_mut(&params.session)?;
        let host = rig.host.as_ref().ok_or_else(|| {
            ToolError::new(
                "unsupported_in_mode",
                "move_to is only available in shared-host mode",
            )
        })?;
        let predicted = host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .move_to(params.x, params.y)?;
        Ok(json!({
            "session": params.session,
            "mode": "shared-host",
            "target": {"x": params.x, "y": params.y},
            "predicted": {"x": predicted.0, "y": predicted.1}
        }))
    }

    fn op_move_path(&mut self, params: MovePathParams) -> Result<Value, ToolError> {
        if params.points.is_empty() || params.points.len() > 512 {
            return Err(ToolError::invalid("points must contain 1..=512 waypoints"));
        }
        self.ensure_agent_can_input(&params.session)?;
        let rig = self.session_mut(&params.session)?;
        let host = rig.host.as_ref().ok_or_else(|| {
            ToolError::new(
                "unsupported_in_mode",
                "move_path is only available in shared-host mode",
            )
        })?;
        let points: Vec<(u16, u16)> = params.points.iter().map(|p| (p.x, p.y)).collect();
        let (predicted, duration_ms) = host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .move_path(&points)?;
        Ok(json!({
            "session": params.session,
            "mode": "shared-host",
            "points": points.len(),
            "predicted": {"x": predicted.0, "y": predicted.1},
            "duration_ms": duration_ms
        }))
    }

    fn op_verify_pointer(&mut self, params: SessionParams) -> Result<Value, ToolError> {
        let rig = self.session_mut(&params.session)?;
        let host = rig.host.as_ref().ok_or_else(|| {
            ToolError::new(
                "unsupported_in_mode",
                "verify_pointer is only available in shared-host mode",
            )
        })?;
        let check = host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .verify_pointer()?;
        Ok(json!({
            "session": params.session,
            "mode": "shared-host",
            "expected": {"x": check.expected.0, "y": check.expected.1},
            "observed": {"x": check.observed.0, "y": check.observed.1},
            "error_px": check.error_px
        }))
    }

    fn op_type_text(&mut self, params: TypeTextParams) -> Result<Value, ToolError> {
        let char_count = params.text.chars().count();
        if char_count > MAX_TEXT_CHARS {
            return Err(ToolError::invalid(format!(
                "text has {char_count} chars, limit is {MAX_TEXT_CHARS}"
            )));
        }
        self.ensure_agent_can_input(&params.session)?;
        let rig = self.session_mut(&params.session)?;
        if let Some(host) = &rig.host {
            let mut guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.type_text(&params.text)?;
            return Ok(json!({
                "session": params.session,
                "mode": "shared-host",
                "sent": params.text,
                "chars_sent": guard.chars_sent()
            }));
        }
        let receipt: InputReceipt = rig
            .conn
            .as_mut()
            .expect("witness connection")
            .type_text(rig.target.as_ref().expect("witness target"), &params.text)?;
        let mut value = input_receipt_json(&params.session, &receipt);
        if let Some(object) = value.as_object_mut() {
            object.insert("mode".to_string(), json!(rig.mode.as_str()));
        }
        Ok(value)
    }

    fn op_click(&mut self, params: ClickParams) -> Result<Value, ToolError> {
        self.ensure_agent_can_input(&params.session)?;
        let rig = self.session_mut(&params.session)?;
        if let Some(host) = &rig.host {
            let mut guard = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.click(params.button)?;
            return Ok(json!({
                "session": params.session,
                "mode": "shared-host",
                "button": params.button,
                "clicks_sent": guard.clicks_sent()
            }));
        }
        let receipt: ClickReceipt = rig
            .conn
            .as_mut()
            .expect("witness connection")
            .click(rig.target.as_ref().expect("witness target"), params.button)?;
        let mut value = click_receipt_json(&params.session, &receipt);
        if let Some(object) = value.as_object_mut() {
            object.insert("mode".to_string(), json!(rig.mode.as_str()));
        }
        Ok(value)
    }

    fn op_pause_session(&mut self, params: SessionParams) -> Result<Value, ToolError> {
        let rig = self.session_mut(&params.session)?;
        let current = rig.control.load(Ordering::Acquire);
        if current == CONTROL_HANDOFF {
            return Err(ToolError::new(
                "awaiting_human",
                "cannot pause an agent session that is in human handoff",
            ));
        }
        rig.control.store(CONTROL_PAUSED, Ordering::Release);
        Ok(json!({
            "session": params.session,
            "control_state": "paused",
            "paused": true
        }))
    }

    fn op_resume_session(&mut self, params: SessionParams) -> Result<Value, ToolError> {
        let rig = self.session_mut(&params.session)?;
        let current = rig.control.load(Ordering::Acquire);
        if current == CONTROL_HANDOFF {
            return Err(ToolError::new(
                "awaiting_human",
                "the human operator must release handoff before the agent can resume",
            ));
        }
        rig.control.store(CONTROL_ACTIVE, Ordering::Release);
        Ok(json!({
            "session": params.session,
            "control_state": "active",
            "paused": false
        }))
    }

    fn op_handoff_session(&mut self, params: SessionParams) -> Result<Value, ToolError> {
        if self.viewer.is_none() {
            return Err(ToolError::new(
                "handoff_unavailable",
                "start the local viewer/operator channel before requesting human handoff",
            ));
        }
        let rig = self.session_mut(&params.session)?;
        rig.control.store(CONTROL_HANDOFF, Ordering::Release);
        Ok(json!({
            "session": params.session,
            "mode": rig.mode.as_str(),
            "control_state": "handoff",
            "awaiting_human": true,
            "agent_input_blocked": true,
            "operator_channel": "local-viewer",
            "operator_page_available": true
        }))
    }

    fn op_stop_session(&mut self, params: SessionParams) -> Result<Value, ToolError> {
        self.stop_session_with_reason(&params.session, "stopped")
    }

    fn stop_session_with_reason(
        &mut self,
        session_id: &str,
        reason: &str,
    ) -> Result<Value, ToolError> {
        let rig = self.sessions.remove(session_id).ok_or_else(|| {
            ToolError::new("unknown_session", format!("unknown session: {session_id}"))
        })?;
        let mode = rig.mode;
        self.unregister_from_viewer(session_id);
        let outcome = rig.stop();
        Ok(match outcome {
            StopOutcome::Private(report) => json!({
                "session": session_id,
                "mode": mode.as_str(),
                "reason": reason,
                "external_session_preserved": false,
                "cleanup": cleanup_json(&report)
            }),
            StopOutcome::SharedPreserved => json!({
                "session": session_id,
                "mode": mode.as_str(),
                "reason": reason,
                "external_session_preserved": true,
                "cleanup": Value::Null
            }),
        })
    }

    fn op_shutdown(&mut self) -> Value {
        let reports = self.stop_all_sessions();
        let sessions: Vec<Value> = reports
            .into_iter()
            .map(|(session, mode, outcome)| match outcome {
                StopOutcome::Private(report) => json!({
                    "session": session,
                    "mode": mode.as_str(),
                    "external_session_preserved": false,
                    "cleanup": cleanup_json(&report)
                }),
                StopOutcome::SharedPreserved => json!({
                    "session": session,
                    "mode": mode.as_str(),
                    "external_session_preserved": true,
                    "cleanup": Value::Null
                }),
            })
            .collect();
        json!({"server_stopped": true, "sessions": sessions})
    }

    fn stop_all_sessions(&mut self) -> Vec<(String, InteractionMode, StopOutcome)> {
        if let Some(viewer) = &self.viewer {
            viewer.clear();
        }
        let mut ids: Vec<String> = self.sessions.keys().cloned().collect();
        ids.sort();
        let mut reports = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(rig) = self.sessions.remove(&id) {
                let mode = rig.mode;
                reports.push((id, mode, rig.stop()));
            }
        }
        reports
    }
}

impl Drop for AgentServer {
    fn drop(&mut self) {
        let _ = self.stop_all_sessions();
    }
}

impl AgentSession {
    fn session_display(&self) -> u32 {
        self.target
            .as_ref()
            .map(|target| target.display)
            .unwrap_or(0)
    }

    fn witness_pid(&self) -> u32 {
        self.owned
            .as_ref()
            .map(|owned| owned.witness_pid)
            .or_else(|| self.target.as_ref().map(|target| target.pid))
            .unwrap_or(0)
    }
}

fn retryable_startup(error: &DesktopError) -> bool {
    matches!(
        error,
        DesktopError::TargetGone(_)
            | DesktopError::TargetNotViewable(_)
            | DesktopError::TargetMismatch(_)
    )
}

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    #[allow(dead_code)]
    id: Value,
    op: String,
    #[serde(flatten)]
    params: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenParams {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    mode: ModeParam,
    #[serde(default)]
    consent: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionParams {
    session: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MovePointerParams {
    session: String,
    x: u16,
    y: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveByParams {
    session: String,
    dx: i32,
    dy: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalibrateParams {
    session: String,
    #[serde(default)]
    anchor_x: Option<u16>,
    #[serde(default)]
    anchor_y: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveToParams {
    session: String,
    x: u16,
    y: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathPoint {
    x: u16,
    y: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MovePathParams {
    session: String,
    points: Vec<PathPoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeTextParams {
    session: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClickParams {
    session: String,
    button: u8,
}

fn parse_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ToolError> {
    serde_json::from_value(params)
        .map_err(|error| ToolError::invalid(format!("invalid parameters: {error}")))
}

fn target_json(target: &TargetId) -> Value {
    json!({
        "display": target.display,
        "window": target.window,
        "pid": target.pid,
        "generation": target.generation,
    })
}

fn pointer_json(pointer: (i16, i16)) -> Value {
    json!({"x": pointer.0, "y": pointer.1})
}

pub(crate) fn observation_json(observation: &WitnessObservation) -> Value {
    json!({
        "session_target": target_json(&observation.target),
        "text": observation.text,
        "rev": observation.rev,
        "clicks": observation.clicks,
        "pointer": pointer_json(observation.pointer),
        "focus": observation.focus,
        "geometry": {
            "x": observation.geometry.x,
            "y": observation.geometry.y,
            "width": observation.geometry.width,
            "height": observation.geometry.height
        }
    })
}

fn input_receipt_json(session: &str, receipt: &InputReceipt) -> Value {
    json!({
        "session": session,
        "sent": receipt.sent,
        "observed_text": receipt.observed_text,
        "base_rev": receipt.base_rev,
        "rev": receipt.rev,
        "pointer": pointer_json(receipt.pointer),
        "focus": receipt.focus,
        "clicks": receipt.clicks
    })
}

fn click_receipt_json(session: &str, receipt: &ClickReceipt) -> Value {
    json!({
        "session": session,
        "base_rev": receipt.base_rev,
        "rev": receipt.rev,
        "clicks": receipt.clicks,
        "pointer": pointer_json(receipt.pointer),
        "focus": receipt.focus
    })
}

fn host_observation_json(
    control: &Arc<AtomicU8>,
    width: u16,
    height: u16,
    desktop: Option<&host::HostDesktop>,
) -> Value {
    let mut value = json!({
        "mode": "shared-host",
        "control_state": control_state_name(control.load(Ordering::Acquire)),
        "screen": {"width": width, "height": height},
        "verified_by": "screen-capture",
    });
    if let Some(desktop) = desktop {
        if let Some(object) = value.as_object_mut() {
            object.insert("clicks_sent".to_string(), json!(desktop.clicks_sent()));
            object.insert("chars_sent".to_string(), json!(desktop.chars_sent()));
            object.insert("calibrated".to_string(), json!(desktop.is_calibrated()));
            if let Some((gain_x, gain_y, rmse_px)) = desktop.profile_json() {
                object.insert(
                    "pointer_profile".to_string(),
                    json!({"gain_x": gain_x, "gain_y": gain_y, "rmse_px": rmse_px}),
                );
            }
        }
    }
    value
}

fn cleanup_json(report: &CleanupReport) -> Value {
    json!({
        "display": report.display,
        "clean": report.is_clean(),
        "processes_terminated": report.processes_terminated,
        "processes_already_exited": report.processes_already_exited,
        "leftover_pids": report.leftover_pids,
        "display_artifacts_removed": report.display_artifacts_removed,
        "auth_file_removed": report.auth_file_removed,
        "session_dir_removed": report.session_dir_removed
    })
}
