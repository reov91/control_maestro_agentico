//! Real host desktop backend for KDE Plasma Wayland shared mode.
//!
//! Uses a virtual uinput mouse/keyboard (the user's account has ACL access to
//! `/dev/uinput`) to move the real pointer and type, and `spectacle` for
//! full-screen captures.  Every action is explicit and only active after
//! `open_session` with `mode: "shared-host"` and `consent: true`.

use agent_core::random_hex;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HostError {
    #[error("host shared mode requires a graphical session (WAYLAND_DISPLAY or DISPLAY)")]
    NoSession,
    #[error("cannot open /dev/uinput: {0}")]
    UinputOpen(String),
    #[error("uinput ioctl failed: {0}")]
    UinputIoctl(String),
    #[error("host screen capture failed: {0}")]
    Capture(String),
    #[error("unsupported character for host keyboard: {0:?}")]
    UnsupportedCharacter(char),
    #[error("invalid mouse button {0} (supported: 1 left, 2 right, 3 middle)")]
    InvalidButton(u8),
    #[error("pointer calibration failed: {0}")]
    Calibration(String),
    #[error("pointer is not calibrated; call calibrate first")]
    NotCalibrated,
    #[error("target ({0}, {1}) is outside the screen")]
    OutOfBounds(u16, u16),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// One calibration probe: sent relative delta vs observed pointer displacement.
#[derive(Clone, Debug)]
pub struct CalibrationSample {
    pub sent_dx: i32,
    pub sent_dy: i32,
    pub observed_dx: f64,
    pub observed_dy: f64,
}

/// Result of the calibration event.
#[derive(Clone, Debug)]
pub struct CalibrationReport {
    pub anchor: (u16, u16),
    pub gain_x: f64,
    pub gain_y: f64,
    pub rmse_px: f64,
    pub samples: Vec<CalibrationSample>,
    pub duration_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct PointerProfile {
    gain_x: f64,
    gain_y: f64,
    rmse_px: f64,
}

/// Observed vs predicted pointer position (cursor bounding-box centre).
#[derive(Clone, Copy, Debug)]
pub struct PointerCheck {
    pub expected: (f64, f64),
    pub observed: (f64, f64),
    pub error_px: f64,
}

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const SYN_REPORT: u16 = 0;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const BTN_LEFT: u16 = 272;
const BTN_RIGHT: u16 = 273;
const BTN_MIDDLE: u16 = 274;

const KEY_ESC: u16 = 1;
const KEY_1: u16 = 2;
const KEY_2: u16 = 3;
const KEY_3: u16 = 4;
const KEY_4: u16 = 5;
const KEY_5: u16 = 6;
const KEY_6: u16 = 7;
const KEY_7: u16 = 8;
const KEY_8: u16 = 9;
const KEY_9: u16 = 10;
const KEY_0: u16 = 11;
const KEY_MINUS: u16 = 12;
const KEY_EQUAL: u16 = 13;
const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_Q: u16 = 16;
const KEY_W: u16 = 17;
const KEY_E: u16 = 18;
const KEY_R: u16 = 19;
const KEY_T: u16 = 20;
const KEY_Y: u16 = 21;
const KEY_U: u16 = 22;
const KEY_I: u16 = 23;
const KEY_O: u16 = 24;
const KEY_P: u16 = 25;
const KEY_LEFTBRACE: u16 = 26;
const KEY_RIGHTBRACE: u16 = 27;
const KEY_ENTER: u16 = 28;
const KEY_LEFTCTRL: u16 = 29;
const KEY_A: u16 = 30;
const KEY_S: u16 = 31;
const KEY_D: u16 = 32;
const KEY_F: u16 = 33;
const KEY_G: u16 = 34;
const KEY_H: u16 = 35;
const KEY_J: u16 = 36;
const KEY_K: u16 = 37;
const KEY_L: u16 = 38;
const KEY_SEMICOLON: u16 = 39;
const KEY_APOSTROPHE: u16 = 40;
const KEY_GRAVE: u16 = 41;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_BACKSLASH: u16 = 43;
const KEY_Z: u16 = 44;
const KEY_X: u16 = 45;
const KEY_C: u16 = 46;
const KEY_V: u16 = 47;
const KEY_B: u16 = 48;
const KEY_N: u16 = 49;
const KEY_M: u16 = 50;
const KEY_COMMA: u16 = 51;
const KEY_DOT: u16 = 52;
const KEY_SLASH: u16 = 53;
const KEY_LEFTALT: u16 = 56;
const KEY_SPACE: u16 = 57;
const KEY_LEFTMETA: u16 = 125;

const UI_DEV_CREATE: u64 = 0x5501;
const UI_DEV_DESTROY: u64 = 0x5502;
const fn iow(ty: u64, nr: u64, size: u64) -> u64 {
    (1u64 << 30) | (size << 16) | (ty << 8) | nr
}
const UI_SET_EVBIT: u64 = iow(b'U' as u64, 100, 4);
const UI_SET_KEYBIT: u64 = iow(b'U' as u64, 101, 4);
const UI_SET_RELBIT: u64 = iow(b'U' as u64, 102, 4);

#[repr(C)]
struct InputEvent {
    sec: i64,
    usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

const UI_DEV_SETUP: u64 = iow(b'U' as u64, 3, std::mem::size_of::<UinputSetup>() as u64);

fn write_all_fd(fd: i32, mut bytes: &[u8]) -> Result<(), HostError> {
    while !bytes.is_empty() {
        let written = unsafe { libc::write(fd, bytes.as_ptr() as *const _, bytes.len()) };
        if written < 0 {
            return Err(HostError::Io(std::io::Error::last_os_error()));
        }
        bytes = &bytes[written as usize..];
    }
    Ok(())
}

struct VirtualDevice {
    file: File,
}

impl VirtualDevice {
    fn create(name: &str, mouse: bool) -> Result<Self, HostError> {
        let file = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .map_err(|error| HostError::UinputOpen(error.to_string()))?;
        let fd = file.as_raw_fd();
        let ioctl = |request: u64, arg: libc::c_ulong| -> Result<(), HostError> {
            let rc = unsafe { libc::ioctl(fd, request as _, arg) };
            if rc < 0 {
                Err(HostError::UinputIoctl(
                    std::io::Error::last_os_error().to_string(),
                ))
            } else {
                Ok(())
            }
        };
        ioctl(UI_SET_EVBIT, EV_KEY as libc::c_ulong)?;
        if mouse {
            ioctl(UI_SET_EVBIT, EV_REL as libc::c_ulong)?;
            for rel in [REL_X, REL_Y] {
                ioctl(UI_SET_RELBIT, u64::from(rel) as libc::c_ulong)?;
            }
            for key in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                ioctl(UI_SET_KEYBIT, u64::from(key) as libc::c_ulong)?;
            }
        } else {
            for key in all_keycodes() {
                ioctl(UI_SET_KEYBIT, u64::from(key) as libc::c_ulong)?;
            }
        }
        let mut name_bytes = [0u8; 80];
        let bytes = name.as_bytes();
        let length = bytes.len().min(79);
        name_bytes[..length].copy_from_slice(&bytes[..length]);
        let setup = UinputSetup {
            id: InputId {
                bustype: 0x03,
                vendor: 0x1234,
                product: if mouse { 0x0001 } else { 0x0002 },
                version: 1,
            },
            name: name_bytes,
            ff_effects_max: 0,
        };
        ioctl(UI_DEV_SETUP, &setup as *const _ as libc::c_ulong)?;
        ioctl(UI_DEV_CREATE, 0)?;
        thread::sleep(Duration::from_millis(350));
        Ok(Self { file })
    }

    fn emit(&self, type_: u16, code: u16, value: i32) -> Result<(), HostError> {
        let event = InputEvent {
            sec: 0,
            usec: 0,
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                &event as *const InputEvent as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        write_all_fd(self.file.as_raw_fd(), bytes)
    }

    fn syn(&self) -> Result<(), HostError> {
        self.emit(EV_SYN, SYN_REPORT, 0)
    }
}

impl Drop for VirtualDevice {
    fn drop(&mut self) {
        unsafe {
            libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY as _, 0);
        }
    }
}

fn all_keycodes() -> Vec<u16> {
    let mut keys = vec![
        KEY_ESC,
        KEY_BACKSPACE,
        KEY_TAB,
        KEY_ENTER,
        KEY_LEFTCTRL,
        KEY_LEFTSHIFT,
        KEY_LEFTALT,
        KEY_LEFTMETA,
        KEY_SPACE,
        KEY_MINUS,
        KEY_EQUAL,
        KEY_LEFTBRACE,
        KEY_RIGHTBRACE,
        KEY_SEMICOLON,
        KEY_APOSTROPHE,
        KEY_GRAVE,
        KEY_BACKSLASH,
        KEY_COMMA,
        KEY_DOT,
        KEY_SLASH,
    ];
    keys.extend([
        KEY_Q, KEY_W, KEY_E, KEY_R, KEY_T, KEY_Y, KEY_U, KEY_I, KEY_O, KEY_P, KEY_A, KEY_S, KEY_D,
        KEY_F, KEY_G, KEY_H, KEY_J, KEY_K, KEY_L, KEY_Z, KEY_X, KEY_C, KEY_V, KEY_B, KEY_N, KEY_M,
    ]);
    keys.extend([
        KEY_1, KEY_2, KEY_3, KEY_4, KEY_5, KEY_6, KEY_7, KEY_8, KEY_9, KEY_0,
    ]);
    keys
}

fn char_mapping(ch: char) -> Option<(u16, bool)> {
    let mapped = match ch {
        'a'..='z' => {
            let code = match ch {
                'a' => KEY_A,
                'b' => KEY_B,
                'c' => KEY_C,
                'd' => KEY_D,
                'e' => KEY_E,
                'f' => KEY_F,
                'g' => KEY_G,
                'h' => KEY_H,
                'i' => KEY_I,
                'j' => KEY_J,
                'k' => KEY_K,
                'l' => KEY_L,
                'm' => KEY_M,
                'n' => KEY_N,
                'o' => KEY_O,
                'p' => KEY_P,
                'q' => KEY_Q,
                'r' => KEY_R,
                's' => KEY_S,
                't' => KEY_T,
                'u' => KEY_U,
                'v' => KEY_V,
                'w' => KEY_W,
                'x' => KEY_X,
                'y' => KEY_Y,
                'z' => KEY_Z,
                _ => unreachable!(),
            };
            (code, false)
        }
        'A'..='Z' => {
            let lower = ch.to_ascii_lowercase();
            let (code, _) = char_mapping(lower)?;
            (code, true)
        }
        '0'..='9' => {
            let code = match ch {
                '1' => KEY_1,
                '2' => KEY_2,
                '3' => KEY_3,
                '4' => KEY_4,
                '5' => KEY_5,
                '6' => KEY_6,
                '7' => KEY_7,
                '8' => KEY_8,
                '9' => KEY_9,
                '0' => KEY_0,
                _ => unreachable!(),
            };
            (code, false)
        }
        ' ' => (KEY_SPACE, false),
        '\n' => (KEY_ENTER, false),
        '-' => (KEY_MINUS, false),
        '_' => (KEY_MINUS, true),
        '=' => (KEY_EQUAL, false),
        '+' => (KEY_EQUAL, true),
        '.' => (KEY_DOT, false),
        ',' => (KEY_COMMA, false),
        '/' => (KEY_SLASH, false),
        '?' => (KEY_SLASH, true),
        ';' => (KEY_SEMICOLON, false),
        ':' => (KEY_SEMICOLON, true),
        '\'' => (KEY_APOSTROPHE, false),
        '"' => (KEY_APOSTROPHE, true),
        '(' => (KEY_9, true),
        ')' => (KEY_0, true),
        '\\' => (KEY_BACKSLASH, false),
        '|' => (KEY_BACKSLASH, true),
        _ => return None,
    };
    Some(mapped)
}

/// A real host desktop control session (Wayland/KDE via uinput + spectacle).
pub struct HostDesktop {
    mouse: VirtualDevice,
    keyboard: VirtualDevice,
    screen_width: u16,
    screen_height: u16,
    clicks_sent: u64,
    chars_sent: u64,
    profile: Option<PointerProfile>,
    estimated: Option<(f64, f64)>,
}

impl HostDesktop {
    pub fn open() -> Result<Self, HostError> {
        if env::var_os("WAYLAND_DISPLAY").is_none() && env::var_os("DISPLAY").is_none() {
            return Err(HostError::NoSession);
        }
        let mouse = VirtualDevice::create("control-maestro-mouse", true)?;
        let keyboard = VirtualDevice::create("control-maestro-keyboard", false)?;
        let (screen_width, screen_height) = capture_png_size()?;
        Ok(Self {
            mouse,
            keyboard,
            screen_width,
            screen_height,
            clicks_sent: 0,
            chars_sent: 0,
            profile: None,
            estimated: None,
        })
    }

    pub fn screen_size(&self) -> (u16, u16) {
        (self.screen_width, self.screen_height)
    }

    pub fn clicks_sent(&self) -> u64 {
        self.clicks_sent
    }

    pub fn chars_sent(&self) -> u64 {
        self.chars_sent
    }

    /// Move the real pointer in small visible steps at a fixed cadence
    /// (fixed quantum and delay) so calibration gains stay constant.
    pub fn move_by(&self, dx: i32, dy: i32) -> Result<(), HostError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let distance = ((dx as f64).powi(2) + (dy as f64).powi(2)).sqrt();
        let steps = (distance / 12.0).ceil().max(1.0) as i32;
        let mut prev_x = 0i32;
        let mut prev_y = 0i32;
        for step in 1..=steps {
            let next_x = ((dx as f64) * (step as f64) / (steps as f64)).round() as i32;
            let next_y = ((dy as f64) * (step as f64) / (steps as f64)).round() as i32;
            let step_x = next_x - prev_x;
            let step_y = next_y - prev_y;
            prev_x = next_x;
            prev_y = next_y;
            if step_x != 0 {
                self.mouse.emit(EV_REL, REL_X, step_x)?;
            }
            if step_y != 0 {
                self.mouse.emit(EV_REL, REL_Y, step_y)?;
            }
            self.mouse.syn()?;
            thread::sleep(Duration::from_millis(8));
        }
        Ok(())
    }

    pub fn is_calibrated(&self) -> bool {
        self.profile.is_some()
    }

    pub fn estimated_position(&self) -> Option<(f64, f64)> {
        self.estimated
    }

    pub fn profile_json(&self) -> Option<(f64, f64, f64)> {
        self.profile
            .map(|profile| (profile.gain_x, profile.gain_y, profile.rmse_px))
    }

    /// Calibration event: go to an anchor, run irregular relative probes,
    /// observe the real pointer after each probe and fit per-axis gains.
    pub fn calibrate_pointer(
        &mut self,
        anchor: Option<(u16, u16)>,
    ) -> Result<CalibrationReport, HostError> {
        let started = Instant::now();
        let width = self.screen_width as i32;
        let height = self.screen_height as i32;
        let anchor = anchor.unwrap_or((
            (width * 4 / 5).clamp(80, width - 80) as u16,
            (height * 11 / 20).clamp(80, height - 80) as u16,
        ));
        let start = self.detect_pointer_near(None)?;
        let to_anchor_x = (anchor.0 as f64 - start.0).round() as i32;
        let to_anchor_y = (anchor.1 as f64 - start.1).round() as i32;
        self.move_by(to_anchor_x, to_anchor_y)?;
        let mut position = self.detect_pointer_near(Some((anchor.0 as f64, anchor.1 as f64)))?;
        let base = position;

        // Irregular probe deltas: varied directions and magnitudes, kept
        // within a safe band around the anchor.
        let probes = [
            (90, 35),
            (-55, 80),
            (40, -60),
            (-105, -45),
            (70, 65),
            (-30, -70),
            (60, -25),
            (-70, 20),
        ];
        let mut samples = Vec::with_capacity(probes.len());
        for (sent_dx, sent_dy) in probes {
            self.move_by(sent_dx, sent_dy)?;
            let predicted = (position.0 + sent_dx as f64, position.1 + sent_dy as f64);
            let next = self.detect_pointer_near(Some(predicted))?;
            samples.push(CalibrationSample {
                sent_dx,
                sent_dy,
                observed_dx: next.0 - position.0,
                observed_dy: next.1 - position.1,
            });
            position = next;
        }

        let sum_xx: f64 = samples.iter().map(|s| (s.sent_dx as f64).powi(2)).sum();
        let sum_xy: f64 = samples.iter().map(|s| (s.sent_dy as f64).powi(2)).sum();
        let gain_x: f64 = if sum_xx > 0.0 {
            samples
                .iter()
                .map(|s| s.observed_dx * s.sent_dx as f64)
                .sum::<f64>()
                / sum_xx
        } else {
            0.0
        };
        let gain_y: f64 = if sum_xy > 0.0 {
            samples
                .iter()
                .map(|s| s.observed_dy * s.sent_dy as f64)
                .sum::<f64>()
                / sum_xy
        } else {
            0.0
        };
        if !gain_x.is_finite()
            || !gain_y.is_finite()
            || !(0.2..=5.0).contains(&gain_x)
            || !(0.2..=5.0).contains(&gain_y)
        {
            return Err(HostError::Calibration(format!(
                "unreasonable gains detected: x={gain_x:.3}, y={gain_y:.3}"
            )));
        }
        let rmse_px = (samples
            .iter()
            .map(|s| {
                let ex = s.observed_dx - gain_x * s.sent_dx as f64;
                let ey = s.observed_dy - gain_y * s.sent_dy as f64;
                (ex * ex + ey * ey) / 2.0
            })
            .sum::<f64>()
            / samples.len() as f64)
            .sqrt();
        self.profile = Some(PointerProfile {
            gain_x,
            gain_y,
            rmse_px,
        });
        self.estimated = Some(position);
        Ok(CalibrationReport {
            anchor: (base.0.round() as u16, base.1.round() as u16),
            gain_x,
            gain_y,
            rmse_px,
            samples,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Move to an absolute screen position using the calibrated profile and
    /// dead-reckoning.  One protocol call, no capture in the hot path.
    pub fn move_to(&mut self, x: u16, y: u16) -> Result<(f64, f64), HostError> {
        if x >= self.screen_width || y >= self.screen_height {
            return Err(HostError::OutOfBounds(x, y));
        }
        let profile = self.profile.ok_or(HostError::NotCalibrated)?;
        let position = self.estimated.ok_or(HostError::NotCalibrated)?;
        let raw_dx = (x as f64 - position.0) / profile.gain_x;
        let raw_dy = (y as f64 - position.1) / profile.gain_y;
        let sent_dx = raw_dx.round() as i32;
        let sent_dy = raw_dy.round() as i32;
        self.move_by(sent_dx, sent_dy)?;
        let next = (
            position.0 + sent_dx as f64 * profile.gain_x,
            position.1 + sent_dy as f64 * profile.gain_y,
        );
        self.estimated = Some(next);
        Ok(next)
    }

    /// Execute an irregular waypoint path locally (no per-point round-trips).
    pub fn move_path(&mut self, points: &[(u16, u16)]) -> Result<((f64, f64), u64), HostError> {
        let started = Instant::now();
        let mut last = self.estimated.ok_or(HostError::NotCalibrated)?;
        for &(x, y) in points {
            last = self.move_to(x, y)?;
        }
        Ok((last, started.elapsed().as_millis() as u64))
    }

    /// Observe the real pointer and compare it with the dead-reckoned model.
    pub fn verify_pointer(&mut self) -> Result<PointerCheck, HostError> {
        let expected = self.estimated.ok_or(HostError::NotCalibrated)?;
        let observed = self.detect_pointer_near(Some(expected))?;
        let error_px =
            ((observed.0 - expected.0).powi(2) + (observed.1 - expected.1).powi(2)).sqrt();
        self.estimated = Some(observed);
        Ok(PointerCheck {
            expected,
            observed,
            error_px,
        })
    }

    /// Detect the real pointer by comparing a capture without pointer and
    /// one with pointer; returns cursor bounding-box centre in pixels.
    fn detect_pointer_near(&self, expected: Option<(f64, f64)>) -> Result<(f64, f64), HostError> {
        let (width, height, without) = capture_rgba(false)?;
        let (_, _, with) = capture_rgba(true)?;
        let w = usize::from(width);
        let h = usize::from(height);
        let total = w * h;
        let mut mask = vec![false; total];
        for (index, masked) in mask.iter_mut().enumerate() {
            let offset = index * 4;
            let diff = (0..3)
                .map(|channel| {
                    (with[offset + channel] as i32 - without[offset + channel] as i32).abs()
                })
                .max()
                .unwrap_or(0);
            *masked = diff > 16;
        }
        let mut visited = vec![false; total];
        let mut best: Option<(f64, usize, usize, usize, usize)> = None;
        let mut stack = Vec::new();
        for start in 0..total {
            if !mask[start] || visited[start] {
                continue;
            }
            visited[start] = true;
            stack.clear();
            stack.push(start);
            let (mut count, mut min_x, mut max_x, mut min_y, mut max_y) =
                (0usize, w, 0usize, h, 0usize);
            while let Some(index) = stack.pop() {
                let x = index % w;
                let y = index / w;
                count += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                let neighbors = [
                    if x > 0 { Some(index - 1) } else { None },
                    if x + 1 < w { Some(index + 1) } else { None },
                    if y > 0 { Some(index - w) } else { None },
                    if y + 1 < h { Some(index + w) } else { None },
                ];
                for neighbor in neighbors.into_iter().flatten() {
                    if mask[neighbor] && !visited[neighbor] {
                        visited[neighbor] = true;
                        stack.push(neighbor);
                    }
                }
            }
            let bw = max_x - min_x + 1;
            let bh = max_y - min_y + 1;
            if !(5..=48).contains(&bw) || !(5..=48).contains(&bh) || !(12..=900).contains(&count) {
                continue;
            }
            let density = count as f64 / (bw * bh) as f64;
            if density < 0.08 {
                continue;
            }
            let cx = (min_x + max_x) as f64 / 2.0;
            let cy = (min_y + max_y) as f64 / 2.0;
            let mut score = count as f64;
            if let Some(expected) = expected {
                let distance = ((cx - expected.0).powi(2) + (cy - expected.1).powi(2)).sqrt();
                if distance <= 90.0 {
                    score += 1000.0 - distance * 4.0;
                }
            }
            if best.is_none_or(|(best_score, ..)| score > best_score) {
                best = Some((score, min_x, min_y, max_x, max_y));
            }
        }
        match best {
            Some((_, min_x, min_y, max_x, max_y)) => {
                Ok(((min_x + max_x) as f64 / 2.0, (min_y + max_y) as f64 / 2.0))
            }
            None => Err(HostError::Calibration(
                "pointer not detected in screenshot difference".to_string(),
            )),
        }
    }

    pub fn click(&mut self, button: u8) -> Result<(), HostError> {
        let code = match button {
            1 => BTN_LEFT,
            2 => BTN_RIGHT,
            3 => BTN_MIDDLE,
            other => return Err(HostError::InvalidButton(other)),
        };
        self.mouse.emit(EV_KEY, code, 1)?;
        self.mouse.syn()?;
        thread::sleep(Duration::from_millis(60));
        self.mouse.emit(EV_KEY, code, 0)?;
        self.mouse.syn()?;
        thread::sleep(Duration::from_millis(120));
        self.clicks_sent += 1;
        Ok(())
    }

    pub fn type_text(&mut self, text: &str) -> Result<(), HostError> {
        for ch in text.chars() {
            let (code, shift) = char_mapping(ch).ok_or(HostError::UnsupportedCharacter(ch))?;
            if shift {
                self.keyboard.emit(EV_KEY, KEY_LEFTSHIFT, 1)?;
                self.keyboard.syn()?;
                thread::sleep(Duration::from_millis(15));
            }
            self.keyboard.emit(EV_KEY, code, 1)?;
            self.keyboard.syn()?;
            thread::sleep(Duration::from_millis(35));
            self.keyboard.emit(EV_KEY, code, 0)?;
            self.keyboard.syn()?;
            thread::sleep(Duration::from_millis(35));
            if shift {
                self.keyboard.emit(EV_KEY, KEY_LEFTSHIFT, 0)?;
                self.keyboard.syn()?;
                thread::sleep(Duration::from_millis(20));
            }
            self.chars_sent += 1;
        }
        Ok(())
    }

    /// Full-screen capture with the real pointer included, as a 24-bit BMP.
    pub fn capture_bmp(&self) -> Result<Vec<u8>, HostError> {
        capture_screen_bmp()
    }
}

/// Full-screen capture through spectacle + ImageMagick (BMP 24-bit, pointer
/// included).  Independent of the input devices so viewers can capture while
/// the agent keeps moving the pointer.
pub fn capture_screen_bmp() -> Result<Vec<u8>, HostError> {
    let stem = format!(
        "control-maestro-host-{}",
        random_hex(8).map_err(HostError::Io)?
    );
    let dir = env::temp_dir();
    let png = dir.join(format!("{stem}.png"));
    let bmp = dir.join(format!("{stem}.bmp"));
    let status = Command::new("spectacle")
        .args(["-b", "-n", "-f", "-p", "-o"])
        .arg(&png)
        .status()
        .map_err(|error| HostError::Capture(format!("spectacle: {error}")))?;
    if !status.success() {
        let _ = fs::remove_file(&png);
        return Err(HostError::Capture(format!(
            "spectacle exited with {status}"
        )));
    }
    let target = format!("BMP3:{}", bmp.display());
    let convert_status = Command::new("magick")
        .arg(&png)
        .args(["-type", "truecolor"])
        .arg(&target)
        .status()
        .or_else(|_| Command::new("convert").arg(&png).arg(&target).status())
        .map_err(|error| HostError::Capture(format!("ImageMagick: {error}")))?;
    if !convert_status.success() {
        let _ = fs::remove_file(&png);
        let _ = fs::remove_file(&bmp);
        return Err(HostError::Capture(format!(
            "magick exited with {convert_status}"
        )));
    }
    let bytes = fs::read(&bmp)?;
    let _ = fs::remove_file(&png);
    let _ = fs::remove_file(&bmp);
    Ok(bytes)
}

fn capture_rgba(with_pointer: bool) -> Result<(u16, u16, Vec<u8>), HostError> {
    let png = env::temp_dir().join(format!(
        "control-maestro-detect-{}.png",
        random_hex(8).map_err(HostError::Io)?
    ));
    let mut command = Command::new("spectacle");
    command.args(["-b", "-n", "-f"]);
    if with_pointer {
        command.arg("-p");
    }
    let status = command
        .arg("-o")
        .arg(&png)
        .status()
        .map_err(|error| HostError::Capture(format!("spectacle: {error}")))?;
    if !status.success() {
        let _ = fs::remove_file(&png);
        return Err(HostError::Capture(format!(
            "spectacle exited with {status}"
        )));
    }
    let header = fs::read(&png)?;
    if header.len() < 24 || &header[0..8] != b"\x89PNG\r\n\x1a\n" {
        let _ = fs::remove_file(&png);
        return Err(HostError::Capture(
            "spectacle PNG header invalid".to_string(),
        ));
    }
    let width = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
    let height = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
    let output = Command::new("magick")
        .arg(&png)
        .args(["-depth", "8", "rgba:-"])
        .output()
        .or_else(|_| {
            Command::new("convert")
                .arg(&png)
                .args(["-depth", "8", "rgba:-"])
                .output()
        })
        .map_err(|error| HostError::Capture(format!("ImageMagick: {error}")))?;
    let _ = fs::remove_file(&png);
    if !output.status.success() {
        return Err(HostError::Capture(format!(
            "magick exited with {}",
            output.status
        )));
    }
    let expected = width as usize * height as usize * 4;
    if output.stdout.len() < expected {
        return Err(HostError::Capture(format!(
            "raw frame has {} bytes, expected {expected}",
            output.stdout.len()
        )));
    }
    Ok((width as u16, height as u16, output.stdout))
}

fn capture_png_size() -> Result<(u16, u16), HostError> {
    let png = env::temp_dir().join(format!(
        "control-maestro-size-{}.png",
        random_hex(8).map_err(HostError::Io)?
    ));
    let status = Command::new("spectacle")
        .args(["-b", "-n", "-f", "-o"])
        .arg(&png)
        .status()
        .map_err(|error| HostError::Capture(format!("spectacle: {error}")))?;
    if !status.success() {
        return Err(HostError::Capture(format!(
            "spectacle exited with {status}"
        )));
    }
    let header = fs::read(&png)?;
    let _ = fs::remove_file(&png);
    if header.len() < 24 || &header[0..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(HostError::Capture(
            "spectacle did not produce a PNG".to_string(),
        ));
    }
    let width = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
    let height = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
    Ok((
        width.min(u16::MAX as u32) as u16,
        height.min(u16::MAX as u32) as u16,
    ))
}
