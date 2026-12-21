use agent_tools::{AgentServer, SharedTarget};
use fixtures::harness::Rig;
use serde_json::{json, Value};
use session::SessionConfig;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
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
    Rig::start(Path::new(WITNESS_BIN), &test_config()).expect("start rig")
}

fn call(server: &mut AgentServer, request: Value) -> (Value, bool) {
    let line = serde_json::to_string(&request).expect("serialize request");
    server.handle_json(&line)
}

fn proc_exists(pid: u64) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn temp_path(label: &str) -> PathBuf {
    let suffix = agent_core::random_hex(6).expect("random suffix");
    std::env::temp_dir().join(format!(
        "control-maestro-{label}-{}-{suffix}.tmp",
        std::process::id()
    ))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect viewer");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    if let Some(body) = body {
        stream.write_all(body).unwrap();
    }
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let header_end = find_bytes(&response, b"\r\n\r\n").expect("HTTP header terminator");
    let head = String::from_utf8_lossy(&response[..header_end]);
    let body = response[header_end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("HTTP status");
    let mut parsed_headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            parsed_headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    (status, parsed_headers, body)
}

fn http_json(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, Value) {
    let (status, _headers, body) = http(addr, method, path, headers, body.map(str::as_bytes));
    let value: Value = serde_json::from_slice(&body).expect("JSON response");
    (status, value)
}

#[test]
fn shared_mode_requires_consent_and_preserves_external_display() {
    let human = rig();
    let human_before = human.observe().expect("human before");
    let shared = SharedTarget::new(
        human.session.endpoint().clone(),
        human.target.generation.clone(),
    );
    let mut server = AgentServer::new(WITNESS_BIN, test_config()).with_shared_target(shared);

    let (caps, _) = call(&mut server, json!({"id": 1, "op": "capabilities"}));
    assert_eq!(caps["result"]["shared_configured"], true);
    assert_eq!(
        caps["result"]["modes"],
        json!(["private", "shared", "shared-host"])
    );

    let (no_consent, _) = call(
        &mut server,
        json!({"id": 2, "op": "open_session", "mode": "shared"}),
    );
    assert_eq!(no_consent["ok"], false);
    assert_eq!(no_consent["error"]["code"], "consent_required");
    assert_eq!(server.open_sessions(), 0);

    let (bad_mode, _) = call(
        &mut server,
        json!({"id": 3, "op": "open_session", "mode": "teleport"}),
    );
    assert_eq!(bad_mode["error"]["code"], "invalid_request");

    let (open, _) = call(
        &mut server,
        json!({"id": 4, "op": "open_session", "mode": "shared", "consent": true, "label": "compartida"}),
    );
    assert_eq!(open["ok"], true, "open shared: {open}");
    let session = open["result"]["session"].as_str().unwrap().to_string();
    assert_eq!(session, "s1");
    assert_eq!(open["result"]["mode"], "shared");
    assert_eq!(open["result"]["external_session_preserved"], true);
    assert_eq!(open["result"]["xvfb_pid"], Value::Null);
    assert_eq!(open["result"]["display"], human.session.display_number());
    assert_eq!(open["result"]["control_state"], "active");
    assert_eq!(open["result"]["initial"]["text"], "");
    assert_eq!(
        human.observe().expect("human after open"),
        human_before,
        "opening a shared session must not touch the external desktop"
    );

    let (list, _) = call(&mut server, json!({"id": 5, "op": "list_sessions"}));
    assert_eq!(list["result"]["sessions"][0]["mode"], "shared");
    assert_eq!(
        list["result"]["sessions"][0]["external_session_preserved"],
        true
    );

    let origin_x = human_before.geometry.x as i64;
    let origin_y = human_before.geometry.y as i64;
    let (moved, _) = call(
        &mut server,
        json!({"id": 6, "op": "move_pointer", "session": session, "x": 130, "y": 90}),
    );
    assert_eq!(moved["ok"], true, "move shared: {moved}");
    assert_eq!(moved["result"]["pointer"]["x"], origin_x + 130);
    assert_eq!(moved["result"]["pointer"]["y"], origin_y + 90);
    let human_after_move = human.observe().expect("human after move");
    assert_eq!(
        human_after_move.pointer,
        (origin_x as i16 + 130, origin_y as i16 + 90),
        "shared mode moves the real pointer of the external display"
    );

    let (typed, _) = call(
        &mut server,
        json!({"id": 7, "op": "type_text", "session": session, "text": "remoto 123"}),
    );
    assert_eq!(typed["ok"], true, "type shared: {typed}");
    assert_eq!(typed["result"]["observed_text"], "remoto 123");
    let human_after_text = human.observe().expect("human after text");
    assert_eq!(human_after_text.text, "remoto 123");
    assert_eq!(human_after_text.focus, human.target.window);
    assert!(human_after_text.rev > human_before.rev);

    let (clicked, _) = call(
        &mut server,
        json!({"id": 8, "op": "click", "session": session, "button": 1}),
    );
    assert_eq!(clicked["ok"], true);
    assert_eq!(human.observe().expect("human after click").clicks, 1);

    let (bad, _) = call(
        &mut server,
        json!({"id": 9, "op": "type_text", "session": session, "text": "xñ"}),
    );
    assert_eq!(bad["error"]["code"], "unsupported_character");
    assert_eq!(
        human.observe().expect("human after bad char").text,
        "remoto 123"
    );

    // Stopping a shared session disconnects without killing the external one.
    let (stopped, _) = call(
        &mut server,
        json!({"id": 10, "op": "stop_session", "session": session}),
    );
    assert_eq!(stopped["ok"], true, "stop shared: {stopped}");
    assert_eq!(stopped["result"]["mode"], "shared");
    assert_eq!(stopped["result"]["external_session_preserved"], true);
    assert_eq!(stopped["result"]["cleanup"], Value::Null);
    assert_eq!(
        human.observe().expect("external alive after shared stop"),
        human.observe().expect("external alive after shared stop")
    );
    assert!(proc_exists(human.session.xvfb_pid() as u64));
    assert!(proc_exists(human.witness_pid as u64));

    let (after_stop, _) = call(
        &mut server,
        json!({"id": 11, "op": "observe", "session": session}),
    );
    assert_eq!(after_stop["error"]["code"], "unknown_session");

    // Only one shared session may be open at a time.
    let (open2, _) = call(
        &mut server,
        json!({"id": 12, "op": "open_session", "mode": "shared", "consent": true}),
    );
    assert_eq!(open2["ok"], true, "second shared open: {open2}");
    assert_eq!(open2["result"]["session"], "s2");
    let (in_use, _) = call(
        &mut server,
        json!({"id": 13, "op": "open_session", "mode": "shared", "consent": true}),
    );
    assert_eq!(in_use["error"]["code"], "shared_in_use");

    let (shutdown, stop) = call(&mut server, json!({"id": 14, "op": "shutdown"}));
    assert!(stop);
    assert_eq!(shutdown["result"]["sessions"][0]["mode"], "shared");
    assert_eq!(
        shutdown["result"]["sessions"][0]["external_session_preserved"],
        true
    );
    assert_eq!(shutdown["result"]["sessions"][0]["cleanup"], Value::Null);
    assert!(proc_exists(human.session.xvfb_pid() as u64));

    let human_final = human.observe().expect("human after server shutdown");
    assert_eq!(human_final.text, "remoto 123");
    let human_report = human.stop();
    assert!(human_report.is_clean());
}

#[test]
fn audit_pause_and_kill_files_control_the_agent() {
    let audit_path = temp_path("audit");
    let pause_path = temp_path("pause");
    let kill_path = temp_path("kill");
    for path in [&audit_path, &pause_path, &kill_path] {
        let _ = std::fs::remove_file(path);
    }

    let mut server = AgentServer::new(WITNESS_BIN, test_config())
        .with_audit_log(&audit_path)
        .expect("audit log")
        .with_pause_file(&pause_path)
        .with_kill_file(&kill_path);
    let mode = std::fs::metadata(&audit_path)
        .expect("audit metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "audit log must be 0600");

    let request_count = std::cell::Cell::new(0u64);
    let call_counted = |server: &mut AgentServer, request: Value| -> (Value, bool) {
        request_count.set(request_count.get() + 1);
        call(server, request)
    };

    let (open, _) = call_counted(
        &mut server,
        json!({"id": 1, "op": "open_session", "label": "privada-audit"}),
    );
    assert_eq!(open["ok"], true);
    let session = open["result"]["session"].as_str().unwrap().to_string();
    let witness_pid = open["result"]["witness_pid"].as_u64().unwrap();
    let xvfb_pid = open["result"]["xvfb_pid"].as_u64().unwrap();
    let display = open["result"]["display"].as_u64().unwrap();
    assert_eq!(open["result"]["mode"], "private");

    let (typed, _) = call_counted(
        &mut server,
        json!({"id": 2, "op": "type_text", "session": session, "text": "secreto-audit-123"}),
    );
    assert_eq!(typed["ok"], true);

    // User pause file blocks agent input but not observation.
    std::fs::write(&pause_path, b"1").unwrap();
    let (blocked, _) = call_counted(
        &mut server,
        json!({"id": 3, "op": "type_text", "session": session, "text": "no-debe"}),
    );
    assert_eq!(blocked["error"]["code"], "paused_by_user");
    let (blocked_move, _) = call_counted(
        &mut server,
        json!({"id": 4, "op": "move_pointer", "session": session, "x": 10, "y": 10}),
    );
    assert_eq!(blocked_move["error"]["code"], "paused_by_user");
    let (observed, _) = call_counted(
        &mut server,
        json!({"id": 5, "op": "observe", "session": session}),
    );
    assert_eq!(observed["ok"], true);
    assert_eq!(observed["result"]["text"], "secreto-audit-123");
    std::fs::remove_file(&pause_path).unwrap();

    let (typed2, _) = call_counted(
        &mut server,
        json!({"id": 6, "op": "type_text", "session": session, "text": " ok"}),
    );
    assert_eq!(typed2["ok"], true);
    assert_eq!(typed2["result"]["observed_text"], "secreto-audit-123 ok");

    // Agent-initiated pause/resume.
    let (paused, _) = call_counted(
        &mut server,
        json!({"id": 7, "op": "pause_session", "session": session}),
    );
    assert_eq!(paused["result"]["control_state"], "paused");
    let (paused_input, _) = call_counted(
        &mut server,
        json!({"id": 8, "op": "type_text", "session": session, "text": "x"}),
    );
    assert_eq!(paused_input["error"]["code"], "session_paused");
    let (resumed, _) = call_counted(
        &mut server,
        json!({"id": 9, "op": "resume_session", "session": session}),
    );
    assert_eq!(resumed["result"]["control_state"], "active");

    // Handoff requires the viewer/operator channel.
    let (no_handoff, _) = call_counted(
        &mut server,
        json!({"id": 10, "op": "handoff_session", "session": session}),
    );
    assert_eq!(no_handoff["error"]["code"], "handoff_unavailable");

    // Verify audit content: metadata only, no typed text or labels/content.
    let audit_text = std::fs::read_to_string(&audit_path).expect("read audit");
    assert!(!audit_text.contains("secreto-audit-123"));
    assert!(!audit_text.contains("no-debe"));
    assert!(!audit_text.contains("privada-audit"));
    assert!(!audit_text.contains("\"text\""));
    assert!(!audit_text.contains("params"));
    let entries: Vec<Value> = audit_text
        .lines()
        .map(|line| serde_json::from_str(line).expect("audit JSON line"))
        .collect();
    assert_eq!(entries.len() as u64, request_count.get());
    assert!(entries.iter().all(|entry| {
        entry.get("ts_ms").is_some()
            && entry.get("latency_us").is_some()
            && entry.get("request_bytes").is_some()
            && entry.get("response_bytes").is_some()
            && entry.get("op").is_some()
            && entry.get("ok").is_some()
    }));
    let paused_entry = entries
        .iter()
        .find(|entry| entry["error_code"] == "paused_by_user")
        .expect("paused audit entry");
    assert_eq!(paused_entry["op"], "type_text");
    assert_eq!(paused_entry["session"], session);
    assert_eq!(paused_entry["mode"], "private");
    assert_eq!(paused_entry["ok"], false);

    // Out-of-band kill file stops sessions and terminates the server loop.
    std::fs::write(&kill_path, b"1").unwrap();
    let (killed, shutdown) = call_counted(
        &mut server,
        json!({"id": 11, "op": "observe", "session": session}),
    );
    assert!(shutdown);
    assert_eq!(killed["error"]["code"], "emergency_stop");
    assert_eq!(server.open_sessions(), 0);
    assert!(!proc_exists(witness_pid), "kill file left witness alive");
    assert!(!proc_exists(xvfb_pid), "kill file left Xvfb alive");
    assert!(!Path::new(&format!("/tmp/.X11-unix/X{display}")).exists());
    assert!(!Path::new(&format!("/tmp/.X{display}-lock")).exists());

    let audit_after = std::fs::read_to_string(&audit_path).expect("read audit");
    let last: Value =
        serde_json::from_str(audit_after.lines().last().expect("last audit line")).unwrap();
    assert_eq!(last["error_code"], "emergency_stop");
    assert_eq!(last["ok"], false);

    let _ = std::fs::remove_file(&audit_path);
    let _ = std::fs::remove_file(&pause_path);
    let _ = std::fs::remove_file(&kill_path);
}

#[test]
fn viewer_is_read_only_and_operator_handoff_returns_control() {
    let human = rig();
    let human_before = human.observe().expect("human before");
    let shared = SharedTarget::new(
        human.session.endpoint().clone(),
        human.target.generation.clone(),
    );
    let mut server = AgentServer::new(WITNESS_BIN, test_config()).with_shared_target(shared);
    let mut viewer = server.start_viewer(0).expect("start viewer");
    let addr = viewer.local_addr();
    assert!(addr.ip().is_loopback());
    let operator_token = viewer.operator_token().to_string();

    let (caps, _) = call(&mut server, json!({"id": 1, "op": "capabilities"}));
    assert_eq!(caps["result"]["handoff_available"], true);

    let (status, headers, html) = http(addr, "GET", "/", &[], None);
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("text/html"));
    assert!(String::from_utf8_lossy(&html).contains("SOLO LECTURA"));

    let (open, _) = call(
        &mut server,
        json!({"id": 2, "op": "open_session", "mode": "shared", "consent": true}),
    );
    assert_eq!(open["ok"], true, "open shared: {open}");
    let session = open["result"]["session"].as_str().unwrap().to_string();

    let (status, sessions) = http_json(addr, "GET", "/api/sessions", &[], None);
    assert_eq!(status, 200);
    assert_eq!(sessions["read_only"], true);
    assert_eq!(sessions["sessions"][0]["session"], session);
    assert_eq!(sessions["sessions"][0]["mode"], "shared");
    assert_eq!(sessions["sessions"][0]["control_state"], "active");
    assert!(!sessions.to_string().contains(&operator_token));
    assert!(!sessions.to_string().contains("cookie"));

    let (status, state) = http_json(
        addr,
        "GET",
        &format!("/api/state?session={session}"),
        &[],
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(state["read_only"], true);
    assert_eq!(state["control_state"], "active");
    assert_eq!(state["mode"], "shared");
    assert_eq!(state["mode"], "shared");
    assert_eq!(state["state"]["text"], "");

    let origin_x = human_before.geometry.x as i64;
    let origin_y = human_before.geometry.y as i64;

    // Read-only frame capture: real BMP of the witness window with pointer marker.
    let (status, headers, bmp) = http(
        addr,
        "GET",
        &format!("/frame.bmp?session={session}"),
        &[],
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "image/bmp");
    assert_eq!(&bmp[0..2], b"BM");
    let width = u32::from_le_bytes([bmp[18], bmp[19], bmp[20], bmp[21]]);
    let height = u32::from_le_bytes([bmp[22], bmp[23], bmp[24], bmp[25]]);
    assert_eq!(width, u32::from(human_before.geometry.width));
    assert_eq!(height, u32::from(human_before.geometry.height));
    let file_size = u32::from_le_bytes([bmp[2], bmp[3], bmp[4], bmp[5]]) as usize;
    assert_eq!(file_size, bmp.len());

    // Operator input is refused while the agent still has control.
    let (status, refused) = http_json(
        addr,
        "POST",
        &format!("/operator/input?session={session}"),
        &[("X-Operator-Token", operator_token.as_str())],
        Some(r#"{"type":"move","x":140,"y":100}"#),
    );
    assert_eq!(status, 409);
    assert_eq!(refused["error"], "not_in_handoff");

    // Agent explicitly hands control to the human operator.
    let (handoff, _) = call(
        &mut server,
        json!({"id": 3, "op": "handoff_session", "session": session}),
    );
    assert_eq!(handoff["ok"], true, "handoff: {handoff}");
    assert_eq!(handoff["result"]["control_state"], "handoff");
    assert_eq!(handoff["result"]["awaiting_human"], true);
    assert!(!handoff.to_string().contains(&operator_token));

    // Agent input is blocked while handoff is active; observation still works.
    let (agent_blocked, _) = call(
        &mut server,
        json!({"id": 4, "op": "move_pointer", "session": session, "x": 10, "y": 10}),
    );
    assert_eq!(agent_blocked["error"]["code"], "awaiting_human");
    let (agent_type, _) = call(
        &mut server,
        json!({"id": 5, "op": "type_text", "session": session, "text": "x"}),
    );
    assert_eq!(agent_type["error"]["code"], "awaiting_human");
    let (handoff_state, _) = call(
        &mut server,
        json!({"id": 6, "op": "observe", "session": session}),
    );
    assert_eq!(handoff_state["result"]["control_state"], "handoff");
    assert_eq!(
        human.observe().expect("human unchanged at handoff"),
        human_before
    );

    // Unauthorized operator requests do not send input.
    let (status, unauthorized) = http_json(
        addr,
        "POST",
        &format!("/operator/input?session={session}"),
        &[("X-Operator-Token", "wrong-token")],
        Some(r#"{"type":"move","x":140,"y":100}"#),
    );
    assert_eq!(status, 403);
    assert_eq!(unauthorized["ok"], false);
    assert_eq!(
        human.observe().expect("human unchanged after 403"),
        human_before
    );

    // Authorized operator moves the external pointer, clicks and types.
    let (status, moved) = http_json(
        addr,
        "POST",
        &format!("/operator/input?session={session}"),
        &[("X-Operator-Token", operator_token.as_str())],
        Some(r#"{"type":"move","x":140,"y":100}"#),
    );
    assert_eq!(status, 200, "operator move: {moved}");
    assert_eq!(moved["result"]["pointer"]["x"], origin_x + 140);
    assert_eq!(moved["result"]["pointer"]["y"], origin_y + 100);
    let human_moved = human.observe().expect("human after operator move");
    assert_eq!(
        human_moved.pointer,
        ((origin_x + 140) as i16, (origin_y + 100) as i16)
    );

    let (status, clicked) = http_json(
        addr,
        "POST",
        &format!("/operator/input?session={session}"),
        &[("X-Operator-Token", operator_token.as_str())],
        Some(r#"{"type":"click","button":1}"#),
    );
    assert_eq!(status, 200, "operator click: {clicked}");
    assert_eq!(
        human.observe().expect("human after operator click").clicks,
        1
    );

    let (status, typed) = http_json(
        addr,
        "POST",
        &format!("/operator/input?session={session}"),
        &[("X-Operator-Token", operator_token.as_str())],
        Some(r#"{"type":"text","text":"humano remoto"}"#),
    );
    assert_eq!(status, 200, "operator text: {typed}");
    let human_typed = human.observe().expect("human after operator text");
    assert_eq!(human_typed.text, "humano remoto");
    assert!(human_typed.rev > human_before.rev);

    let (status, bad_text) = http_json(
        addr,
        "POST",
        &format!("/operator/input?session={session}"),
        &[("X-Operator-Token", operator_token.as_str())],
        Some(r#"{"type":"text","text":"ñ"}"#),
    );
    assert_eq!(status, 400);
    assert_eq!(bad_text["error"], "invalid_text");
    assert_eq!(
        human.observe().expect("human after bad text").text,
        "humano remoto"
    );

    // Non-operator POST routes never inject input.
    let (status, _headers, _body) = http(
        addr,
        "POST",
        &format!("/move_pointer?session={session}"),
        &[],
        Some(b"{}"),
    );
    assert_eq!(status, 404);

    // Operator release requires the token and returns control to the agent.
    let (status, bad_release) = http_json(
        addr,
        "POST",
        &format!("/operator/release?session={session}"),
        &[("X-Operator-Token", "wrong-token")],
        Some("{}"),
    );
    assert_eq!(status, 403);
    assert_eq!(bad_release["ok"], false);

    let (status, released) = http_json(
        addr,
        "POST",
        &format!("/operator/release?session={session}"),
        &[("X-Operator-Token", operator_token.as_str())],
        Some("{}"),
    );
    assert_eq!(status, 200, "release: {released}");
    assert_eq!(released["control_state"], "active");

    // Operator page requires the token.
    let (status, _, body) = http(addr, "GET", "/operator?token=wrong", &[], None);
    assert_eq!(status, 403);
    assert!(!body.starts_with(b"<!doctype"));
    let (status, _, body) = http(
        addr,
        "GET",
        &format!("/operator?token={operator_token}"),
        &[],
        None,
    );
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("OPERADOR HUMANO"));

    // Agent can act again after handoff release.
    let (resumed, _) = call(
        &mut server,
        json!({"id": 7, "op": "type_text", "session": session, "text": " y agente"}),
    );
    assert_eq!(resumed["ok"], true, "agent after release: {resumed}");
    assert_eq!(resumed["result"]["observed_text"], "humano remoto y agente");
    assert_eq!(
        human.observe().expect("human after agent resumed").text,
        "humano remoto y agente"
    );

    let (stopped, _) = call(
        &mut server,
        json!({"id": 8, "op": "stop_session", "session": session}),
    );
    assert_eq!(stopped["result"]["external_session_preserved"], true);
    let (status, gone) = http_json(
        addr,
        "GET",
        &format!("/api/state?session={session}"),
        &[],
        None,
    );
    assert_eq!(status, 404);
    assert_eq!(gone["error"], "unknown_session");
    let (status, _, _) = http(
        addr,
        "GET",
        &format!("/frame.bmp?session={session}"),
        &[],
        None,
    );
    assert_eq!(status, 404);

    viewer.shutdown();
    assert_eq!(
        human
            .observe()
            .expect("human alive after viewer/agent stop")
            .text,
        "humano remoto y agente"
    );
    let human_report = human.stop();
    assert!(human_report.is_clean());
}
