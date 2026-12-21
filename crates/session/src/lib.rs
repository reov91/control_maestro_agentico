//! Private Xvfb sessions with temporary X11 authentication.
//!
//! A session owns:
//! * one Xvfb process bound to a random, non-default display with its own
//!   `Xauthority` file;
//! * a private 0700 directory tree used as HOME, TMPDIR, XDG dirs and for the
//!   Xauthority file;
//! * every child process started through [`XvfbSession::spawn`].
//!
//! Children are started with a cleared environment and an explicit whitelist,
//! so the human `DISPLAY`, `WAYLAND_DISPLAY`, session D-Bus address or
//! compositor socket are never inherited.
//!
//! The session has no reconnection logic.  If Xvfb disappears, the adapter
//! connection fails and the caller must decide what to do; nothing falls back
//! to the default display.

use agent_core::{hex_encode, random_bytes, random_hex, DisplayEndpoint};
use std::env;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;

const MIN_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const DISPLAY_RANGE_START: u32 = 100;
const DISPLAY_RANGE_SIZE: u32 = 9000;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("required tool not found: {0}")]
    ToolNotFound(String),
    #[error("temporary X authentication failed: {0}")]
    Auth(String),
    #[error("Xvfb failed to start: {0}")]
    XvfbStart(String),
    #[error("session startup timed out after {0:?}: {1}")]
    Timeout(Duration, String),
    #[error("could not allocate a free X display")]
    NoFreeDisplay,
    #[error("session has already been stopped")]
    Stopped,
}

/// Parameters for a private Xvfb session.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub width: u16,
    pub height: u16,
    pub depth: u8,
    pub startup_timeout: Duration,
    /// Override for the Xvfb executable.  Falls back to `XVFB_BIN` and then PATH.
    pub xvfb_bin: Option<PathBuf>,
    /// Override for the xauth executable.  Falls back to `XAUTH_BIN` and then PATH.
    pub xauth_bin: Option<PathBuf>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            depth: 24,
            startup_timeout: Duration::from_secs(5),
            xvfb_bin: None,
            xauth_bin: None,
        }
    }
}

/// Evidence returned by [`XvfbSession::stop`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupReport {
    pub display: u32,
    pub processes_terminated: Vec<u32>,
    pub processes_already_exited: Vec<u32>,
    pub leftover_pids: Vec<u32>,
    pub display_artifacts_removed: Vec<String>,
    pub auth_file_removed: bool,
    pub session_dir_removed: bool,
}

impl CleanupReport {
    pub fn is_clean(&self) -> bool {
        self.leftover_pids.is_empty() && self.auth_file_removed && self.session_dir_removed
    }
}

struct ManagedChild {
    child: Child,
    pid: u32,
}

/// A live private X server with its own auth cookie and sanitized children.
pub struct XvfbSession {
    display: u32,
    cookie: [u8; 16],
    endpoint: DisplayEndpoint,
    dir: PathBuf,
    xauthority: PathBuf,
    xvfb: Option<Child>,
    xvfb_pid: u32,
    xvfb_log: PathBuf,
    children: Vec<ManagedChild>,
    stopped: bool,
    last_report: Option<CleanupReport>,
}

impl XvfbSession {
    /// Start an Xvfb server on a random high display with temporary auth.
    pub fn start(config: &SessionConfig) -> Result<Self, SessionError> {
        let xvfb_bin = resolve_tool(config.xvfb_bin.clone(), "XVFB_BIN", "Xvfb")?;
        let xauth_bin = resolve_tool(config.xauth_bin.clone(), "XAUTH_BIN", "xauth")?;

        ensure_x11_socket_dir();

        let human_display = env::var("DISPLAY")
            .ok()
            .and_then(|value| parse_display_number(&value));

        // A display can be taken by another process between the free-check
        // and Xvfb's bind.  Retry with a fresh random display if that race or
        // an early Xvfb exit happens.
        let mut last_error: Option<SessionError> = None;
        for _ in 0..4 {
            let (display, cookie) = allocate_display(human_display)?;
            let dir = create_session_dir()?;
            let error =
                match Self::launch(config, &xvfb_bin, &xauth_bin, display, cookie, dir.clone()) {
                    Ok(session) => return Ok(session),
                    Err(error) => error,
                };
            let _ = fs::remove_dir_all(&dir);
            match error {
                SessionError::XvfbStart(_) | SessionError::Timeout(..) => {
                    last_error = Some(error);
                    continue;
                }
                other => return Err(other),
            }
        }
        Err(last_error.unwrap_or(SessionError::NoFreeDisplay))
    }

    fn launch(
        config: &SessionConfig,
        xvfb_bin: &Path,
        xauth_bin: &Path,
        display: u32,
        cookie: [u8; 16],
        dir: PathBuf,
    ) -> Result<Self, SessionError> {
        let xauthority = dir.join("Xauthority");
        let cookie_hex = hex_encode(&cookie);

        // xauth expects the file to exist or creates it itself; creating it
        // with 0600 first removes any umask-dependent window.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&xauthority)?;

        let output = Command::new(xauth_bin)
            .env_clear()
            .env("PATH", MIN_PATH)
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir.join("tmp"))
            .args(["-q", "-f"])
            .arg(&xauthority)
            .arg("add")
            .arg(format!(":{display}"))
            .args(["MIT-MAGIC-COOKIE-1", &cookie_hex])
            .output()
            .map_err(|error| {
                SessionError::Auth(format!("could not run {}: {error}", xauth_bin.display()))
            })?;
        if !output.status.success() {
            return Err(SessionError::Auth(format!(
                "xauth exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let auth_meta = fs::metadata(&xauthority)?;
        if auth_meta.len() == 0 {
            return Err(SessionError::Auth(
                "xauth produced an empty Xauthority file".into(),
            ));
        }
        fs::set_permissions(&xauthority, fs::Permissions::from_mode(0o600))?;

        let xvfb_log = dir.join("xvfb.log");
        let log_stdout = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&xvfb_log)?;
        let log_stderr = log_stdout.try_clone()?;

        let socket_path = display_socket_path(display);
        let mut command = Command::new(xvfb_bin);
        command
            .env_clear()
            .env("PATH", MIN_PATH)
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir.join("tmp"))
            .arg(format!(":{display}"))
            .args([
                "-screen",
                "0",
                &format!("{}x{}x{}", config.width, config.height, config.depth),
            ])
            .args(["-nolisten", "tcp"])
            .arg("-auth")
            .arg(&xauthority)
            .arg("-noreset")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_stdout))
            .stderr(Stdio::from(log_stderr));
        // Restrict anything Xvfb itself creates.
        unsafe {
            command.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        command.process_group(0);

        let mut child = command.spawn().map_err(|error| {
            SessionError::XvfbStart(format!("could not spawn {}: {error}", xvfb_bin.display()))
        })?;
        let xvfb_pid = child.id();

        let deadline = Instant::now() + config.startup_timeout;
        loop {
            if let Some(status) = child.try_wait()? {
                let log = read_log(&xvfb_log);
                return Err(SessionError::XvfbStart(format!(
                    "Xvfb exited before becoming ready ({status}): {log}"
                )));
            }
            if socket_path.exists() {
                break;
            }
            if Instant::now() >= deadline {
                signal_owned(xvfb_pid, libc::SIGKILL);
                let _ = child.kill();
                let _ = child.wait();
                let log = read_log(&xvfb_log);
                return Err(SessionError::Timeout(config.startup_timeout, log));
            }
            thread::sleep(Duration::from_millis(5));
        }

        let endpoint = DisplayEndpoint::for_display(display, cookie);
        Ok(Self {
            display,
            cookie,
            endpoint,
            dir,
            xauthority,
            xvfb: Some(child),
            xvfb_pid,
            xvfb_log,
            children: Vec::new(),
            stopped: false,
            last_report: None,
        })
    }

    pub fn display_number(&self) -> u32 {
        self.display
    }

    pub fn endpoint(&self) -> &DisplayEndpoint {
        &self.endpoint
    }

    pub fn auth_cookie(&self) -> [u8; 16] {
        self.cookie
    }

    pub fn session_dir(&self) -> &Path {
        &self.dir
    }

    pub fn auth_file(&self) -> &Path {
        &self.xauthority
    }

    pub fn xvfb_pid(&self) -> u32 {
        self.xvfb_pid
    }

    pub fn xvfb_log_path(&self) -> &Path {
        &self.xvfb_log
    }

    /// Build a command with the sanitized session environment.
    ///
    /// Only PATH, DISPLAY, XAUTHORITY, HOME, TMPDIR, XDG_* and LANG are set.
    /// In particular the human WAYLAND_DISPLAY, DBUS_SESSION_BUS_ADDRESS and
    /// any other inherited secret-bearing variables are absent.
    pub fn sanitized_command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", MIN_PATH)
            .env("DISPLAY", format!(":{}", self.display))
            .env("XAUTHORITY", &self.xauthority)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", self.dir.join("run"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("XDG_DATA_HOME", self.dir.join("data"))
            .env("LANG", "C.UTF-8")
            .process_group(0);
        command
    }

    /// Start a process owned by this session and return its PID.
    pub fn spawn(&mut self, program: &Path, args: &[&str]) -> Result<u32, SessionError> {
        if self.stopped {
            return Err(SessionError::Stopped);
        }
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut command = self.sanitized_command(program);
        command.args(os_args);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let child = command.spawn().map_err(|error| {
            SessionError::Io(io::Error::new(
                error.kind(),
                format!("could not spawn {}: {error}", program.display()),
            ))
        })?;
        let pid = child.id();
        self.children.push(ManagedChild { child, pid });
        Ok(pid)
    }

    /// Test hook: kill Xvfb abruptly without cleanup, simulating loss of the
    /// private session.  The next operation on an adapter connection must fail
    /// and nothing may reconnect to another display.
    pub fn simulate_server_loss(&mut self) -> Result<(), SessionError> {
        let pid = self.xvfb_pid;
        let rc = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        if rc != 0 {
            return Err(SessionError::Io(io::Error::last_os_error()));
        }
        Ok(())
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Terminate every owned process, remove auth/display artifacts and the
    /// private directory.  Idempotent.
    pub fn stop(&mut self) -> CleanupReport {
        if self.stopped {
            return self.last_report.clone().unwrap_or_else(|| CleanupReport {
                display: self.display,
                processes_terminated: Vec::new(),
                processes_already_exited: Vec::new(),
                leftover_pids: Vec::new(),
                display_artifacts_removed: Vec::new(),
                auth_file_removed: !self.xauthority.exists(),
                session_dir_removed: !self.dir.exists(),
            });
        }
        self.stopped = true;

        let mut report = CleanupReport {
            display: self.display,
            processes_terminated: Vec::new(),
            processes_already_exited: Vec::new(),
            leftover_pids: Vec::new(),
            display_artifacts_removed: Vec::new(),
            auth_file_removed: false,
            session_dir_removed: false,
        };

        // Children first (witness applications), then the server.
        for managed in self.children.drain(..) {
            stop_process(
                managed.child,
                managed.pid,
                Duration::from_millis(500),
                &mut report,
            );
        }
        if let Some(child) = self.xvfb.take() {
            stop_process(child, self.xvfb_pid, Duration::from_secs(2), &mut report);
        }

        cleanup_display_artifacts(self.display, self.xvfb_pid, &mut report);

        if self.dir.exists() {
            let _ = fs::remove_dir_all(&self.dir);
        }
        report.auth_file_removed = !self.xauthority.exists();
        report.session_dir_removed = !self.dir.exists();

        self.last_report = Some(report.clone());
        report
    }
}

impl Drop for XvfbSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn resolve_tool(
    configured: Option<PathBuf>,
    env_key: &str,
    name: &str,
) -> Result<PathBuf, SessionError> {
    if let Some(path) = configured {
        if is_executable_file(&path) {
            return Ok(path);
        }
        return Err(SessionError::ToolNotFound(format!(
            "{env_key}/config points to non-executable {}",
            path.display()
        )));
    }
    if let Some(value) = env::var_os(env_key) {
        let path = PathBuf::from(value);
        if is_executable_file(&path) {
            return Ok(path);
        }
        return Err(SessionError::ToolNotFound(format!(
            "{env_key} points to non-executable {}",
            path.display()
        )));
    }
    find_in_path(name).ok_or_else(|| {
        SessionError::ToolNotFound(format!("{name} not found (install it or set {env_key})"))
    })
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

fn parse_display_number(value: &str) -> Option<u32> {
    let (_, after_colon) = value.rsplit_once(':')?;
    let number = after_colon.split('.').next()?;
    number.parse().ok()
}

fn ensure_x11_socket_dir() {
    let base = Path::new("/tmp/.X11-unix");
    if !base.exists() {
        let _ = DirBuilder::new().mode(0o1777).create(base);
        let _ = fs::set_permissions(base, fs::Permissions::from_mode(0o1777));
    }
}

fn display_socket_path(display: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X11-unix/X{display}"))
}

fn display_lock_path(display: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X{display}-lock"))
}

fn allocate_display(human_display: Option<u32>) -> Result<(u32, [u8; 16]), SessionError> {
    for _ in 0..64 {
        let bytes = random_bytes(4)?;
        let value = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let candidate = DISPLAY_RANGE_START + (value % DISPLAY_RANGE_SIZE);
        if candidate == 0 || Some(candidate) == human_display {
            continue;
        }
        if display_socket_path(candidate).exists() || display_lock_path(candidate).exists() {
            continue;
        }
        let cookie_bytes = random_bytes(16)?;
        let mut cookie = [0u8; 16];
        cookie.copy_from_slice(&cookie_bytes);
        return Ok((candidate, cookie));
    }
    Err(SessionError::NoFreeDisplay)
}

fn create_session_dir() -> Result<PathBuf, SessionError> {
    let base = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(env::temp_dir);

    for _ in 0..16 {
        let suffix = random_hex(8)?;
        let dir = base.join(format!("control-maestro-session-{suffix}"));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                for sub in ["home", "tmp", "run", "config", "cache", "data"] {
                    if let Err(error) = DirBuilder::new().mode(0o700).create(dir.join(sub)) {
                        let _ = fs::remove_dir_all(&dir);
                        return Err(SessionError::Io(error));
                    }
                }
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
                return Ok(dir);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(SessionError::Io(error)),
        }
    }
    Err(SessionError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique private session directory",
    )))
}

fn read_log(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                "(empty log)".to_string()
            } else {
                trimmed.chars().take(2000).collect()
            }
        }
        Err(error) => format!("(could not read log: {error})"),
    }
}

fn signal_owned(pid: u32, signal: i32) {
    let pid = pid as i32;
    unsafe {
        // Negative PID targets the process group created by process_group(0),
        // so descendants of an owned child are terminated too.
        libc::kill(-pid, signal);
        libc::kill(pid, signal);
    }
}

fn process_exists(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0
}

fn stop_process(mut child: Child, pid: u32, grace: Duration, report: &mut CleanupReport) {
    match child.try_wait() {
        Ok(Some(_)) => {
            report.processes_already_exited.push(pid);
            if process_exists(pid) {
                report.leftover_pids.push(pid);
            }
            return;
        }
        Ok(None) => {}
        Err(_) => {}
    }

    signal_owned(pid, libc::SIGTERM);
    let deadline = Instant::now() + grace;
    let mut exited = false;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => {
                exited = true;
                break;
            }
            _ => thread::sleep(Duration::from_millis(10)),
        }
    }
    if !exited {
        signal_owned(pid, libc::SIGKILL);
        let _ = child.wait();
    }
    if process_exists(pid) {
        report.leftover_pids.push(pid);
    } else if exited {
        report.processes_terminated.push(pid);
    } else {
        // Reaped after SIGKILL.
        report.processes_terminated.push(pid);
    }
}

fn cleanup_display_artifacts(display: u32, xvfb_pid: u32, report: &mut CleanupReport) {
    let lock = display_lock_path(display);
    let socket = display_socket_path(display);

    let lock_pid = fs::read_to_string(&lock)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    if lock_pid == Some(xvfb_pid) {
        if fs::remove_file(&lock).is_ok() {
            report
                .display_artifacts_removed
                .push(lock.display().to_string());
        }
        if socket.exists() && fs::remove_file(&socket).is_ok() {
            report
                .display_artifacts_removed
                .push(socket.display().to_string());
        }
    }
}
