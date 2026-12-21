use desktop_linux::DesktopError;
use fixtures::harness::Rig;
use session::SessionConfig;
use std::path::{Path, PathBuf};
use std::time::Duration;

const WITNESS_BIN: &str = env!("CARGO_BIN_EXE_witness");

fn test_config() -> SessionConfig {
    SessionConfig {
        startup_timeout: Duration::from_secs(10),
        ..Default::default()
    }
}

fn proc_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn lost_private_session_never_reconnects_to_default_or_human_display() {
    let human = Rig::start(Path::new(WITNESS_BIN), &test_config()).expect("start human rig");
    let human_display = human.session.display_number();

    // Make the default display point at the simulated human server.  The
    // adapter child environment is sanitized, and the adapter itself takes an
    // explicit endpoint, so this value must never be used after the agent
    // session disappears.
    std::env::set_var("DISPLAY", format!(":{human_display}"));

    let mut agent = Rig::start(Path::new(WITNESS_BIN), &test_config()).expect("start agent rig");
    assert_ne!(agent.session.display_number(), human_display);

    agent.type_text("before-loss").expect("type before loss");
    let human_before = human.observe().expect("observe human before loss");
    let agent_before = agent.observe().expect("observe agent before loss");
    assert_eq!(agent_before.text, "before-loss");
    assert_eq!(agent_before.focus, agent.target.window);

    let agent_xvfb_pid = agent.session.xvfb_pid();
    let agent_witness_pid = agent.witness_pid;
    let agent_dir = agent.session.session_dir().to_path_buf();
    let agent_socket = agent.endpoint().socket_path.clone();
    let agent_lock = PathBuf::from(format!("/tmp/.X{}-lock", agent.session.display_number()));

    // Abruptly kill only the agent Xvfb, as if the private session crashed.
    agent
        .session
        .simulate_server_loss()
        .expect("kill agent Xvfb");

    // Every adapter operation now fails with SessionLost.  There is no
    // reconnection, retry against another display, or fallback to $DISPLAY.
    for attempt in 0..3 {
        let observed = agent.conn.observe_witness(&agent.target);
        assert!(
            matches!(observed, Err(DesktopError::SessionLost(_))),
            "observe attempt {attempt} after loss must be SessionLost, got {observed:?}"
        );
    }
    let moved = agent.move_pointer(10, 10);
    assert!(
        matches!(moved, Err(DesktopError::SessionLost(_))),
        "move after loss must be SessionLost, got {moved:?}"
    );
    let typed = agent.type_text("x");
    assert!(
        matches!(typed, Err(DesktopError::SessionLost(_))),
        "type after loss must be SessionLost, got {typed:?}"
    );
    let clicked = agent.click(1);
    assert!(
        matches!(clicked, Err(DesktopError::SessionLost(_))),
        "click after loss must be SessionLost, got {clicked:?}"
    );

    // The simulated human session and its witness are untouched: no crossed
    // events, no pointer/focus/text/revision change.
    let human_after = human.observe().expect("observe human after agent loss");
    assert_eq!(
        human_after, human_before,
        "human display changed while the agent session was lost"
    );

    // Cleanup still releases the remaining witness, stale display lock/socket
    // left by SIGKILL and the temporary auth/session directory.
    let report = agent.stop();
    assert!(report.is_clean(), "agent cleanup after loss: {report:?}");
    assert!(report.leftover_pids.is_empty());
    assert!(report.auth_file_removed);
    assert!(report.session_dir_removed);
    assert!(!proc_exists(agent_xvfb_pid), "agent Xvfb still exists");
    assert!(
        !proc_exists(agent_witness_pid),
        "agent witness still exists"
    );
    assert!(!agent_dir.exists(), "agent session dir still exists");
    assert!(!agent_socket.exists(), "agent X socket still exists");
    assert!(!agent_lock.exists(), "agent X lock still exists");

    // Human state is still identical after agent cleanup.
    assert_eq!(
        human.observe().expect("observe human after agent cleanup"),
        human_before
    );
    let human_report = human.stop();
    assert!(human_report.is_clean(), "human cleanup: {human_report:?}");
}
