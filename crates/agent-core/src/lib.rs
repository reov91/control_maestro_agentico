//! Shared contracts that do not depend on any graphical toolkit.
//!
//! Stage 0 only needs atom names, target identity and the endpoint of a
//! private display.  The state machine, policy engine and byte budgets from
//! the wider plan are deliberately left for later stages.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Window properties used by the control-maestro witness application.
///
/// The witness exposes its state through X11 properties so that an observer
/// connected to the same private display can read it without screenshots,
/// OCR or any shared clipboard.
pub mod atoms {
    pub const TOKEN: &str = "_CONTROL_MAESTRO_TOKEN";
    pub const TEXT: &str = "_CONTROL_MAESTRO_TEXT";
    pub const PID: &str = "_CONTROL_MAESTRO_PID";
    pub const REV: &str = "_CONTROL_MAESTRO_REV";
    pub const CLICKS: &str = "_CONTROL_MAESTRO_CLICKS";
}

/// Identity of a target inside a private session.
///
/// `generation` is a random token created for this witness instance.  It acts
/// as the generation/identity that prevents recycled window IDs from being
/// accepted as the original destination.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TargetId {
    pub display: u32,
    pub window: u32,
    pub pid: u32,
    pub generation: String,
}

/// Everything needed to connect to a private X server *explicitly*.
///
/// The adapter never resolves `$DISPLAY` or `$XAUTHORITY`: the caller hands it
/// this endpoint, the adapter opens exactly that Unix socket and presents
/// exactly this cookie.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayEndpoint {
    pub display: u32,
    pub socket_path: PathBuf,
    pub cookie: [u8; 16],
}

impl DisplayEndpoint {
    pub fn for_display(display: u32, cookie: [u8; 16]) -> Self {
        Self {
            display,
            socket_path: PathBuf::from(format!("/tmp/.X11-unix/X{display}")),
            cookie,
        }
    }

    /// Refuse display 0 (the conventional human default) and any socket path
    /// that is not the standard path for the declared display number.
    pub fn is_safe_private_endpoint(&self) -> bool {
        let expected = format!("/tmp/.X11-unix/X{}", self.display);
        self.display != 0 && self.socket_path.as_path() == Path::new(&expected)
    }
}

/// Fill a buffer with bytes from the kernel CSPRNG.
pub fn random_bytes(len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let mut source = File::open("/dev/urandom")?;
    source.read_exact(&mut buf)?;
    Ok(buf)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Random lowercase hex string.  Used for auth cookies and witness tokens.
pub fn random_hex(bytes: usize) -> io::Result<String> {
    Ok(hex_encode(&random_bytes(bytes)?))
}
