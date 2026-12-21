//! Test/demo harness: private Xvfb session + controlled witness + explicit
//! adapter connection.

use crate::witness;
use agent_core::{random_hex, DisplayEndpoint, TargetId};
use desktop_linux::{
    ClickReceipt, DesktopError, ExplicitConnection, InputReceipt, PointerReceipt,
    WitnessObservation,
};
use session::{CleanupReport, SessionConfig, SessionError, XvfbSession};
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Desktop(#[from] DesktopError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("timed out starting rig: {0}")]
    StartupTimeout(String),
}

/// A private session with one verified witness target.
pub struct Rig {
    pub session: XvfbSession,
    pub conn: ExplicitConnection,
    pub target: TargetId,
    pub witness_pid: u32,
    pub token: String,
}

impl Rig {
    /// Start a fresh private session, launch the witness binary with a random
    /// token and connect explicitly with the session cookie.
    pub fn start(witness_bin: &Path, config: &SessionConfig) -> Result<Self, HarnessError> {
        let mut session = XvfbSession::start(config)?;
        let token = random_hex(16)?;
        let witness_pid = session.spawn(witness_bin, &["--token", &token])?;
        let timeout = config.startup_timeout;
        let deadline = Instant::now() + timeout;
        let mut last_error: String;

        loop {
            match ExplicitConnection::connect_explicit(session.endpoint()) {
                Ok(conn) => match conn.find_target_by_token(&token) {
                    Ok(target) => match conn.observe_witness(&target) {
                        Ok(_) => {
                            return Ok(Self {
                                session,
                                conn,
                                target,
                                witness_pid,
                                token,
                            });
                        }
                        Err(error) => {
                            last_error = error.to_string();
                            if is_fatal_startup_error(&error) {
                                return Err(HarnessError::Desktop(error));
                            }
                        }
                    },
                    Err(error) => {
                        last_error = error.to_string();
                        if is_fatal_startup_error(&error) {
                            return Err(HarnessError::Desktop(error));
                        }
                    }
                },
                Err(error) => {
                    last_error = error.to_string();
                    if matches!(
                        error,
                        DesktopError::UnsafeEndpoint(_)
                            | DesktopError::XtestUnavailable(_)
                            | DesktopError::UnsupportedCharacter(_)
                    ) {
                        return Err(HarnessError::Desktop(error));
                    }
                }
            }

            if Instant::now() >= deadline {
                return Err(HarnessError::StartupTimeout(format!(
                    "no verified witness after {timeout:?}: {last_error}"
                )));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn endpoint(&self) -> &DisplayEndpoint {
        self.session.endpoint()
    }

    pub fn observe(&self) -> Result<WitnessObservation, DesktopError> {
        self.conn.observe_witness(&self.target)
    }

    pub fn move_pointer(&mut self, rel_x: u16, rel_y: u16) -> Result<PointerReceipt, DesktopError> {
        self.conn.move_pointer(&self.target, rel_x, rel_y)
    }

    pub fn type_text(&mut self, text: &str) -> Result<InputReceipt, DesktopError> {
        self.conn.type_text(&self.target, text)
    }

    pub fn click(&mut self, button: u8) -> Result<ClickReceipt, DesktopError> {
        self.conn.click(&self.target, button)
    }

    /// Drop the adapter connection first, then stop every owned process and
    /// remove temporary auth/session files.
    pub fn stop(self) -> CleanupReport {
        let Rig {
            mut session, conn, ..
        } = self;
        drop(conn);
        session.stop()
    }
}

fn is_fatal_startup_error(error: &DesktopError) -> bool {
    matches!(
        error,
        DesktopError::SessionLost(_)
            | DesktopError::UnsafeEndpoint(_)
            | DesktopError::XtestUnavailable(_)
            | DesktopError::UnsupportedCharacter(_)
    )
}

/// Default witness identity helpers used by tests/demo, kept here so witness
/// config defaults have a single source of truth.
pub fn default_witness_config(token: &str) -> witness::WitnessConfig {
    witness::WitnessConfig {
        token: token.to_string(),
        ..Default::default()
    }
}
