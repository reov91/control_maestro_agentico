use agent_tools::{AgentServer, PROTOCOL};
use desktop_linux::DesktopError;
use serde_json::{json, Value};
use session::SessionConfig;

fn server() -> AgentServer {
    AgentServer::new("/nonexistent/witness", SessionConfig::default())
}

fn call(server: &mut AgentServer, line: &str) -> (Value, bool) {
    server.handle_json(line)
}

#[test]
fn capabilities_describe_protocol_without_opening_sessions() {
    let mut server = server();
    let (response, shutdown) = call(&mut server, r#"{"id":"cap","op":"capabilities"}"#);
    assert!(!shutdown);
    assert_eq!(response["id"], "cap");
    assert_eq!(response["ok"], true);
    assert_eq!(response["result"]["protocol"], PROTOCOL);
    assert_eq!(response["result"]["isolation"], "private-xvfb-only");
    assert_eq!(response["result"]["transport"], "stdio-jsonl");
    let ops = response["result"]["ops"].as_array().expect("ops array");
    assert!(ops.iter().any(|op| op == "open_session"));
    assert!(ops.iter().any(|op| op == "type_text"));
    assert!(ops.iter().any(|op| op == "shutdown"));
    assert_eq!(response["result"]["limits"]["max_text_chars"], 4096);
    assert_eq!(
        response["result"]["human_verification"]["mode"],
        "handoff-only"
    );
    assert_eq!(
        response["result"]["human_verification"]["automated_solving"],
        false
    );
    assert_eq!(
        response["result"]["human_verification"]["anti_bot_evasion"],
        false
    );
    assert_eq!(server.open_sessions(), 0);
}

#[test]
fn malformed_and_unknown_requests_return_stable_error_codes() {
    let mut server = server();

    let (bad_json, _) = call(&mut server, "{not json");
    assert_eq!(bad_json["id"], Value::Null);
    assert_eq!(bad_json["ok"], false);
    assert_eq!(bad_json["error"]["code"], "invalid_request");

    let (missing_op, _) = call(&mut server, r#"{"id":7}"#);
    assert_eq!(missing_op["id"], 7);
    assert_eq!(missing_op["error"]["code"], "invalid_request");

    let (unknown_op, _) = call(&mut server, r#"{"id":8,"op":"fly"}"#);
    assert_eq!(unknown_op["id"], 8);
    assert_eq!(unknown_op["ok"], false);
    assert_eq!(unknown_op["error"]["code"], "unknown_operation");

    let (unknown_session, _) = call(&mut server, r#"{"id":9,"op":"observe","session":"s99"}"#);
    assert_eq!(unknown_session["error"]["code"], "unknown_session");

    let (missing_param, _) = call(
        &mut server,
        r#"{"id":10,"op":"move_pointer","session":"s1"}"#,
    );
    assert_eq!(missing_param["error"]["code"], "invalid_request");

    let (wrong_type, _) = call(
        &mut server,
        r#"{"id":11,"op":"move_pointer","session":"s1","x":"10","y":20}"#,
    );
    assert_eq!(wrong_type["error"]["code"], "invalid_request");

    let (extra_field, _) = call(
        &mut server,
        r#"{"id":12,"op":"click","session":"s1","button":1,"force":true}"#,
    );
    assert_eq!(extra_field["error"]["code"], "invalid_request");

    let (too_large, _) = call(
        &mut server,
        &format!(
            r#"{{"id":13,"op":"capabilities","pad":"{}"}}"#,
            "x".repeat(70_000)
        ),
    );
    assert_eq!(too_large["id"], 13);
    assert_eq!(too_large["error"]["code"], "request_too_large");
}

#[test]
fn stats_and_shutdown_are_consistent_and_idempotent() {
    let mut server = server();
    let (before, _) = call(&mut server, r#"{"id":1,"op":"stats"}"#);
    assert_eq!(before["result"]["requests"], 1);
    assert_eq!(before["result"]["succeeded"], 1);
    assert_eq!(before["result"]["failed"], 0);
    assert_eq!(before["result"]["open_sessions"], 0);

    let _ = call(&mut server, r#"{"id":2,"op":"nope"}"#);
    let (stats, _) = call(&mut server, r#"{"id":3,"op":"stats"}"#);
    assert_eq!(stats["result"]["requests"], 3);
    assert_eq!(stats["result"]["succeeded"], 2);
    assert_eq!(stats["result"]["failed"], 1);

    let (shutdown, stop) = call(&mut server, r#"{"id":4,"op":"shutdown"}"#);
    assert!(stop);
    assert_eq!(shutdown["ok"], true);
    assert_eq!(shutdown["result"]["server_stopped"], true);
    assert_eq!(shutdown["result"]["sessions"], json!([]));
    assert_eq!(server.open_sessions(), 0);
}

#[test]
fn desktop_errors_map_to_stable_tool_codes() {
    let cases = [
        (DesktopError::SessionLost("gone".into()), "session_lost"),
        (
            DesktopError::TargetMismatch("wrong".into()),
            "target_mismatch",
        ),
        (DesktopError::TargetGone("gone".into()), "target_gone"),
        (
            DesktopError::CoordinateOutOfBounds("outside".into()),
            "coordinate_out_of_bounds",
        ),
        (
            DesktopError::UnsupportedCharacter('ñ'),
            "unsupported_character",
        ),
        (DesktopError::InvalidButton(9), "invalid_button"),
        (
            DesktopError::EvidenceTimeout {
                expected: "a".into(),
                observed: "b".into(),
                waited: std::time::Duration::from_millis(1),
            },
            "evidence_timeout",
        ),
    ];
    for (error, code) in cases {
        let tool_error: agent_tools::ToolError = error.into();
        assert_eq!(tool_error.code, code);
    }
}

#[test]
fn shared_host_mode_requires_enable_and_consent() {
    let mut server = server();
    let (no_consent, _) = call(
        &mut server,
        r#"{"id":1,"op":"open_session","mode":"shared-host"}"#,
    );
    assert_eq!(no_consent["error"]["code"], "consent_required");
    let (disabled, _) = call(
        &mut server,
        r#"{"id":2,"op":"open_session","mode":"shared-host","consent":true}"#,
    );
    assert_eq!(disabled["error"]["code"], "host_unavailable");
    let (move_by, _) = call(
        &mut server,
        r#"{"id":3,"op":"move_by","session":"s1","dx":10,"dy":10}"#,
    );
    assert_eq!(move_by["error"]["code"], "unknown_session");
}
