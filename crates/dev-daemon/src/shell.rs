//! A shell of the daemon's user on this host, for a client that has no terminal here: the web
//! app on a phone. One per workspace: a client that opens it while it runs gets what it printed
//! last, and its output from then on, so that a connection lost and made again finds it as it
//! was.
//!
//! It runs under `script`, which gives it a terminal: a prompt, echo, `^C`. The daemon needs no
//! terminal code of its own for that.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::state::{Outbox, Outgoing};
use crate::wire::{self, RpcError};

/// How much of what the shell printed last a client that opens it gets, in bytes.
const KEPT: usize = 128 * 1024;

struct Running {
    /// Which shell this is: one that ended does not clear the one started after it.
    id: u64,
    input: mpsc::UnboundedSender<Vec<u8>>,
    printed: String,
    watchers: Vec<Outbox>,
}

#[derive(Default)]
struct State {
    started: u64,
    running: BTreeMap<String, Running>,
}

static STATE: Mutex<State> = Mutex::new(State {
    started: 0,
    running: BTreeMap::new(),
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Deserialize)]
pub struct Open {
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    cols: u16,
    #[serde(default)]
    rows: u16,
}

#[derive(Deserialize)]
pub struct Input {
    #[serde(default)]
    workspace: String,
    data: String,
}

/// The command that runs the user's shell in a terminal of `cols` by `rows`.
fn command(workspace: &str, cols: u16, rows: u16) -> Command {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let sized = format!("stty rows {rows} cols {cols} 2>/dev/null; exec \"$DEV_SHELL\" -i");
    let mut command = Command::new("script");
    if cfg!(target_os = "macos") {
        command.args(["-q", "/dev/null", "/bin/sh", "-c", &sized]);
    } else {
        command.args(["-qfc", &sized, "/dev/null"]);
    }
    command
        .env("DEV_SHELL", shell)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let path = std::path::Path::new(workspace);
    if path.is_absolute() && path.is_dir() {
        command.current_dir(path);
    } else if let Some(home) = std::env::var_os("HOME") {
        command.current_dir(home);
    }
    command
}

/// What of `bytes` is whole text, and how much of them it is: a character cut by the end of a
/// read waits for its other bytes.
fn text(bytes: &[u8]) -> (String, usize) {
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_owned(), bytes.len()),
        Err(error) if error.error_len().is_none() => {
            let whole = error.valid_up_to();
            (String::from_utf8_lossy(&bytes[..whole]).into_owned(), whole)
        }
        Err(_) => (String::from_utf8_lossy(bytes).into_owned(), bytes.len()),
    }
}

fn printed(workspace: &str, id: u64, data: &str) {
    let mut state = state();
    let Some(running) = state.running.get_mut(workspace).filter(|r| r.id == id) else {
        return;
    };
    running.printed.push_str(data);
    if running.printed.len() > KEPT {
        let mut cut = running.printed.len() - KEPT;
        while !running.printed.is_char_boundary(cut) {
            cut += 1;
        }
        running.printed.drain(..cut);
    }
    let message = wire::notification(
        "dev/shell/output",
        json!({ "workspace": workspace, "data": data }),
    );
    running
        .watchers
        .retain(|outbox| outbox.send(Outgoing::Message(message.clone())).is_ok());
}

fn ended(workspace: &str, id: u64) {
    let mut state = state();
    if state.running.get(workspace).is_some_and(|r| r.id == id)
        && let Some(running) = state.running.remove(workspace)
    {
        let message = wire::notification("dev/shell/exit", json!({"workspace":workspace}));
        for outbox in running.watchers {
            let _ = outbox.send(Outgoing::Message(message.clone()));
        }
    }
}

fn start(
    workspace: String,
    id: u64,
    cols: u16,
    rows: u16,
) -> Result<mpsc::UnboundedSender<Vec<u8>>, RpcError> {
    let mut child = command(&workspace, cols, rows)
        .spawn()
        .map_err(|error| RpcError::new(format!("cannot run a shell under `script`: {error}")))?;
    let (mut stdin, mut stdout) = match (child.stdin.take(), child.stdout.take()) {
        (Some(stdin), Some(stdout)) => (stdin, stdout),
        _ => return Err(RpcError::new("the shell has no input or output")),
    };
    let (input, mut typed) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        let mut buffer = vec![0; 8192];
        let mut held: Vec<u8> = Vec::new();
        loop {
            tokio::select! {
                read = stdout.read(&mut buffer) => match read {
                    Ok(n) if n > 0 => {
                        held.extend_from_slice(&buffer[..n]);
                        let (data, taken) = text(&held);
                        held.drain(..taken);
                        if !data.is_empty() {
                            printed(&workspace, id, &data);
                        }
                    }
                    _ => break,
                },
                data = typed.recv() => match data {
                    Some(data) => {
                        if stdin.write_all(&data).await.is_err() || stdin.flush().await.is_err() {
                            break;
                        }
                    }
                    // Closed by the client: the shell goes with its terminal.
                    None => break,
                },
            }
        }
        let _ = child.kill().await;
        ended(&workspace, id);
    });
    Ok(input)
}

/// `dev/shell/open`: the workspace shell on this host, started if none runs (`cols` and `rows` are then
/// its terminal's size). Answers `output`, what it printed last; `outbox` gets
/// `dev/shell/output` for what it prints from now on, and `dev/shell/exit` when it ends.
pub fn open(outbox: &Outbox, open: &Open) -> Result<Value, RpcError> {
    let mut state = state();
    if !state.running.contains_key(&open.workspace) {
        if state.running.len() >= 32 {
            return Err(RpcError::new(
                "32 shells are open on this host. End one before opening another.",
            ));
        }
        state.started += 1;
        let id = state.started;
        let cols = if open.cols == 0 {
            80
        } else {
            open.cols.clamp(20, 400)
        };
        let rows = if open.rows == 0 {
            24
        } else {
            open.rows.clamp(5, 200)
        };
        state.running.insert(
            open.workspace.clone(),
            Running {
                id,
                input: start(open.workspace.clone(), id, cols, rows)?,
                printed: String::new(),
                watchers: Vec::new(),
            },
        );
    }
    let running = state
        .running
        .get_mut(&open.workspace)
        .expect("just started");
    running.watchers.retain(|w| !w.is_closed());
    if !running.watchers.iter().any(|w| w.same_channel(outbox)) {
        running.watchers.push(outbox.clone());
    }
    Ok(json!({ "workspace":open.workspace, "output": running.printed }))
}

/// `dev/shell/input`: `data` typed into the shell, as its terminal gets it.
pub fn input(input: Input) -> Result<Value, RpcError> {
    let state = state();
    let running = state
        .running
        .get(&input.workspace)
        .ok_or_else(|| RpcError::new("no shell runs: open one first"))?;
    running
        .input
        .send(input.data.into_bytes())
        .map_err(|_| RpcError::new("the shell ended"))?;
    Ok(json!({}))
}

/// `dev/shell/close`: ends the shell and what runs in it.
pub fn close(workspace: &str) -> Value {
    // Its task ends with the input's sender, and tells the clients.
    let id = state().running.get(workspace).map(|r| r.id);
    if let Some(id) = id {
        ended(workspace, id);
    }
    json!({})
}
