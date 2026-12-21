//! Controlled witness window for stage 0.
//!
//! The witness is an ordinary X11 client started inside the private session by
//! [`crate::harness`].  It reads DISPLAY/XAUTHORITY from its sanitized
//! environment, creates one window, takes input focus and stores its state in
//! properties:
//!
//! * `_CONTROL_MAESTRO_TOKEN`  random identity token (UTF-8 string)
//! * `_CONTROL_MAESTRO_PID`    process id (CARDINAL)
//! * `_CONTROL_MAESTRO_TEXT`   typed text (UTF-8 string)
//! * `_CONTROL_MAESTRO_REV`    monotonically increasing state revision
//! * `_CONTROL_MAESTRO_CLICKS` number of button presses received
//!
//! It can also draw the text using the core `fixed` font when available.

use agent_core::atoms;
use std::env;
use std::process;
use x11rb::connection::Connection;
use x11rb::errors::ConnectionError;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, InputFocus,
    PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WitnessConfig {
    pub token: String,
    pub title: String,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

impl Default for WitnessConfig {
    fn default() -> Self {
        Self {
            token: String::new(),
            title: "control-maestro witness".to_string(),
            x: 96,
            y: 72,
            width: 720,
            height: 420,
        }
    }
}

enum KeyAction {
    Char(char),
    Backspace,
}

pub fn run_from_env() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let config = parse_args(&args)?;
    run_with_config(config)
}

pub fn parse_args(args: &[String]) -> Result<WitnessConfig, String> {
    let mut config = WitnessConfig::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let next = |index: usize| -> Result<&String, String> {
            args.get(index + 1)
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "--token" => {
                config.token = next(index)?.clone();
                index += 2;
            }
            "--title" => {
                config.title = next(index)?.clone();
                index += 2;
            }
            "--x" => {
                config.x = next(index)?
                    .parse()
                    .map_err(|error| format!("invalid --x: {error}"))?;
                index += 2;
            }
            "--y" => {
                config.y = next(index)?
                    .parse()
                    .map_err(|error| format!("invalid --y: {error}"))?;
                index += 2;
            }
            "--width" => {
                config.width = next(index)?
                    .parse()
                    .map_err(|error| format!("invalid --width: {error}"))?;
                index += 2;
            }
            "--height" => {
                config.height = next(index)?
                    .parse()
                    .map_err(|error| format!("invalid --height: {error}"))?;
                index += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if config.token.is_empty() {
        return Err("--token <hex> is required".to_string());
    }
    Ok(config)
}

pub fn run_with_config(config: WitnessConfig) -> Result<(), String> {
    let (conn, screen_num) =
        x11rb::connect(None).map_err(|error| format!("connecting to private display: {error}"))?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| format!("screen {screen_num} not present"))?;
    let root = screen.root;
    let white = screen.white_pixel;
    let black = screen.black_pixel;

    let win = conn
        .generate_id()
        .map_err(|error| format!("generate window id: {error}"))?;
    let aux = CreateWindowAux::new().background_pixel(white).event_mask(
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::STRUCTURE_NOTIFY,
    );
    conn.create_window(
        0,
        win,
        root,
        config.x,
        config.y,
        config.width,
        config.height,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &aux,
    )
    .map_err(|error| format!("create_window: {error}"))?;

    let atom_token = intern(&conn, atoms::TOKEN)?;
    let atom_text = intern(&conn, atoms::TEXT)?;
    let atom_pid = intern(&conn, atoms::PID)?;
    let atom_rev = intern(&conn, atoms::REV)?;
    let atom_clicks = intern(&conn, atoms::CLICKS)?;
    let atom_utf8 = intern(&conn, "UTF8_STRING")?;
    let atom_string: Atom = AtomEnum::STRING.into();
    let atom_cardinal: Atom = AtomEnum::CARDINAL.into();

    set_string(&conn, win, atom_token, atom_utf8, &config.token)
        .map_err(|error| format!("setting token: {error}"))?;
    set_u32(&conn, win, atom_pid, atom_cardinal, process::id())
        .map_err(|error| format!("setting pid: {error}"))?;
    set_string(&conn, win, atom_text, atom_utf8, "")
        .map_err(|error| format!("setting text: {error}"))?;
    set_u32(&conn, win, atom_rev, atom_cardinal, 0)
        .map_err(|error| format!("setting rev: {error}"))?;
    set_u32(&conn, win, atom_clicks, atom_cardinal, 0)
        .map_err(|error| format!("setting clicks: {error}"))?;
    conn.change_property(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        atom_string,
        8,
        config.title.len() as u32,
        config.title.as_bytes(),
    )
    .map_err(|error| format!("setting title: {error}"))?;

    conn.map_window(win)
        .map_err(|error| format!("map_window: {error}"))?;
    conn.set_input_focus(InputFocus::POINTER_ROOT, win, 0u32)
        .map_err(|error| format!("set_input_focus: {error}"))?;
    conn.sync()
        .map_err(|error| format!("syncing initial window: {error}"))?;

    // Best-effort drawing setup: the protocol state above is authoritative and
    // works even if the core font is unavailable.
    let font = conn
        .generate_id()
        .map_err(|error| format!("generate font id: {error}"))?;
    let _ = conn.open_font(font, b"fixed");
    let gc = conn
        .generate_id()
        .map_err(|error| format!("generate gc id: {error}"))?;
    let gc_aux = CreateGCAux::new().foreground(black).font(font);
    let _ = conn.create_gc(gc, win, &gc_aux);
    let _ = conn.flush();

    let mut text = String::new();
    let mut rev: u32 = 0;
    let mut clicks: u32 = 0;

    loop {
        let event = match conn.wait_for_event() {
            Ok(event) => event,
            Err(_) => {
                // The private server vanished (or was stopped): exit cleanly.
                return Ok(());
            }
        };
        match event {
            Event::Expose(_) => {
                let _ = redraw(&conn, win, gc, &text);
                let _ = conn.flush();
            }
            Event::KeyPress(event) => {
                let state = event.state;
                if let Some(action) = decode_keycode(
                    &conn,
                    event.detail,
                    state.contains(x11rb::protocol::xproto::KeyButMask::SHIFT),
                ) {
                    match action {
                        KeyAction::Char(ch) => text.push(ch),
                        KeyAction::Backspace => {
                            text.pop();
                        }
                    }
                    rev = rev.wrapping_add(1);
                    let _ = set_string(&conn, win, atom_text, atom_utf8, &text);
                    let _ = set_u32(&conn, win, atom_rev, atom_cardinal, rev);
                    let _ = redraw(&conn, win, gc, &text);
                    let _ = conn.flush();
                }
            }
            Event::ButtonPress(_) => {
                clicks = clicks.wrapping_add(1);
                rev = rev.wrapping_add(1);
                let _ = set_u32(&conn, win, atom_clicks, atom_cardinal, clicks);
                let _ = set_u32(&conn, win, atom_rev, atom_cardinal, rev);
                let _ = redraw(&conn, win, gc, &text);
                let _ = conn.flush();
            }
            Event::DestroyNotify(_) => return Ok(()),
            _ => {}
        }
    }
}

fn intern(conn: &RustConnection, name: &str) -> Result<Atom, String> {
    conn.intern_atom(false, name.as_bytes())
        .map_err(|error| format!("intern_atom({name}): {error}"))?
        .reply()
        .map(|reply| reply.atom)
        .map_err(|error| format!("intern_atom({name}) reply: {error}"))
}

fn set_string(
    conn: &RustConnection,
    win: Window,
    property: Atom,
    type_atom: Atom,
    value: &str,
) -> Result<(), ConnectionError> {
    conn.change_property(
        PropMode::REPLACE,
        win,
        property,
        type_atom,
        8,
        value.len() as u32,
        value.as_bytes(),
    )?;
    Ok(())
}

fn set_u32(
    conn: &RustConnection,
    win: Window,
    property: Atom,
    type_atom: Atom,
    value: u32,
) -> Result<(), ConnectionError> {
    conn.change_property(
        PropMode::REPLACE,
        win,
        property,
        type_atom,
        32,
        1,
        &value.to_ne_bytes(),
    )?;
    Ok(())
}

fn decode_keycode(conn: &RustConnection, keycode: u8, shift: bool) -> Option<KeyAction> {
    let reply = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return None;
    }
    let column = if shift && per > 1 { 1 } else { 0 };
    let keysym = *reply.keysyms.get(column).unwrap_or(&0);
    match keysym {
        0xff08 => Some(KeyAction::Backspace),
        0xff0d => Some(KeyAction::Char('\n')),
        0xff09 => Some(KeyAction::Char(' ')),
        0x20..=0x7e => char::from_u32(keysym).map(KeyAction::Char),
        0x0100_0000..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000).map(KeyAction::Char),
        _ => None,
    }
}

fn redraw(conn: &RustConnection, win: Window, gc: u32, text: &str) -> Result<(), ConnectionError> {
    conn.clear_area(false, win, 0, 0, 0, 0)?;
    let mut y: i16 = 48;
    for line in text.split('\n').take(18) {
        let ascii: Vec<u8> = line
            .chars()
            .map(|ch| if ch.is_ascii() { ch as u8 } else { b'?' })
            .collect();
        if !ascii.is_empty() {
            conn.poly_text8(win, gc, 24, y, &ascii)?;
        }
        y += 20;
    }
    Ok(())
}
