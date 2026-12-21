//! Minimal MCP (Model Context Protocol) server over stdio JSON-RPC 2.0.
//!
//! It wraps the existing [`AgentServer`] tool plane so external MCP clients
//! can initialize, list tools and call them.  The fast local loop, video data
//! plane and pointer calibration stay inside the host daemon; MCP is only the
//! control plane for high-level agents.

use crate::AgentServer;
use serde_json::{json, Map, Value};
use std::io::{self, BufRead, Write};

const DEFAULT_PROTOCOL: &str = "2024-11-05";

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

pub fn tool_definitions() -> Vec<Value> {
    let session = json!({"session": {"type": "string", "description": "Session id (s1, s2...)"}});
    vec![
        json!({
            "name": "capabilities",
            "description": "Describe protocol, available modes, limits and configuration.",
            "inputSchema": object_schema(json!({}), &[])
        }),
        json!({
            "name": "list_sessions",
            "description": "List open sessions with mode, target, screen and control state.",
            "inputSchema": object_schema(json!({}), &[])
        }),
        json!({
            "name": "open_session",
            "description": "Open a session. mode private (default), shared (testigo X11) or shared-host (escritorio real KDE; requires consent:true and server --shared-host).",
            "inputSchema": object_schema(json!({
                "label": {"type": "string"},
                "mode": {"type": "string", "enum": ["private", "shared", "shared-host"]},
                "consent": {"type": "boolean", "description": "Explicit consent for shared/shared-host"}
            }), &[])
        }),
        json!({
            "name": "observe",
            "description": "Read current observation/control state without sending input.",
            "inputSchema": object_schema(json!({"session": session["session"]}), &["session"])
        }),
        json!({
            "name": "calibrate",
            "description": "Run the pointer calibration event (shared-host): reaches an anchor, runs irregular probes and measures real gain/RMSE.",
            "inputSchema": object_schema(json!({
                "session": session["session"],
                "anchor_x": {"type": "integer", "minimum": 0, "maximum": 65535},
                "anchor_y": {"type": "integer", "minimum": 0, "maximum": 65535}
            }), &["session"])
        }),
        json!({
            "name": "move_by",
            "description": "Move the real pointer relatively (shared-host). For smooth/calibrated paths prefer move_to/move_path.",
            "inputSchema": object_schema(json!({
                "session": session["session"], "dx": {"type": "integer"}, "dy": {"type": "integer"}
            }), &["session", "dx", "dy"])
        }),
        json!({
            "name": "move_to",
            "description": "Move to absolute screen pixel with calibrated dead-reckoning (shared-host). One call, no capture in hot path.",
            "inputSchema": object_schema(json!({
                "session": session["session"],
                "x": {"type": "integer", "minimum": 0, "maximum": 65535},
                "y": {"type": "integer", "minimum": 0, "maximum": 65535}
            }), &["session", "x", "y"])
        }),
        json!({
            "name": "move_path",
            "description": "Execute an irregular absolute waypoint path locally (shared-host), batched without per-waypoint round-trips.",
            "inputSchema": object_schema(json!({
                "session": session["session"],
                "points": {"type": "array", "minItems": 1, "maxItems": 512, "items": {
                    "type": "object",
                    "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}},
                    "required": ["x", "y"], "additionalProperties": false
                }}
            }), &["session", "points"])
        }),
        json!({
            "name": "verify_pointer",
            "description": "Observe the real pointer and return expected vs observed position and error in pixels (shared-host).",
            "inputSchema": object_schema(json!({"session": session["session"]}), &["session"])
        }),
        json!({
            "name": "click",
            "description": "Click a mouse button (1 left, 2 right, 3 middle) on the session target/host pointer.",
            "inputSchema": object_schema(json!({
                "session": session["session"], "button": {"type": "integer", "minimum": 1, "maximum": 5}
            }), &["session", "button"])
        }),
        json!({
            "name": "type_text",
            "description": "Type ASCII text into the session target (witness or real host). Validates the whole string before sending input.",
            "inputSchema": object_schema(json!({
                "session": session["session"], "text": {"type": "string", "maxLength": 4096}
            }), &["session", "text"])
        }),
        json!({
            "name": "pause_session",
            "description": "Pause agent input for a session (observe/cleanup keep working).",
            "inputSchema": object_schema(json!({"session": session["session"]}), &["session"])
        }),
        json!({
            "name": "resume_session",
            "description": "Resume agent input after a pause; refused while a human handoff is active.",
            "inputSchema": object_schema(json!({"session": session["session"]}), &["session"])
        }),
        json!({
            "name": "handoff_session",
            "description": "Suspend agent input and require a human operator (e.g. CAPTCHA/verification) to release control remotely. No automated CAPTCHA solving.",
            "inputSchema": object_schema(json!({"session": session["session"]}), &["session"])
        }),
        json!({
            "name": "stop_session",
            "description": "Stop a session and return cleanup or external-session-preserved evidence.",
            "inputSchema": object_schema(json!({"session": session["session"]}), &["session"])
        }),
        json!({
            "name": "shutdown",
            "description": "Stop all sessions and terminate the MCP server loop.",
            "inputSchema": object_schema(json!({}), &[])
        }),
    ]
}

fn internal_op(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "capabilities" => "capabilities",
        "list_sessions" => "list_sessions",
        "open_session" => "open_session",
        "observe" => "observe",
        "calibrate" => "calibrate",
        "move_by" => "move_by",
        "move_to" => "move_to",
        "move_path" => "move_path",
        "verify_pointer" => "verify_pointer",
        "click" => "click",
        "type_text" => "type_text",
        "pause_session" => "pause_session",
        "resume_session" => "resume_session",
        "handoff_session" => "handoff_session",
        "stop_session" => "stop_session",
        "shutdown" => "shutdown",
        _ => return None,
    })
}

fn call_tool(server: &mut AgentServer, params: &Value) -> Result<(Value, bool), (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "Invalid params: missing tool name".to_string()))?;
    let op = internal_op(name).ok_or((-32602, format!("Unknown tool: {name}")))?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut object: Map<String, Value> = match arguments {
        Value::Object(map) => map,
        Value::Null => Map::new(),
        _ => {
            return Err((
                -32602,
                "Invalid params: arguments must be an object".to_string(),
            ))
        }
    };
    object.insert("op".to_string(), json!(op));
    object.insert("id".to_string(), json!("mcp"));
    let line = serde_json::to_string(&Value::Object(object))
        .map_err(|error| (-32603, format!("Internal error: {error}")))?;
    let (response, shutdown) = server.handle_json(&line);
    if response.get("ok").and_then(Value::as_bool) == Some(true) {
        let result = response.get("result").cloned().unwrap_or(Value::Null);
        let text = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
        Ok((
            json!({
                "content": [{"type": "text", "text": text}],
                "structuredContent": result,
                "isError": false
            }),
            shutdown,
        ))
    } else {
        let error = response
            .get("error")
            .cloned()
            .unwrap_or_else(|| json!({"code": "internal_error", "message": "no detail"}));
        let text = serde_json::to_string(&error).unwrap_or_else(|_| "{}".to_string());
        Ok((
            json!({
                "content": [{"type": "text", "text": text}],
                "isError": true
            }),
            shutdown,
        ))
    }
}

/// Handle one MCP JSON-RPC line. Returns optional response (None for
/// notifications) and whether the server should stop after it.
pub fn handle_message(server: &mut AgentServer, line: &str) -> (Option<Value>, bool) {
    let request: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return (
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32700, "message": format!("Parse error: {error}")}
                })),
                false,
            );
        }
    };
    let id = request.get("id").cloned();
    let Some(id) = id else {
        // Notification: no JSON-RPC response.
        return (None, false);
    };
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let outcome = match method {
        "initialize" => {
            let protocol = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL);
            Ok((
                json!({
                    "protocolVersion": protocol,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "control-maestro", "version": env!("CARGO_PKG_VERSION")}
                }),
                false,
            ))
        }
        "ping" => Ok((json!({}), false)),
        "tools/list" => Ok((json!({"tools": tool_definitions()}), false)),
        "tools/call" => call_tool(server, &params),
        other => Err((-32601, format!("Method not found: {other}"))),
    };
    match outcome {
        Ok((result, shutdown)) => (
            Some(json!({"jsonrpc": "2.0", "id": id, "result": result})),
            shutdown,
        ),
        Err((code, message)) => (
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": code, "message": message}
            })),
            false,
        ),
    }
}

/// Serve newline-delimited JSON-RPC MCP messages until EOF or shutdown tool.
pub fn run<R: BufRead, W: Write>(
    server: &mut AgentServer,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (response, shutdown) = handle_message(server, trimmed);
        if let Some(response) = response {
            serde_json::to_writer(&mut writer, &response)
                .map_err(|error| io::Error::other(error.to_string()))?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        if shutdown {
            break;
        }
    }
    Ok(())
}
