//! `dev mcp`: the MCP server dev-daemon gives each agent session, over stdio
//! (newline-delimited JSON-RPC), started by the harness. Its tools let the
//! agent see the sessions of its workspace (or of others) and send them
//! messages; it talks to the daemon on `$DEV_SOCKET`, as the session
//! `$DEV_SESSION` of the workspace `$DEV_ROOT`, and connects only once a tool
//! is called.
//!
//! The few methods a tools-only server needs (`initialize`, `tools/list`,
//! `tools/call`, `ping`) are implemented here rather than with the official
//! SDK, which would bring an async runtime and a schema generator into a
//! process every agent starts.

use std::io::{self, BufRead, Write};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::Daemon;

const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "dev runs several agent sessions side by side in a workspace. \
list_sessions shows them; send_message hands another session a message, which runs there as \
a prompt, or reaches its running turn at the agent's next step (mode queue waits for that turn \
to end instead), never returning its reply: tell it in the message what to send back, and to \
whom.";

/// Who the server speaks for.
struct Caller {
    root: String,
    session: String,
}

pub fn serve() -> Result<()> {
    let var = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("{name} is not set: dev mcp is started by dev-daemon's agents"))
    };
    let caller = Caller {
        root: var("DEV_ROOT")?,
        session: var("DEV_SESSION")?,
    };
    let mut daemon: Option<Daemon> = None;
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    for line in stdin.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle(&caller, &mut daemon, &message),
            Err(error) => Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("parse error: {error}") },
            })),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut stdout, &reply)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// The reply to `message`; `None` for a notification.
fn handle(caller: &Caller, daemon: &mut Option<Daemon>, message: &Value) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message["method"].as_str().unwrap_or_default();
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS
                .into_iter()
                .find(|v| *v == asked)
                .unwrap_or(VERSIONS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "dev", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => Ok(call(caller, daemon, params)),
        _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    })
}

fn tools() -> Value {
    json!([
        {
            "name": "list_sessions",
            "description": "List the agent sessions of your workspace (or of another, or all): \
                each one's name, agent, state (idle, working, waiting for the user, closed), \
                where it works (a tree shared with the others, or its own worktree and branch) \
                and what it does or was last asked.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": {
                        "type": "string",
                        "description": "Another workspace, by name or home path; \"*\" for all. \
                            Default: yours.",
                    },
                },
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "send_message",
            "description": "Send a message to another session, as a prompt that says it is \
                from you. By default (mode now) it goes as the user's prompts do: it starts a turn \
                there if the session is idle (a closed one is opened), and if it is at work its \
                agent reads it at its next step, without waiting for its turn to end (or after \
                that turn when its agent cannot take it mid-turn). Mode queue always waits for \
                the running turn to end, not to interrupt it; mode draft offers it to the user in \
                that session's input instead. Returns what happened, never the reply: ask in the \
                message for an answer by send_message if you need one. Long chains of sessions \
                messaging each other without the user are held for the user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": "A session of your workspace by name or id (main, oak), \
                            or of another as <workspace>/<session>.",
                    },
                    "message": { "type": "string" },
                    "mode": { "type": "string", "enum": ["now", "queue", "draft"] },
                },
                "required": ["to", "message"],
            },
        },
    ])
}

/// The result of `tools/call`: a tool's failure is its result, `isError`.
fn call(caller: &Caller, daemon: &mut Option<Daemon>, params: &Value) -> Value {
    let arguments = &params["arguments"];
    let outcome = match params["name"].as_str().unwrap_or_default() {
        "list_sessions" => list(caller, daemon, arguments["workspace"].as_str()),
        "send_message" => send(caller, daemon, arguments),
        other => Err(anyhow!("unknown tool {other}")),
    };
    match outcome {
        Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
        Err(error) => json!({
            "content": [{ "type": "text", "text": format!("{error:#}") }],
            "isError": true,
        }),
    }
}

/// Calls the daemon, connecting on first use and once more if it went away.
fn request(daemon: &mut Option<Daemon>, method: &str, params: Value) -> Result<Value> {
    for attempt in 0..2 {
        if daemon.is_none() {
            *daemon = Some(Daemon::connect()?);
        }
        let connected = daemon.as_mut().expect("connected above");
        match connected.request(method, params.clone()) {
            Err(error) if attempt == 0 && gone(&error) => {
                *daemon = None;
            }
            result => return result,
        }
    }
    unreachable!("the second attempt returns")
}

/// Whether `error` is the daemon's connection lost before it read the request.
fn gone(error: &anyhow::Error) -> bool {
    let error = error.to_string();
    error.starts_with("lost connection") || error == "dev-daemon closed the connection"
}

fn list(caller: &Caller, daemon: &mut Option<Daemon>, workspace: Option<&str>) -> Result<String> {
    let groups: Vec<Value> = match workspace.map(str::trim).filter(|w| !w.is_empty()) {
        Some("*" | "all") => {
            let all = request(daemon, "dev/sessions/all", json!({}))?;
            all["workspaces"].as_array().cloned().unwrap_or_default()
        }
        Some(workspace) => vec![request(
            daemon,
            "dev/session/list",
            json!({ "root": workspace }),
        )?],
        None => vec![request(
            daemon,
            "dev/session/list",
            json!({ "root": caller.root }),
        )?],
    };
    let mut text = String::new();
    for group in &groups {
        let root = group["root"].as_str().unwrap_or_default();
        let mine = root == caller.root;
        match group["workspace"].as_str() {
            Some(name) => text.push_str(&format!("workspace {name} ({root}):\n")),
            None => text.push_str(&format!("workspace at {root}:\n")),
        }
        for session in group["sessions"].as_array().into_iter().flatten() {
            text.push_str(&line(
                session,
                mine && session["id"] == caller.session.as_str(),
            ));
            text.push('\n');
        }
    }
    Ok(text.trim_end().to_owned())
}

/// A session of `dev/session/list` as one line.
fn line(session: &Value, you: bool) -> String {
    let text = |key: &str| session[key].as_str().unwrap_or_default();
    let mut line = format!("- {}", text("name"));
    if you {
        line.push_str(" (you)");
    }
    let state = match text("state") {
        "waiting" => "waiting for the user",
        state => state,
    };
    line.push_str(&format!(
        ": {}, {state}",
        session["agent"].as_str().unwrap_or("no agent yet")
    ));
    match session["isolated"]["tree"].as_str() {
        Some(tree) => line.push_str(&format!(
            ", in its own worktree {tree} on branch {}",
            session["isolated"]["branch"].as_str().unwrap_or_default()
        )),
        None => {
            if let Some(cwd) = session["cwd"].as_str() {
                line.push_str(&format!(", in the shared tree {cwd}"));
            }
        }
    }
    if let Some(held) = session["held"].as_u64() {
        line.push_str(&format!(", {held} message(s) held for the user"));
    }
    if !text("activity").is_empty() {
        line.push_str(&format!("; doing: {}", text("activity")));
    } else if !text("last_prompt").is_empty() {
        line.push_str(&format!("; last prompt: {}", text("last_prompt")));
    }
    line
}

fn send(caller: &Caller, daemon: &mut Option<Daemon>, arguments: &Value) -> Result<String> {
    let to = arguments["to"]
        .as_str()
        .map(str::trim)
        .filter(|to| !to.is_empty())
        .ok_or_else(|| anyhow!("give to: the session to send the message to"))?;
    let message = arguments["message"]
        .as_str()
        .ok_or_else(|| anyhow!("give message: the text to send"))?;
    let mode = arguments["mode"].as_str();
    // A session name has no `/`: what precedes the last one names a workspace.
    let (root, session) = match to.rsplit_once('/') {
        Some((workspace, session)) if !workspace.is_empty() => (workspace, session),
        _ => (caller.root.as_str(), to),
    };
    let mut params = json!({
        "root": root,
        "session": session,
        "from_root": caller.root,
        "from": caller.session,
        "message": message,
    });
    // Absent, the daemon's default applies.
    if let Some(mode) = mode {
        params["mode"] = mode.into();
    }
    let told = request(daemon, "dev/session/tell", params)?;
    Ok(told["text"].as_str().unwrap_or("sent").to_owned())
}
