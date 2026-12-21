use desktop_linux::{DesktopError, WitnessObservation};
use fixtures::harness::Rig;
use session::SessionConfig;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const WITNESS_BIN: &str = env!("CARGO_BIN_EXE_witness");

fn test_config() -> SessionConfig {
    SessionConfig {
        startup_timeout: Duration::from_secs(10),
        ..Default::default()
    }
}

fn rig() -> Rig {
    Rig::start(Path::new(WITNESS_BIN), &test_config()).expect("start private rig")
}

fn proc_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn lock_path(display: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X{display}-lock"))
}

#[test]
fn independent_focus_zero_crossed_events_for_100_cycles() {
    let human = rig();
    let mut agent = rig();

    assert_ne!(human.session.display_number(), 0);
    assert_ne!(agent.session.display_number(), 0);
    assert_ne!(
        human.session.display_number(),
        agent.session.display_number(),
        "each rig must own an independent X server"
    );
    assert_ne!(human.endpoint().socket_path, agent.endpoint().socket_path);

    let human_before: WitnessObservation = human.observe().expect("observe human before");
    let agent_before: WitnessObservation = agent.observe().expect("observe agent before");
    assert_eq!(human_before.text, "");
    assert_eq!(agent_before.text, "");
    assert_eq!(human_before.focus, human.target.window);
    assert_eq!(agent_before.focus, agent.target.window);
    assert_eq!(human_before.clicks, 0);
    assert_eq!(agent_before.clicks, 0);

    let pattern = [
        'a', 'B', '3', ' ', 'x', 'Y', '0', '-', '_', '.', '\'', '"', '@', '+',
    ];
    let mut expected_agent_text = String::new();
    let geometry = agent_before.geometry;

    for cycle in 0..100usize {
        let ch = pattern[cycle % pattern.len()];
        let rel_x = 10 + ((cycle * 17) % 600) as u16;
        let rel_y = 10 + ((cycle * 29) % 300) as u16;

        let move_receipt = agent
            .move_pointer(rel_x, rel_y)
            .unwrap_or_else(|error| panic!("cycle {cycle}: move failed: {error}"));
        let expected_pointer = (geometry.x + rel_x as i16, geometry.y + rel_y as i16);
        assert_eq!(move_receipt.pointer, expected_pointer, "cycle {cycle}");

        expected_agent_text.push(ch);
        let text_receipt = agent
            .type_text(&ch.to_string())
            .unwrap_or_else(|error| panic!("cycle {cycle}: type failed: {error}"));
        assert_eq!(text_receipt.sent, ch.to_string(), "cycle {cycle}");
        assert_eq!(
            text_receipt.observed_text, expected_agent_text,
            "cycle {cycle}: agent witness text"
        );

        let agent_state = agent.observe().expect("observe agent in cycle");
        assert_eq!(agent_state.text, expected_agent_text, "cycle {cycle}");
        assert_eq!(agent_state.pointer, expected_pointer, "cycle {cycle}");
        assert_eq!(agent_state.focus, agent.target.window, "cycle {cycle}");
        assert_eq!(agent_state.clicks, 0, "cycle {cycle}");

        let human_state = human.observe().expect("observe human in cycle");
        assert_eq!(
            human_state, human_before,
            "cycle {cycle}: human session changed (crossed event)"
        );
    }

    // Button input also stays inside the agent session.
    agent.move_pointer(200, 150).expect("move before click");
    let click = agent.click(1).expect("click agent witness");
    assert_eq!(click.clicks, 1);
    assert_eq!(click.focus, agent.target.window);
    let agent_after_click = agent.observe().expect("observe after click");
    assert_eq!(agent_after_click.clicks, 1);
    assert_eq!(agent_after_click.text, expected_agent_text);
    assert_eq!(
        human.observe().expect("observe human after click"),
        human_before
    );

    let human_xvfb = human.session.xvfb_pid();
    let human_witness = human.witness_pid;
    let human_dir = human.session.session_dir().to_path_buf();
    let human_socket = human.endpoint().socket_path.clone();
    let human_lock = lock_path(human.session.display_number());
    let agent_xvfb = agent.session.xvfb_pid();
    let agent_witness = agent.witness_pid;
    let agent_dir = agent.session.session_dir().to_path_buf();
    let agent_socket = agent.endpoint().socket_path.clone();
    let agent_lock = lock_path(agent.session.display_number());

    let human_report = human.stop();
    let agent_report = agent.stop();

    for (name, report, xvfb, witness, dir, socket, lock) in [
        (
            "human",
            &human_report,
            human_xvfb,
            human_witness,
            human_dir,
            human_socket,
            human_lock,
        ),
        (
            "agent",
            &agent_report,
            agent_xvfb,
            agent_witness,
            agent_dir,
            agent_socket,
            agent_lock,
        ),
    ] {
        assert!(report.is_clean(), "{name} cleanup not clean: {report:?}");
        assert!(
            report.leftover_pids.is_empty(),
            "{name} leftover processes: {:?}",
            report.leftover_pids
        );
        assert!(!proc_exists(xvfb), "{name} Xvfb pid {xvfb} still exists");
        assert!(
            !proc_exists(witness),
            "{name} witness pid {witness} still exists"
        );
        assert!(!dir.exists(), "{name} session dir still exists");
        assert!(!socket.exists(), "{name} display socket still exists");
        assert!(!lock.exists(), "{name} display lock still exists");
        assert!(report.auth_file_removed);
        assert!(report.session_dir_removed);
    }
}

#[test]
fn mismatched_target_identity_blocks_input_before_sending() {
    let mut agent = rig();
    let baseline = agent.observe().expect("observe baseline");

    let mut wrong_token = agent.target.clone();
    wrong_token.generation = "00000000000000000000000000000000".to_string();
    let mut wrong_pid = agent.target.clone();
    wrong_pid.pid += 1;
    let mut wrong_display = agent.target.clone();
    wrong_display.display += 1;
    let wrong_window = agent_core::TargetId {
        window: agent.conn.root_window(),
        ..agent.target.clone()
    };

    let forged_cases = vec![
        ("wrong token", wrong_token),
        ("wrong pid", wrong_pid),
        ("wrong display", wrong_display),
        ("wrong window", wrong_window),
    ];
    for (label, forged) in forged_cases {
        let move_result = agent.conn.move_pointer(&forged, 10, 10);
        assert!(
            matches!(move_result, Err(DesktopError::TargetMismatch(_))),
            "{label}: move_pointer should be a TargetMismatch, got {move_result:?}"
        );
        let type_result = agent.conn.type_text(&forged, "x");
        assert!(
            matches!(type_result, Err(DesktopError::TargetMismatch(_))),
            "{label}: type_text should be a TargetMismatch, got {type_result:?}"
        );
        let click_result = agent.conn.click(&forged, 1);
        assert!(
            matches!(click_result, Err(DesktopError::TargetMismatch(_))),
            "{label}: click should be a TargetMismatch, got {click_result:?}"
        );
    }

    let after = agent.observe().expect("observe after forged attempts");
    assert_eq!(after, baseline, "forged targets must not send any input");

    let report = agent.stop();
    assert!(report.is_clean(), "cleanup report: {report:?}");
}

#[test]
fn unsupported_character_is_rejected_before_any_key_is_sent() {
    let mut agent = rig();
    let before = agent.observe().expect("observe before");
    let error = agent
        .type_text("abcñ")
        .expect_err("non-ASCII input is out of stage 0 scope");
    assert!(matches!(error, DesktopError::UnsupportedCharacter('ñ')));
    let after = agent.observe().expect("observe after");
    assert_eq!(after, before, "no prefix of rejected text may be typed");
    let report = agent.stop();
    assert!(report.is_clean(), "cleanup report: {report:?}");
}

#[test]
fn cleanup_releases_owned_processes_auth_and_artifacts() {
    let mut agent = rig();
    let xvfb_pid = agent.session.xvfb_pid();
    let witness_pid = agent.witness_pid;
    let session_dir = agent.session.session_dir().to_path_buf();
    let auth_file = agent.session.auth_file().to_path_buf();
    let socket_path = agent.endpoint().socket_path.clone();
    let lock = lock_path(agent.session.display_number());

    let dir_mode = std::fs::metadata(&session_dir)
        .expect("session dir metadata")
        .permissions()
        .mode()
        & 0o777;
    let auth_mode = std::fs::metadata(&auth_file)
        .expect("auth file metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "private session dir must be 0700");
    assert_eq!(auth_mode, 0o600, "temporary Xauthority must be 0600");

    agent.type_text("cleanup").expect("type before cleanup");
    let report = agent.stop();

    assert!(report.is_clean(), "cleanup report: {report:?}");
    assert!(report.leftover_pids.is_empty());
    assert!(report.processes_terminated.contains(&witness_pid));
    assert!(
        report.processes_terminated.contains(&xvfb_pid)
            || report.processes_already_exited.contains(&xvfb_pid)
    );
    assert!(report.auth_file_removed);
    assert!(report.session_dir_removed);
    assert!(!proc_exists(witness_pid), "witness still alive");
    assert!(!proc_exists(xvfb_pid), "Xvfb still alive");
    assert!(!session_dir.exists(), "session dir still exists");
    assert!(!auth_file.exists(), "Xauthority still exists");
    assert!(!socket_path.exists(), "X socket still exists");
    assert!(!lock.exists(), "X lock still exists");
}

fn env_map(pid: u32) -> std::collections::HashMap<String, String> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).expect("read witness environ");
    raw.split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let text = String::from_utf8_lossy(entry).into_owned();
            match text.split_once('=') {
                Some((key, value)) => (key.to_string(), value.to_string()),
                None => (text, String::new()),
            }
        })
        .collect()
}

#[test]
fn witness_runs_with_sanitized_private_environment() {
    let agent = rig();
    let env = env_map(agent.witness_pid);
    let allowed = [
        "PATH",
        "DISPLAY",
        "XAUTHORITY",
        "HOME",
        "TMPDIR",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "LANG",
    ];
    for key in env.keys() {
        assert!(
            allowed.contains(&key.as_str()),
            "unexpected inherited variable in witness env: {key}"
        );
    }
    let expected_display = format!(":{}", agent.session.display_number());
    assert_eq!(
        env.get("DISPLAY").map(String::as_str),
        Some(expected_display.as_str())
    );
    assert_eq!(
        env.get("XAUTHORITY").map(String::as_str),
        Some(agent.session.auth_file().display().to_string().as_str())
    );
    let session_dir = agent.session.session_dir().display().to_string();
    assert!(env.get("HOME").is_some_and(|v| v.starts_with(&session_dir)));
    assert!(env
        .get("TMPDIR")
        .is_some_and(|v| v.starts_with(&session_dir)));
    assert!(env
        .get("XDG_RUNTIME_DIR")
        .is_some_and(|v| v.starts_with(&session_dir)));
    assert!(!env.contains_key("WAYLAND_DISPLAY"));
    assert!(!env.contains_key("WAYLAND_SOCKET"));
    assert!(!env.contains_key("DBUS_SESSION_BUS_ADDRESS"));
    assert!(!env.contains_key("XDG_SESSION_TYPE"));
    assert_ne!(agent.session.display_number(), 0);

    let report = agent.stop();
    assert!(report.is_clean(), "cleanup report: {report:?}");
}

#[test]
fn explicit_connection_refuses_display_zero_and_mismatched_socket() {
    let cookie = [7u8; 16];
    let default_display = agent_core::DisplayEndpoint::for_display(0, cookie);
    let result = desktop_linux::ExplicitConnection::connect_explicit(&default_display).err();
    assert!(
        matches!(result, Some(DesktopError::UnsafeEndpoint(_))),
        "display :0 must be refused, got {result:?}"
    );

    let mut mismatched = agent_core::DisplayEndpoint::for_display(12345, cookie);
    mismatched.socket_path = PathBuf::from("/tmp/not-the-declared-display.sock");
    let result = desktop_linux::ExplicitConnection::connect_explicit(&mismatched).err();
    assert!(
        matches!(result, Some(DesktopError::UnsafeEndpoint(_))),
        "mismatched endpoint must be refused, got {result:?}"
    );
}
