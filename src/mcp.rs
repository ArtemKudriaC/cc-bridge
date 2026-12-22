//! A minimal MCP server: JSON-RPC 2.0, one message per line on stdin and stdout.
//!
//! Only this module writes to stdout. Tool calls run on their own threads, so a slow cancel or
//! diff does not hold up a ping.

use std::io::{BufRead, Read, Write};
use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::claude::PERMISSION_MODES;
use crate::error::{Error, Result, invalid};
use crate::service::Service;

/// Newest first. 2025-03-26 is left out because it requires JSON-RPC batches.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2024-11-05"];
const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

const INSTRUCTIONS: &str = "Runs Claude Code sessions in the background. dispatch_task returns at \
once; call get_task_status with wait_seconds=45, which answers as \
soon as the run ends, until the status is succeeded, failed or cancelled. \
Review the diff yourself before you trust the result, then resume_task to ask for fixes and \
cleanup_task when the work is merged or dropped. For a session that is already open in Claude \
Desktop or a terminal: discover_sessions, get_session_status, then send_to_session.";

type Reply = Option<Value>;

#[derive(Debug)]
pub enum Action {
    Reply(Value),
    Call { id: Value, tool: String, arguments: Value },
    Nothing,
}

fn success(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn failure(id: &Value, code: i32, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

/// Decides what one incoming line asks for. Pure, so the protocol can be tested without a process.
pub fn interpret(line: &[u8]) -> Action {
    let Ok(message) = serde_json::from_slice::<Value>(line) else {
        return Action::Reply(failure(&Value::Null, -32700, "Parse error: not valid JSON"));
    };
    let id = message.get("id").cloned();
    let valid_id = matches!(id, None | Some(Value::String(_) | Value::Number(_)));
    let Some(method) =
        message["method"].as_str().filter(|_| message["jsonrpc"] == "2.0" && valid_id)
    else {
        // An answer to a request of ours; we never send any.
        if valid_id && id.is_some() && (message.get("result").or(message.get("error"))).is_some() {
            return Action::Nothing;
        }
        let id = id.filter(|_| valid_id).unwrap_or(Value::Null);
        return Action::Reply(failure(&id, -32600, "Invalid Request"));
    };
    // Without an id it is a notification, and those are never answered.
    let Some(id) = id else {
        return Action::Nothing;
    };
    let params = &message["params"];
    Action::Reply(match method {
        "initialize" => {
            let Some(wanted) = params["protocolVersion"].as_str() else {
                return Action::Reply(failure(&id, -32602, "protocolVersion is required"));
            };
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == wanted);
            success(
                &id,
                json!({
                    "protocolVersion": version.unwrap_or(&PROTOCOL_VERSIONS[0]),
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "cc-bridge", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => success(&id, json!({})),
        "tools/list" => success(&id, json!({"tools": tools()})),
        "tools/call" => {
            let tool = params["name"].as_str().unwrap_or_default();
            let arguments = match &params["arguments"] {
                Value::Null => json!({}),
                other => other.clone(),
            };
            if !tools().iter().any(|t| t["name"] == tool) {
                failure(&id, -32602, format!("Unknown tool: {tool:?}"))
            } else if !arguments.is_object() {
                failure(&id, -32602, "arguments must be an object")
            } else {
                return Action::Call { id, tool: tool.to_owned(), arguments };
            }
        }
        _ => failure(&id, -32601, format!("Method not found: {method}")),
    })
}

pub fn serve(service: Service) -> Result<()> {
    let service = Arc::new(service);
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let send = move |message: &Value| -> std::io::Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
        out.write_all(&line)?;
        out.flush()
    };
    let send = Arc::new(send);
    let mut calls = vec![];
    let mut input = std::io::stdin().lock();
    while let Some(line) = read_line(&mut input)? {
        calls.retain(|c: &std::thread::JoinHandle<()>| !c.is_finished());
        let reply: Reply = match line {
            Line::TooLong => {
                let message = format!("Message is larger than {MAX_MESSAGE_BYTES} bytes");
                Some(failure(&Value::Null, -32600, message))
            }
            Line::Text(text) if text.trim_ascii().is_empty() => None,
            Line::Text(text) => match interpret(&text) {
                Action::Nothing => None,
                Action::Reply(reply) => Some(reply),
                Action::Call { id, tool, arguments } => {
                    let (service, send) = (service.clone(), send.clone());
                    calls.push(std::thread::spawn(move || {
                        let answer = success(&id, tool_result(call(&service, &tool, arguments)));
                        if let Err(e) = send(&answer) {
                            eprintln!("cc-bridge: cannot answer {tool}: {e}");
                        }
                    }));
                    None
                }
            },
        };
        if let Some(reply) = reply {
            send(&reply)?;
        }
    }
    // The client closed stdin. Finish calls that are half done; workers live on by themselves.
    for call in calls {
        let _ = call.join();
    }
    Ok(())
}

enum Line {
    Text(Vec<u8>),
    TooLong,
}

/// Never holds more than the limit in memory; the rest of a longer line is skipped.
fn read_line(input: &mut impl BufRead) -> std::io::Result<Option<Line>> {
    let mut line = vec![];
    let n = input.by_ref().take(MAX_MESSAGE_BYTES + 1).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if line.ends_with(b"\n") || line.len() as u64 <= MAX_MESSAGE_BYTES {
        return Ok(Some(Line::Text(line)));
    }
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            break;
        }
        let newline = buffer.iter().position(|b| *b == b'\n');
        let used = newline.map_or(buffer.len(), |i| i + 1);
        input.consume(used);
        if newline.is_some() {
            break;
        }
    }
    Ok(Some(Line::TooLong))
}

/// A failed tool is a normal result with `isError`, so that the model can read why.
fn tool_result(outcome: Result<Value>) -> Value {
    let (value, is_error) = match outcome {
        Ok(value) => (value, false),
        Err(e) => (e.to_json(), true),
    };
    json!({"content": [{"type": "text", "text": value.to_string()}], "isError": is_error})
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T> {
    serde_json::from_value(arguments).map_err(|e| invalid(e.to_string()))
}

fn call(service: &Service, tool: &str, arguments: Value) -> Result<Value> {
    match tool {
        "dispatch_task" => service.dispatch(parse(arguments)?),
        "get_task_status" => service.status(parse(arguments)?),
        "resume_task" => service.resume(parse(arguments)?),
        "list_tasks" => service.list(parse(arguments)?),
        "cancel_task" => service.cancel(parse(arguments)?),
        "cleanup_task" => service.cleanup(parse(arguments)?),
        "get_task_logs" => service.logs(parse(arguments)?),
        "discover_sessions" => service.discover(parse(arguments)?),
        "get_session_status" => service.session_status(parse(arguments)?),
        "adopt_session" => service.adopt(parse(arguments)?),
        "send_to_session" => service.send(parse(arguments)?),
        _ => Err(Error::new("unknown_tool", tool)),
    }
}

pub fn tools() -> Vec<Value> {
    let text = |description: &str| json!({"type": "string", "description": description});
    let flag = |default: bool, description: &str| json!({"type": "boolean", "default": default, "description": description});
    let number = |min: u32, description: &str| json!({"type": "integer", "minimum": min, "description": description});
    let list = |description: &str| json!({"type": "array", "items": {"type": "string"}, "description": description});
    let choice = |values: &[&str], description: &str| json!({"type": "string", "enum": values, "description": description});
    let tool = |name: &str, kind: &str, description: &str, required: &[&str], properties: Value| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            },
            // Clients ask the user before a destructive tool. Only cleanup can delete work.
            "annotations": {
                "readOnlyHint": kind == "read",
                "destructiveHint": kind == "destroy",
                "openWorldHint": false,
            },
        })
    };
    let job_id = || text("Id returned by dispatch_task or adopt_session");
    let session_id = || text("Claude Code session id");
    let key = || text("Repeating a call with the same key returns the first call's job or run");
    let sources = ["headless", "cli", "desktop", "background", "unknown"];
    let statuses = [
        "starting",
        "running",
        "cancelling",
        "succeeded",
        "failed",
        "cancelled",
        "cleaned",
        "external_active",
        "external_idle",
        "external_ended",
        "external_unknown",
    ];
    vec![
        tool(
            "dispatch_task",
            "write",
            "Start a Claude Code task in the background, by default in a new git worktree and \
             branch. Returns at once.",
            &["repo_path", "prompt"],
            json!({
                "repo_path": text("Absolute path of a git repository"),
                "prompt": text("The complete task. Claude sees nothing of your conversation"),
                "base_ref": text("Commit, branch or tag to start from (default HEAD)"),
                "branch_name": text("New branch (default cc/<job_id>)"),
                "use_worktree": flag(true, "false runs directly in repo_path, next to your own changes"),
                "permission_mode": choice(&PERMISSION_MODES,
                    "Default acceptEdits: files may be edited, commands need allowed_tools. Use \
                     bypassPermissions only when the user asked for it"),
                "max_turns": number(1, "Stop after this many agent turns"),
                "model": text("Model alias or name"),
                "allowed_tools": list("Tools that need no approval, such as Bash(cargo test *)"),
                "disallowed_tools": list("Tools to deny"),
                "idempotency_key": key(),
            }),
        ),
        tool(
            "get_task_status",
            "read",
            "Status, Claude's report, and what changed in git since the start: commits, staged, \
             unstaged and untracked files.",
            &["job_id"],
            json!({
                "job_id": job_id(),
                "wait_seconds": number(0, "Answer as soon as the run has ended, at the latest after \
                    this time. Default 0; use 45 instead of polling"),
                "include_diff": flag(false, "Add the diff itself"),
                "max_diff_chars": number(0, "Cut the diff here (default 8000)"),
            }),
        ),
        tool(
            "resume_task",
            "write",
            "Send a follow-up to a finished task or an adopted session. Claude keeps its context \
             and works in the same directory. Pass job_id or session_id.",
            &["prompt"],
            json!({
                "job_id": job_id(),
                "session_id": session_id(),
                "prompt": text("The follow-up"),
                "max_turns": number(1, "Stop after this many agent turns"),
                "idempotency_key": key(),
            }),
        ),
        tool(
            "list_tasks",
            "read",
            "List jobs, most recently updated first.",
            &[],
            json!({
                "status_filter": choice(&statuses, "Only this status"),
                "repo_filter": text("Only this repository"),
                "limit": number(1, "Default 20"),
            }),
        ),
        tool(
            "cancel_task",
            "write",
            "Stop a running task: SIGTERM, then SIGKILL after 3 s. Its files stay.",
            &["job_id"],
            json!({"job_id": job_id()}),
        ),
        tool(
            "cleanup_task",
            "destroy",
            "Remove the worktree of a finished task. Refuses to lose uncommitted or unmerged work \
             unless forced; files ignored by git are deleted without a warning. Never touches \
             worktrees or branches cc-bridge did not create.",
            &["job_id"],
            json!({
                "job_id": job_id(),
                "delete_branch": flag(false, "Also delete the task's branch"),
                "force": flag(false, "Discard uncommitted changes and unmerged commits"),
            }),
        ),
        tool(
            "get_task_logs",
            "read",
            "Read part of a run's raw output. Without offset it returns the end.",
            &["job_id", "stream"],
            json!({
                "job_id": job_id(),
                "run_id": text("Default: the latest run"),
                "stream": choice(&["stdout", "stderr"], "Which log"),
                "offset": number(0, "Byte offset, such as next_offset of the previous call"),
                "max_chars": number(1, "Default 8000"),
            }),
        ),
        tool(
            "discover_sessions",
            "read",
            "Find Claude Code sessions on this machine, including ones started in a terminal or in \
             Claude Desktop. By default only those with a live process.",
            &[],
            json!({
                "repo_path": text("Only sessions of this repository"),
                "source_filter": choice(&sources, "Only this kind"),
                "include_inactive": flag(false, "Also saved sessions that can be resumed"),
                "verify_reachable": flag(false, "Test which open sessions can be messaged; takes \
                    a few seconds and a very small model call"),
                "limit": number(1, "Default 20"),
            }),
        ),
        tool(
            "get_session_status",
            "read",
            "Look at one session without touching it: state, last activity, last reply, and what became \
             of the messages sent to it.",
            &["session_id"],
            json!({
                "session_id": session_id(),
                "wait_seconds": number(0, "Wait this long for the answer to the latest message"),
                "include_summary": flag(true, "Add short previews of the last prompt and reply"),
            }),
        ),
        tool(
            "adopt_session",
            "write",
            "Take over a session that was started elsewhere, with its history and directory. If it \
             is still open somewhere, returns handoff_required and the steps for the user.",
            &["session_id", "repo_path"],
            json!({
                "session_id": session_id(),
                "repo_path": text("Repository the session worked in"),
                "working_directory": text("Optional check: must equal the session's directory"),
            }),
        ),
        tool(
            "send_to_session",
            "write",
            "Send an instruction to a session, also one that is open and working in Claude Desktop or \
             a terminal, without restarting it. Waits for the answer. `accepted` means on its way, \
             `queued` not read yet, `delivered` read but not answered, `completed` answered: read `response` to learn \
             whether the session followed the message, because it may decline. Repeating a call \
             with the same idempotency_key waits further and never sends twice.",
            &["session_id", "message"],
            json!({
                "session_id": session_id(),
                "message": text("The instruction, in full sentences; it reaches the session as is"),
                "timeout_seconds": number(0, "How long to wait for the answer. Default 45; 0 returns \
                    `accepted` at once, then get_session_status with wait_seconds gives the answer"),
                "delivery_mode": choice(&["immediate", "after_handoff"], "Default immediate. \
                    after_handoff keeps the message until the session was closed and adopted"),
                "idempotency_key": key(),
            }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(message: Value) -> Value {
        match interpret(message.to_string().as_bytes()) {
            Action::Reply(value) => value,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    fn request(method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})
    }

    #[test]
    fn initialize_negotiates_the_version() {
        for (asked, answered) in [
            ("2025-06-18", "2025-06-18"),
            ("2024-11-05", "2024-11-05"),
            ("1999-01-01", "2025-11-25"),
        ] {
            let r = reply(request("initialize", json!({"protocolVersion": asked})));
            assert_eq!(r["result"]["protocolVersion"], answered);
            assert_eq!(r["result"]["serverInfo"]["name"], "cc-bridge");
            assert_eq!(r["id"], 7);
        }
        assert_eq!(reply(request("initialize", json!({})))["error"]["code"], -32602);
    }

    #[test]
    fn tools_list_has_usable_schemas() {
        let r = reply(request("tools/list", json!({})));
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 11);
        let destructive = tools.iter().filter(|t| t["annotations"]["destructiveHint"] == true);
        assert_eq!(destructive.map(|t| &t["name"]).collect::<Vec<_>>(), ["cleanup_task"]);
        for tool in tools {
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "{}", tool["name"]);
            for name in schema["required"].as_array().unwrap() {
                assert!(schema["properties"].get(name.as_str().unwrap()).is_some());
            }
        }
    }

    #[test]
    fn tools_call_is_routed_or_refused() {
        let call = request("tools/call", json!({"name": "list_tasks"}));
        let Action::Call { id, tool, arguments } = interpret(call.to_string().as_bytes()) else {
            panic!("expected a call");
        };
        assert_eq!((id, tool.as_str(), arguments), (json!(7), "list_tasks", json!({})));
        for params in
            [json!({"name": "rm"}), json!({}), json!({"name": "list_tasks", "arguments": 5})]
        {
            assert_eq!(reply(request("tools/call", params))["error"]["code"], -32602);
        }
    }

    #[test]
    fn protocol_errors_have_the_right_codes() {
        assert_eq!(reply(request("nope", json!({})))["error"]["code"], -32601);
        assert_eq!(reply(request("ping", json!({})))["result"], json!({}));
        for bad in [
            json!([]),
            json!(5),
            json!({"id": 1}),
            json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
        ] {
            assert_eq!(reply(bad.clone())["error"]["code"], -32600, "{bad}");
        }
        let Action::Reply(r) = interpret(b"{oops") else { panic!() };
        assert_eq!((&r["error"]["code"], &r["id"]), (&json!(-32700), &Value::Null));
    }

    #[test]
    fn notifications_and_answers_get_no_reply() {
        for quiet in [
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "method": "no/such/thing"}),
            json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
        ] {
            assert!(matches!(interpret(quiet.to_string().as_bytes()), Action::Nothing), "{quiet}");
        }
    }

    #[test]
    fn an_oversized_line_is_skipped_and_the_next_one_read() {
        let mut bytes = vec![b'x'; MAX_MESSAGE_BYTES as usize * 2];
        bytes.extend(b"\nnext\n");
        let mut input = std::io::BufReader::new(&bytes[..]);
        assert!(matches!(read_line(&mut input).unwrap(), Some(Line::TooLong)));
        assert!(matches!(read_line(&mut input).unwrap(), Some(Line::Text(t)) if t == b"next\n"));
        assert!(read_line(&mut input).unwrap().is_none());
    }
}
