use agent_tools::AgentServer;
use serde_json::{json, Value};
use session::SessionConfig;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

const WITNESS_BIN: &str = env!("CARGO_BIN_EXE_witness");

fn test_config() -> SessionConfig {
    SessionConfig {
        startup_timeout: Duration::from_secs(10),
        ..Default::default()
    }
}

fn call(server: &mut AgentServer, request: Value) -> (Value, bool) {
    let line = serde_json::to_string(&request).expect("serialize request");
    server.handle_json(&line)
}

fn proc_exists(pid: u64) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn agent_controls_private_session_through_jsonl_tools() {
    let mut server = AgentServer::new(WITNESS_BIN, test_config());

    let (caps, _) = call(&mut server, json!({"id": "cap", "op": "capabilities"}));
    assert_eq!(caps["ok"], true);
    assert_eq!(caps["result"]["isolation"], "private-xvfb-only");

    let (open, _) = call(
        &mut server,
        json!({"id": 1, "op": "open_session", "label": "agent-demo"}),
    );
    assert_eq!(open["ok"], true, "open_session failed: {open}");
    let session = open["result"]["session"].as_str().unwrap().to_string();
    assert_eq!(session, "s1");
    assert_eq!(open["result"]["label"], "agent-demo");
    let display = open["result"]["display"].as_u64().unwrap();
    assert_ne!(display, 0);
    let window = open["result"]["target"]["window"].as_u64().unwrap();
    let witness_pid = open["result"]["witness_pid"].as_u64().unwrap();
    let xvfb_pid = open["result"]["xvfb_pid"].as_u64().unwrap();
    assert_eq!(open["result"]["initial"]["text"], "");
    assert_eq!(open["result"]["initial"]["clicks"], 0);
    assert_eq!(open["result"]["initial"]["focus"], window);
    let geo = &open["result"]["initial"]["geometry"];
    let origin_x = geo["x"].as_i64().unwrap();
    let origin_y = geo["y"].as_i64().unwrap();

    let (list, _) = call(&mut server, json!({"id": 2, "op": "list_sessions"}));
    assert_eq!(list["ok"], true);
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["result"]["sessions"][0]["session"], session);

    // Pointer move is window-relative and verified by the witness server.
    let (moved, _) = call(
        &mut server,
        json!({"id": 3, "op": "move_pointer", "session": session, "x": 120, "y": 140}),
    );
    assert_eq!(moved["ok"], true, "move failed: {moved}");
    assert_eq!(moved["result"]["pointer"]["x"], origin_x + 120);
    assert_eq!(moved["result"]["pointer"]["y"], origin_y + 140);

    // Type ASCII text and wait for exact witness evidence per character.
    let (typed, _) = call(
        &mut server,
        json!({"id": 4, "op": "type_text", "session": session, "text": "agente 123"}),
    );
    assert_eq!(typed["ok"], true, "type failed: {typed}");
    assert_eq!(typed["result"]["sent"], "agente 123");
    assert_eq!(typed["result"]["observed_text"], "agente 123");
    assert_eq!(typed["result"]["focus"], window);
    assert_eq!(typed["result"]["clicks"], 0);
    assert!(typed["result"]["rev"].as_u64().unwrap() > 0);

    // Click and observe the resulting state.
    let (clicked, _) = call(
        &mut server,
        json!({"id": 5, "op": "click", "session": session, "button": 1}),
    );
    assert_eq!(clicked["ok"], true, "click failed: {clicked}");
    assert_eq!(clicked["result"]["clicks"], 1);
    assert_eq!(clicked["result"]["focus"], window);

    let (observed, _) = call(
        &mut server,
        json!({"id": 6, "op": "observe", "session": session}),
    );
    assert_eq!(observed["ok"], true);
    assert_eq!(observed["result"]["text"], "agente 123");
    assert_eq!(observed["result"]["clicks"], 1);
    assert_eq!(observed["result"]["rev"], clicked["result"]["rev"]);
    let pointer_before_error = observed["result"]["pointer"].clone();
    let rev_before_error = observed["result"]["rev"].clone();

    // Non-ASCII input is rejected atomically (no partial prefix typed).
    let (bad_char, _) = call(
        &mut server,
        json!({"id": 7, "op": "type_text", "session": session, "text": "xñ"}),
    );
    assert_eq!(bad_char["ok"], false);
    assert_eq!(bad_char["error"]["code"], "unsupported_character");
    let (after_bad_char, _) = call(
        &mut server,
        json!({"id": 8, "op": "observe", "session": session}),
    );
    assert_eq!(after_bad_char["result"]["text"], "agente 123");
    assert_eq!(after_bad_char["result"]["rev"], rev_before_error);

    // Out-of-bounds pointer and invalid button fail without side effects.
    let (bad_pointer, _) = call(
        &mut server,
        json!({"id": 9, "op": "move_pointer", "session": session, "x": 10000, "y": 10}),
    );
    assert_eq!(bad_pointer["error"]["code"], "coordinate_out_of_bounds");
    let (bad_button, _) = call(
        &mut server,
        json!({"id": 10, "op": "click", "session": session, "button": 9}),
    );
    assert_eq!(bad_button["error"]["code"], "invalid_button");
    let (after_errors, _) = call(
        &mut server,
        json!({"id": 11, "op": "observe", "session": session}),
    );
    assert_eq!(after_errors["result"]["pointer"], pointer_before_error);
    assert_eq!(after_errors["result"]["clicks"], 1);
    assert_eq!(after_errors["result"]["text"], "agente 123");

    let (stats, _) = call(&mut server, json!({"id": 12, "op": "stats"}));
    assert_eq!(stats["result"]["open_sessions"], 1);
    assert!(stats["result"]["succeeded"].as_u64().unwrap() >= 9);
    assert!(stats["result"]["failed"].as_u64().unwrap() >= 3);

    // Stopping the session returns a clean report and makes the id unknown.
    let (stopped, _) = call(
        &mut server,
        json!({"id": 13, "op": "stop_session", "session": session}),
    );
    assert_eq!(stopped["ok"], true, "stop failed: {stopped}");
    assert_eq!(stopped["result"]["cleanup"]["clean"], true);
    assert_eq!(stopped["result"]["cleanup"]["leftover_pids"], json!([]));
    assert_eq!(stopped["result"]["cleanup"]["auth_file_removed"], true);
    assert_eq!(stopped["result"]["cleanup"]["session_dir_removed"], true);
    assert!(!proc_exists(witness_pid), "witness still alive");
    assert!(!proc_exists(xvfb_pid), "Xvfb still alive");
    assert!(!Path::new(&format!("/tmp/.X11-unix/X{display}")).exists());
    assert!(!Path::new(&format!("/tmp/.X{display}-lock")).exists());

    let (after_stop, _) = call(
        &mut server,
        json!({"id": 14, "op": "observe", "session": session}),
    );
    assert_eq!(after_stop["error"]["code"], "unknown_session");

    // Next session id does not reuse the stopped id; shutdown stops it.
    let (open2, _) = call(&mut server, json!({"id": 15, "op": "open_session"}));
    assert_eq!(open2["ok"], true, "second open failed: {open2}");
    assert_eq!(open2["result"]["session"], "s2");
    let witness2 = open2["result"]["witness_pid"].as_u64().unwrap();
    let xvfb2 = open2["result"]["xvfb_pid"].as_u64().unwrap();
    let display2 = open2["result"]["display"].as_u64().unwrap();
    let (shutdown, stop_signal) = call(&mut server, json!({"id": 16, "op": "shutdown"}));
    assert!(stop_signal);
    assert_eq!(shutdown["result"]["server_stopped"], true);
    assert_eq!(shutdown["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(shutdown["result"]["sessions"][0]["session"], "s2");
    assert_eq!(shutdown["result"]["sessions"][0]["cleanup"]["clean"], true);
    assert_eq!(server.open_sessions(), 0);
    assert!(!proc_exists(witness2));
    assert!(!proc_exists(xvfb2));
    assert!(!Path::new(&format!("/tmp/.X11-unix/X{display2}")).exists());
    assert!(!Path::new(&format!("/tmp/.X{display2}-lock")).exists());
}

#[test]
fn server_run_cleans_up_on_eof_and_enforces_session_limit() {
    let input = concat!(
        "{\"id\":1,\"op\":\"open_session\"}\n",
        "{\"id\":2,\"op\":\"observe\",\"session\":\"s1\"}\n",
        "{\"id\":3,\"op\":\"open_session\"}\n"
    );
    let mut server = AgentServer::new(WITNESS_BIN, test_config()).with_max_sessions(1);
    let mut output = Vec::new();
    server
        .run(Cursor::new(input), &mut output)
        .expect("server run until EOF");
    assert_eq!(server.open_sessions(), 0, "EOF must stop sessions");

    let text = String::from_utf8(output).expect("utf8 output");
    let responses: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON line"))
        .collect();
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["ok"], true);
    let witness_pid = responses[0]["result"]["witness_pid"].as_u64().unwrap();
    let xvfb_pid = responses[0]["result"]["xvfb_pid"].as_u64().unwrap();
    let display = responses[0]["result"]["display"].as_u64().unwrap();
    assert_eq!(responses[1]["ok"], true);
    assert_eq!(responses[1]["result"]["text"], "");
    assert_eq!(responses[2]["ok"], false);
    assert_eq!(responses[2]["error"]["code"], "session_limit");
    assert!(!proc_exists(witness_pid), "EOF left witness alive");
    assert!(!proc_exists(xvfb_pid), "EOF left Xvfb alive");
    assert!(!Path::new(&format!("/tmp/.X11-unix/X{display}")).exists());
    assert!(!Path::new(&format!("/tmp/.X{display}-lock")).exists());
}
