use agent_tools::{mcp, AgentServer};
use serde_json::{json, Value};
use session::SessionConfig;
use std::io::Cursor;

fn server() -> AgentServer {
    AgentServer::new("/nonexistent/witness", SessionConfig::default())
}

fn request(server: &mut AgentServer, message: Value) -> (Option<Value>, bool) {
    let line = serde_json::to_string(&message).unwrap();
    mcp::handle_message(server, &line)
}

#[test]
fn initialize_lists_tools_and_calls_capabilities() {
    let mut server = server();
    let (init, shutdown) = request(
        &mut server,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
    );
    assert!(!shutdown);
    let init = init.unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "control-maestro");
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );

    let (notification, shutdown) = request(
        &mut server,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    );
    assert!(notification.is_none());
    assert!(!shutdown);

    let (list, _) = request(
        &mut server,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    let tools = list.unwrap()["result"]["tools"].as_array().unwrap().clone();
    assert_eq!(tools.len(), 16);
    for name in [
        "open_session",
        "calibrate",
        "move_to",
        "move_path",
        "verify_pointer",
        "handoff_session",
    ] {
        assert!(
            tools.iter().any(|tool| tool["name"] == name),
            "missing tool {name}"
        );
    }
    let calibrate = tools
        .iter()
        .find(|tool| tool["name"] == "calibrate")
        .unwrap();
    assert_eq!(calibrate["inputSchema"]["required"], json!(["session"]));

    let (call, _) = request(
        &mut server,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"capabilities","arguments":{}}}),
    );
    let result = &call.unwrap()["result"];
    assert_eq!(result["isError"], false);
    assert_eq!(
        result["structuredContent"]["protocol"],
        "control-maestro-agent/2"
    );
    let text = result["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["modes"], json!(["private", "shared", "shared-host"]));
}

#[test]
fn tool_errors_are_structured_and_protocol_errors_are_jsonrpc() {
    let mut server = server();
    let (error, _) = request(
        &mut server,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"open_session","arguments":{"mode":"shared-host","consent":true}}}),
    );
    let result = &error.unwrap()["result"];
    assert_eq!(result["isError"], true);
    let error_text: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(error_text["code"], "host_unavailable");

    let (unknown_tool, _) = request(
        &mut server,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"fly","arguments":{}}}),
    );
    assert_eq!(unknown_tool.unwrap()["error"]["code"], -32602);

    let (unknown_method, _) = request(&mut server, json!({"jsonrpc":"2.0","id":3,"method":"nope"}));
    assert_eq!(unknown_method.unwrap()["error"]["code"], -32601);

    let (bad_arguments, _) = request(
        &mut server,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"capabilities","arguments":[1]}}),
    );
    assert_eq!(bad_arguments.unwrap()["error"]["code"], -32602);

    let (parse, shutdown) = mcp::handle_message(&mut server, "{not json");
    assert!(!shutdown);
    assert_eq!(parse.unwrap()["error"]["code"], -32700);
}

#[test]
fn run_loop_handles_messages_until_shutdown_tool() {
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"shutdown\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ping\"}\n"
    );
    let mut server = server();
    let mut output = Vec::new();
    mcp::run(&mut server, Cursor::new(input), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        3,
        "notification and post-shutdown request must not respond"
    );
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[1]["result"], json!({}));
    assert_eq!(lines[2]["result"]["isError"], false);
    assert_eq!(server.open_sessions(), 0);
}
