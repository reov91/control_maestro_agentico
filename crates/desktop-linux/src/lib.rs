//! Explicit X11 connection, target verification and XTEST input for stage 0.
//!
//! # Security properties
//! * [`ExplicitConnection::connect_explicit`] never reads `$DISPLAY` or
//!   `$XAUTHORITY`.  It opens the exact Unix socket from the supplied
//!   [`DisplayEndpoint`] and authenticates with the supplied cookie.
//! * Every input method calls [`ExplicitConnection::verify_target`] before
//!   sending events and refuses display 0 / mismatched endpoints.
//! * A lost connection is reported as [`DesktopError::SessionLost`].  This
//!   type has no reconnection path.
//! * Input is injected with XTEST only in the connected server.  There are no
//!   clipboard, accessibility or real-desktop fallbacks.

use agent_core::{atoms, DisplayEndpoint, TargetId};
use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ConnectionExt as _, ImageFormat, MapState, Window, BUTTON_PRESS_EVENT,
    BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;

const DEFAULT_EVIDENCE_TIMEOUT: Duration = Duration::from_secs(2);
const EVIDENCE_POLL_INTERVAL: Duration = Duration::from_millis(2);
const MAX_PROPERTY_LONGS: u32 = 16 * 1024;

#[derive(Debug, Error)]
pub enum DesktopError {
    #[error("refusing unsafe or default display endpoint: {0}")]
    UnsafeEndpoint(String),
    #[error("could not connect explicitly to private display: {0}")]
    ConnectFailed(String),
    #[error("XTEST extension is unavailable: {0}")]
    XtestUnavailable(String),
    #[error("keyboard mapping unavailable: {0}")]
    Keymap(String),
    #[error("connection to private session lost: {0}")]
    SessionLost(String),
    #[error("X11 protocol error: {0}")]
    Protocol(String),
    #[error("target identity mismatch: {0}")]
    TargetMismatch(String),
    #[error("target is no longer available: {0}")]
    TargetGone(String),
    #[error("target is not viewable: {0}")]
    TargetNotViewable(String),
    #[error("coordinate outside target or screen: {0}")]
    CoordinateOutOfBounds(String),
    #[error("unsupported character for stage 0 input: {0:?}")]
    UnsupportedCharacter(char),
    #[error("invalid mouse button: {0}")]
    InvalidButton(u8),
    #[error("postcondition verification failed: expected {expected}, observed {observed}")]
    VerificationFailed { expected: String, observed: String },
    #[error(
        "timed out after {waited:?} waiting for witness evidence: expected {expected:?}, observed {observed:?}"
    )]
    EvidenceTimeout {
        expected: String,
        observed: String,
        waited: Duration,
    },
}

impl From<ConnectionError> for DesktopError {
    fn from(error: ConnectionError) -> Self {
        DesktopError::SessionLost(error.to_string())
    }
}

impl From<ReplyError> for DesktopError {
    fn from(error: ReplyError) -> Self {
        match error {
            ReplyError::ConnectionError(inner) => DesktopError::SessionLost(inner.to_string()),
            ReplyError::X11Error(inner) => DesktopError::Protocol(format!("{inner:?}")),
        }
    }
}

impl From<ConnectError> for DesktopError {
    fn from(error: ConnectError) -> Self {
        DesktopError::ConnectFailed(error.to_string())
    }
}

fn target_error(error: DesktopError, target: &TargetId) -> DesktopError {
    match error {
        DesktopError::Protocol(message) => {
            DesktopError::TargetGone(format!("window {}: {message}", target.window))
        }
        other => other,
    }
}

/// Geometry of the witness window in root coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

/// Everything observed about a verified witness target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WitnessObservation {
    pub target: TargetId,
    pub text: String,
    pub rev: u32,
    pub clicks: u32,
    pub pointer: (i16, i16),
    pub focus: u32,
    pub geometry: Geometry,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerReceipt {
    pub target: TargetId,
    pub pointer: (i16, i16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputReceipt {
    pub target: TargetId,
    pub base_rev: u32,
    pub rev: u32,
    pub sent: String,
    pub observed_text: String,
    pub pointer: (i16, i16),
    pub focus: u32,
    pub clicks: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClickReceipt {
    pub target: TargetId,
    pub base_rev: u32,
    pub rev: u32,
    pub clicks: u32,
    pub pointer: (i16, i16),
    pub focus: u32,
}

struct Atoms {
    token: Atom,
    text: Atom,
    pid: Atom,
    rev: Atom,
    clicks: Atom,
}

struct RawProperty {
    format: u8,
    value: Vec<u8>,
}

#[derive(Clone, Debug)]
struct KeyboardMap {
    map: HashMap<char, (u8, bool)>,
    shift_keycode: u8,
}

impl KeyboardMap {
    fn load(conn: &RustConnection) -> Result<Self, DesktopError> {
        let setup = conn.setup();
        let min_keycode = setup.min_keycode;
        let max_keycode = setup.max_keycode;
        let count = max_keycode.saturating_sub(min_keycode).saturating_add(1);
        if count == 0 {
            return Err(DesktopError::Keymap(
                "server reported no keycodes".to_string(),
            ));
        }
        let reply = conn.get_keyboard_mapping(min_keycode, count)?.reply()?;
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return Err(DesktopError::Keymap(
                "keysyms_per_keycode is zero".to_string(),
            ));
        }

        let mut map = HashMap::new();
        let mut shift_keycode = None;
        for index in 0..count as usize {
            let keycode = (min_keycode as usize + index) as u8;
            let base = index * per;
            if base + per > reply.keysyms.len() {
                break;
            }
            let syms = &reply.keysyms[base..base + per];
            if syms.contains(&0xffe1) {
                shift_keycode = Some(keycode);
            }
            // Column 0 is level 1, column 1 is level 2 (shift) of group 1.
            for (column, &sym) in syms.iter().take(2).enumerate() {
                if let Some(ch) = keysym_to_char(sym) {
                    map.entry(ch).or_insert((keycode, column == 1));
                }
            }
        }
        let shift_keycode = shift_keycode.ok_or_else(|| {
            DesktopError::Keymap("Shift_L keysym (0xffe1) not found in keymap".to_string())
        })?;
        Ok(Self { map, shift_keycode })
    }

    fn resolve(&self, ch: char) -> Result<(u8, bool), DesktopError> {
        if !ch.is_ascii() {
            return Err(DesktopError::UnsupportedCharacter(ch));
        }
        self.map
            .get(&ch)
            .copied()
            .ok_or(DesktopError::UnsupportedCharacter(ch))
    }
}

fn keysym_to_char(keysym: u32) -> Option<char> {
    match keysym {
        0x20..=0x7e => char::from_u32(keysym),
        0x0100_0000..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
        _ => None,
    }
}

/// An explicit, verified connection to one private X server.
pub struct ExplicitConnection {
    conn: RustConnection,
    screen: xproto::Screen,
    root: Window,
    endpoint: DisplayEndpoint,
    atoms: Atoms,
    keyboard: KeyboardMap,
    evidence_timeout: Duration,
}

impl ExplicitConnection {
    /// Connect using only the supplied endpoint and cookie for a private
    /// session.  Display 0 is refused so a missing endpoint can never target
    /// the human default display.
    pub fn connect_explicit(endpoint: &DisplayEndpoint) -> Result<Self, DesktopError> {
        Self::connect_inner(endpoint, false)
    }

    /// Connect using an explicitly configured shared display.  Display 0 is
    /// allowed only here because the user explicitly supplied the endpoint
    /// and consent for a shared task; the socket path must still be the
    /// canonical path for the declared display number.
    pub fn connect_explicit_shared(endpoint: &DisplayEndpoint) -> Result<Self, DesktopError> {
        Self::connect_inner(endpoint, true)
    }

    fn connect_inner(
        endpoint: &DisplayEndpoint,
        allow_display_zero: bool,
    ) -> Result<Self, DesktopError> {
        let canonical = endpoint.socket_path
            == std::path::Path::new(&format!("/tmp/.X11-unix/X{}", endpoint.display));
        if !canonical || (!allow_display_zero && endpoint.display == 0) {
            return Err(DesktopError::UnsafeEndpoint(format!(
                "display {:?}, socket {:?}",
                endpoint.display, endpoint.socket_path
            )));
        }

        let stream = UnixStream::connect(&endpoint.socket_path).map_err(|error| {
            DesktopError::ConnectFailed(format!("{}: {error}", endpoint.socket_path.display()))
        })?;
        let (stream, _peer) = DefaultStream::from_unix_stream(stream)
            .map_err(|error| DesktopError::ConnectFailed(format!("stream setup: {error}")))?;
        let conn = RustConnection::connect_to_stream_with_auth_info(
            stream,
            0,
            b"MIT-MAGIC-COOKIE-1".to_vec(),
            endpoint.cookie.to_vec(),
        )
        .map_err(|error| DesktopError::ConnectFailed(error.to_string()))?;

        let screen = conn
            .setup()
            .roots
            .first()
            .cloned()
            .ok_or_else(|| DesktopError::ConnectFailed("screen 0 missing".to_string()))?;
        let root = screen.root;

        let extension = conn.query_extension(b"XTEST")?.reply()?;
        if !extension.present {
            return Err(DesktopError::XtestUnavailable(
                "query_extension(XTEST).present is false".to_string(),
            ));
        }
        let version = xtest::get_version(&conn, 2, 2)?.reply()?;

        let atoms = Atoms {
            token: intern_atom(&conn, atoms::TOKEN)?,
            text: intern_atom(&conn, atoms::TEXT)?,
            pid: intern_atom(&conn, atoms::PID)?,
            rev: intern_atom(&conn, atoms::REV)?,
            clicks: intern_atom(&conn, atoms::CLICKS)?,
        };
        let keyboard = KeyboardMap::load(&conn)?;

        let _ = version;
        Ok(Self {
            conn,
            screen,
            root,
            endpoint: endpoint.clone(),
            atoms,
            keyboard,
            evidence_timeout: DEFAULT_EVIDENCE_TIMEOUT,
        })
    }

    pub fn endpoint(&self) -> &DisplayEndpoint {
        &self.endpoint
    }

    pub fn root_window(&self) -> Window {
        self.root
    }

    pub fn set_evidence_timeout(&mut self, timeout: Duration) {
        self.evidence_timeout = timeout;
    }

    pub fn pointer_position(&self) -> Result<(i16, i16), DesktopError> {
        let reply = self.conn.query_pointer(self.root)?.reply()?;
        Ok((reply.root_x, reply.root_y))
    }

    pub fn focus_window(&self) -> Result<u32, DesktopError> {
        Ok(self.conn.get_input_focus()?.reply()?.focus)
    }

    /// Check that the target still belongs to this session, is viewable and
    /// carries the expected random token and PID.  Must be called before any
    /// input is sent.
    pub fn verify_target(&self, target: &TargetId) -> Result<Geometry, DesktopError> {
        if target.display != self.endpoint.display {
            return Err(DesktopError::TargetMismatch(format!(
                "target display {} != connected display {}",
                target.display, self.endpoint.display
            )));
        }
        if target.window == 0 || target.window == self.root {
            return Err(DesktopError::TargetMismatch(
                "target window is not a witness window".to_string(),
            ));
        }

        let attributes = self
            .conn
            .get_window_attributes(target.window)?
            .reply()
            .map_err(|error| target_error(error.into(), target))?;
        if attributes.map_state != MapState::VIEWABLE {
            return Err(DesktopError::TargetNotViewable(format!(
                "window {} map_state {:?}",
                target.window, attributes.map_state
            )));
        }

        let token = self
            .read_property(target.window, self.atoms.token)
            .map_err(|error| target_error(error, target))?;
        let token = token.ok_or_else(|| {
            DesktopError::TargetMismatch(format!("window {} has no identity token", target.window))
        })?;
        if token.format != 8 || token.value != target.generation.as_bytes() {
            return Err(DesktopError::TargetMismatch(format!(
                "window {} token does not match expected generation",
                target.window
            )));
        }

        let pid = self
            .read_u32_property(target.window, self.atoms.pid)
            .map_err(|error| target_error(error, target))?;
        if pid != Some(target.pid) {
            return Err(DesktopError::TargetMismatch(format!(
                "window {} pid {:?} != expected {}",
                target.window, pid, target.pid
            )));
        }

        let geometry = self
            .conn
            .get_geometry(target.window)?
            .reply()
            .map_err(|error| target_error(error.into(), target))?;
        if geometry.width == 0 || geometry.height == 0 {
            return Err(DesktopError::TargetNotViewable(format!(
                "window {} has empty geometry",
                target.window
            )));
        }
        Ok(Geometry {
            x: geometry.x,
            y: geometry.y,
            width: geometry.width,
            height: geometry.height,
        })
    }

    /// Find the witness window carrying exactly `token` as its identity.
    pub fn find_target_by_token(&self, token: &str) -> Result<TargetId, DesktopError> {
        let tree = self.conn.query_tree(self.root)?.reply()?;
        for child in tree.children {
            let Some(raw) = self
                .read_property(child, self.atoms.token)
                .map_err(|error| {
                    DesktopError::Protocol(format!("reading token of {child}: {error}"))
                })?
            else {
                continue;
            };
            if raw.format != 8 || raw.value != token.as_bytes() {
                continue;
            }
            let pid = self
                .read_u32_property(child, self.atoms.pid)?
                .ok_or_else(|| {
                    DesktopError::TargetMismatch(format!(
                        "witness window {child} has token but no pid property"
                    ))
                })?;
            return Ok(TargetId {
                display: self.endpoint.display,
                window: child,
                pid,
                generation: token.to_string(),
            });
        }
        Err(DesktopError::TargetGone(
            "no witness window with the requested token".to_string(),
        ))
    }

    pub fn observe_witness(&self, target: &TargetId) -> Result<WitnessObservation, DesktopError> {
        let geometry = self.verify_target(target)?;
        let text = self
            .read_string_property(target.window, self.atoms.text)
            .map_err(|error| target_error(error, target))?
            .ok_or_else(|| {
                DesktopError::TargetMismatch(format!(
                    "window {} has no text property",
                    target.window
                ))
            })?;
        let rev = self
            .read_u32_property(target.window, self.atoms.rev)
            .map_err(|error| target_error(error, target))?
            .ok_or_else(|| {
                DesktopError::TargetMismatch(format!(
                    "window {} has no revision property",
                    target.window
                ))
            })?;
        let clicks = self
            .read_u32_property(target.window, self.atoms.clicks)
            .map_err(|error| target_error(error, target))?
            .unwrap_or(0);
        let pointer = self.pointer_position()?;
        let focus = self.focus_window()?;

        Ok(WitnessObservation {
            target: target.clone(),
            text,
            rev,
            clicks,
            pointer,
            focus,
            geometry,
        })
    }

    /// Capture the verified target window as a 24-bit BMP (bottom-up rows)
    /// with a red crosshair drawn at the server's current pointer position
    /// when it lies inside the window.  Used by the local read-only viewer and
    /// by the human-handoff operator page; never sends input.
    pub fn capture_target_bmp(&self, target: &TargetId) -> Result<Vec<u8>, DesktopError> {
        let geometry = self.verify_target(target)?;
        let width = usize::from(geometry.width);
        let height = usize::from(geometry.height);
        if width == 0 || height == 0 {
            return Err(DesktopError::TargetNotViewable(
                "target has zero capture area".to_string(),
            ));
        }
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                target.window,
                0,
                0,
                geometry.width,
                geometry.height,
                !0,
            )?
            .reply()?;
        let format = self
            .conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|format| format.depth == reply.depth)
            .ok_or_else(|| {
                DesktopError::Protocol(format!(
                    "server has no pixmap format for depth {}",
                    reply.depth
                ))
            })?;
        let bytes_per_pixel = usize::from(format.bits_per_pixel) / 8;
        if bytes_per_pixel < 3 {
            return Err(DesktopError::Protocol(format!(
                "unsupported {} bpp for capture",
                format.bits_per_pixel
            )));
        }
        let pad_bits = usize::from(format.scanline_pad);
        if pad_bits == 0 || pad_bits % 8 != 0 {
            return Err(DesktopError::Protocol(format!(
                "unsupported scanline pad {pad_bits}"
            )));
        }
        let pad_bytes = pad_bits / 8;
        let row_bytes = width * bytes_per_pixel;
        let stride = row_bytes.div_ceil(pad_bytes) * pad_bytes;
        if reply.data.len() < stride * height {
            return Err(DesktopError::Protocol(format!(
                "capture returned {} bytes, expected at least {}",
                reply.data.len(),
                stride * height
            )));
        }

        // Top-down BGR buffer (BMP stores B, G, R per pixel).
        let mut pixels = vec![0u8; width * height * 3];
        for y in 0..height {
            let source_row = &reply.data[y * stride..y * stride + row_bytes];
            let destination_row = &mut pixels[y * width * 3..(y + 1) * width * 3];
            for x in 0..width {
                let source = &source_row[x * bytes_per_pixel..x * bytes_per_pixel + 3];
                let destination = &mut destination_row[x * 3..x * 3 + 3];
                destination.copy_from_slice(source);
            }
        }

        // Draw a simple red crosshair at the logical pointer position.
        if let Ok(pointer) = self.pointer_position() {
            let pointer_x = i32::from(pointer.0) - i32::from(geometry.x);
            let pointer_y = i32::from(pointer.1) - i32::from(geometry.y);
            if pointer_x >= 0
                && pointer_y >= 0
                && pointer_x < width as i32
                && pointer_y < height as i32
            {
                let mut paint = |x: i32, y: i32| {
                    if x >= 0 && y >= 0 && x < width as i32 && y < height as i32 {
                        let offset = (y as usize * width + x as usize) * 3;
                        pixels[offset] = 0;
                        pixels[offset + 1] = 0;
                        pixels[offset + 2] = 255;
                    }
                };
                for delta in -7..=7 {
                    paint(pointer_x + delta, pointer_y);
                    paint(pointer_x, pointer_y + delta);
                }
                for delta in -2..=2 {
                    paint(pointer_x + delta, pointer_y + delta);
                    paint(pointer_x + delta, pointer_y - delta);
                }
            }
        }

        let row_size = (width * 3).div_ceil(4) * 4;
        let image_size = row_size * height;
        let file_size = 54 + image_size;
        let mut bmp = Vec::with_capacity(file_size);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(file_size as u32).to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&(width as i32).to_le_bytes());
        bmp.extend_from_slice(&(height as i32).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&(image_size as u32).to_le_bytes());
        bmp.extend_from_slice(&2835i32.to_le_bytes());
        bmp.extend_from_slice(&2835i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        let mut row = vec![0u8; row_size];
        for source_y in (0..height).rev() {
            let source = &pixels[source_y * width * 3..(source_y + 1) * width * 3];
            row[..width * 3].copy_from_slice(source);
            for padding in &mut row[width * 3..] {
                *padding = 0;
            }
            bmp.extend_from_slice(&row);
        }
        Ok(bmp)
    }

    /// Move the pointer to a window-relative position inside the verified
    /// target and confirm the server's resulting pointer coordinates.
    pub fn move_pointer(
        &mut self,
        target: &TargetId,
        rel_x: u16,
        rel_y: u16,
    ) -> Result<PointerReceipt, DesktopError> {
        let geometry = self.verify_target(target)?;
        if rel_x >= geometry.width || rel_y >= geometry.height {
            return Err(DesktopError::CoordinateOutOfBounds(format!(
                "relative ({rel_x},{rel_y}) outside target {}x{}",
                geometry.width, geometry.height
            )));
        }
        let root_x = geometry.x as i32 + rel_x as i32;
        let root_y = geometry.y as i32 + rel_y as i32;
        let max_x = self.screen.width_in_pixels as i32;
        let max_y = self.screen.height_in_pixels as i32;
        if root_x < 0 || root_y < 0 || root_x >= max_x || root_y >= max_y {
            return Err(DesktopError::CoordinateOutOfBounds(format!(
                "root ({root_x},{root_y}) outside screen {max_x}x{max_y}"
            )));
        }
        let root_x = root_x as i16;
        let root_y = root_y as i16;

        let _ = xtest::fake_input(
            &self.conn,
            MOTION_NOTIFY_EVENT,
            0,
            0,
            self.root,
            root_x,
            root_y,
            0,
        )?;
        self.conn.sync()?;

        let actual = self.pointer_position()?;
        if actual != (root_x, root_y) {
            return Err(DesktopError::VerificationFailed {
                expected: format!("pointer ({root_x},{root_y})"),
                observed: format!("pointer ({},{})", actual.0, actual.1),
            });
        }
        Ok(PointerReceipt {
            target: target.clone(),
            pointer: actual,
        })
    }

    /// Click a mouse button while the pointer is inside the verified target.
    pub fn click(&mut self, target: &TargetId, button: u8) -> Result<ClickReceipt, DesktopError> {
        if !(1..=5).contains(&button) {
            return Err(DesktopError::InvalidButton(button));
        }
        let base = self.observe_witness(target)?;
        let geometry = self.verify_target(target)?;
        let pointer = self.pointer_position()?;
        if !point_inside(pointer, geometry) {
            return Err(DesktopError::CoordinateOutOfBounds(format!(
                "pointer ({},{}) is not inside target window {}",
                pointer.0, pointer.1, target.window
            )));
        }

        let _ = xtest::fake_input(
            &self.conn,
            BUTTON_PRESS_EVENT,
            button,
            0,
            self.root,
            pointer.0,
            pointer.1,
            0,
        )?;
        let _ = xtest::fake_input(
            &self.conn,
            BUTTON_RELEASE_EVENT,
            button,
            0,
            self.root,
            pointer.0,
            pointer.1,
            0,
        )?;
        self.conn.sync()?;

        let expected_clicks = base.clicks + 1;
        let deadline = Instant::now() + self.evidence_timeout;
        loop {
            let clicks = self
                .read_u32_property(target.window, self.atoms.clicks)
                .map_err(|error| target_error(error, target))?
                .unwrap_or(0);
            if clicks == expected_clicks {
                break;
            }
            if Instant::now() >= deadline {
                return Err(DesktopError::EvidenceTimeout {
                    expected: format!("clicks={expected_clicks}"),
                    observed: format!("clicks={clicks}"),
                    waited: self.evidence_timeout,
                });
            }
            thread::sleep(EVIDENCE_POLL_INTERVAL);
        }

        let post = self.observe_witness(target)?;
        if post.clicks != expected_clicks {
            return Err(DesktopError::VerificationFailed {
                expected: format!("clicks={expected_clicks}"),
                observed: format!("clicks={}", post.clicks),
            });
        }
        Ok(ClickReceipt {
            target: target.clone(),
            base_rev: base.rev,
            rev: post.rev,
            clicks: post.clicks,
            pointer: post.pointer,
            focus: post.focus,
        })
    }

    /// Type ASCII text into the verified target via XTEST and wait until the
    /// witness reports the exact expected text after every character.
    pub fn type_text(
        &mut self,
        target: &TargetId,
        text: &str,
    ) -> Result<InputReceipt, DesktopError> {
        // Validate the whole string before sending the first event.
        let mut resolved = Vec::with_capacity(text.len());
        for ch in text.chars() {
            resolved.push((ch, self.keyboard.resolve(ch)?));
        }

        let base = self.observe_witness(target)?;
        let mut expected = base.text.clone();
        let mut sent = String::new();

        for (ch, (keycode, shift)) in resolved {
            // Re-check destination identity before each character.
            self.verify_target(target)?;

            if shift {
                let _ = xtest::fake_input(
                    &self.conn,
                    KEY_PRESS_EVENT,
                    self.keyboard.shift_keycode,
                    0,
                    self.root,
                    0,
                    0,
                    0,
                )?;
            }
            let _ = xtest::fake_input(&self.conn, KEY_PRESS_EVENT, keycode, 0, self.root, 0, 0, 0)?;
            let _ = xtest::fake_input(
                &self.conn,
                KEY_RELEASE_EVENT,
                keycode,
                0,
                self.root,
                0,
                0,
                0,
            )?;
            if shift {
                let _ = xtest::fake_input(
                    &self.conn,
                    KEY_RELEASE_EVENT,
                    self.keyboard.shift_keycode,
                    0,
                    self.root,
                    0,
                    0,
                    0,
                )?;
            }
            self.conn.sync()?;

            expected.push(ch);
            self.wait_for_text(target, &expected)?;
            sent.push(ch);
        }

        let post = self.observe_witness(target)?;
        if post.text != expected {
            return Err(DesktopError::VerificationFailed {
                expected: expected.clone(),
                observed: post.text,
            });
        }
        Ok(InputReceipt {
            target: target.clone(),
            base_rev: base.rev,
            rev: post.rev,
            sent,
            observed_text: post.text,
            pointer: post.pointer,
            focus: post.focus,
            clicks: post.clicks,
        })
    }

    fn wait_for_text(&self, target: &TargetId, expected: &str) -> Result<(), DesktopError> {
        let deadline = Instant::now() + self.evidence_timeout;
        loop {
            let observed = self
                .read_string_property(target.window, self.atoms.text)
                .map_err(|error| target_error(error, target))?
                .unwrap_or_default();
            if observed == expected {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(DesktopError::EvidenceTimeout {
                    expected: expected.to_string(),
                    observed,
                    waited: self.evidence_timeout,
                });
            }
            thread::sleep(EVIDENCE_POLL_INTERVAL);
        }
    }

    fn read_property(
        &self,
        window: Window,
        property: Atom,
    ) -> Result<Option<RawProperty>, DesktopError> {
        let reply = self
            .conn
            .get_property(
                false,
                window,
                property,
                AtomEnum::ANY,
                0,
                MAX_PROPERTY_LONGS,
            )?
            .reply()?;
        if reply.type_ == 0 {
            return Ok(None);
        }
        Ok(Some(RawProperty {
            format: reply.format,
            value: reply.value,
        }))
    }

    fn read_u32_property(
        &self,
        window: Window,
        property: Atom,
    ) -> Result<Option<u32>, DesktopError> {
        let Some(raw) = self.read_property(window, property)? else {
            return Ok(None);
        };
        if raw.format != 32 || raw.value.len() < 4 {
            return Err(DesktopError::Protocol(format!(
                "property {property} on window {window} is not a 32-bit cardinal"
            )));
        }
        let bytes = [raw.value[0], raw.value[1], raw.value[2], raw.value[3]];
        Ok(Some(u32::from_ne_bytes(bytes)))
    }

    fn read_string_property(
        &self,
        window: Window,
        property: Atom,
    ) -> Result<Option<String>, DesktopError> {
        let Some(raw) = self.read_property(window, property)? else {
            return Ok(None);
        };
        if raw.format != 8 {
            return Err(DesktopError::Protocol(format!(
                "property {property} on window {window} is not 8-bit text"
            )));
        }
        Ok(Some(String::from_utf8_lossy(&raw.value).into_owned()))
    }
}

fn intern_atom(conn: &RustConnection, name: &str) -> Result<Atom, DesktopError> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

fn point_inside(point: (i16, i16), geometry: Geometry) -> bool {
    let x0 = geometry.x as i32;
    let y0 = geometry.y as i32;
    let x = point.0 as i32;
    let y = point.1 as i32;
    x >= x0 && y >= y0 && x < x0 + geometry.width as i32 && y < y0 + geometry.height as i32
}
