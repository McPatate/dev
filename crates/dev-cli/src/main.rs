//! `dev`: watch what dev-daemon's agents are doing from a terminal.

mod render;

use std::ffi::OsString;
use std::io::{self, BufReader, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, anyhow, bail};
use lsp_server::{Message, Notification, Request, RequestId};
use serde_json::{Value, json};

use crate::render::{Renderer, Subagents, View};

const USAGE: &str = "\
usage: dev ps
       dev logs [NAME] [-p PATH] [-f|--follow]

commands:
  ps     list the workspace roots dev-daemon has sessions for, with their
         model, effort and running subagents
  logs   print the conversation of a workspace: the main agent's (NAME
         main, the default), where each subagent is one line, or only what
         the subagent NAME did (its name, or the start of it). The
         workspace is the nearest ancestor holding .git of the current
         directory, or of PATH with -p/--project. With -f, keep printing
         updates as they arrive

dev never starts the daemon. It talks to the one on $DEV_SOCKET, else on
$XDG_STATE_HOME/dev/daemon.sock (default ~/.local/state/dev/daemon.sock).";

enum Command {
    Help,
    Ps,
    Logs {
        name: Option<String>,
        project: Option<PathBuf>,
        follow: bool,
    },
}

fn main() -> ExitCode {
    let command = match parse(std::env::args_os().skip(1)) {
        Ok(command) => command,
        Err(message) => {
            let _ = writeln!(io::stderr(), "dev: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match command {
        Command::Help => writeln!(io::stdout(), "{USAGE}").map_err(Into::into),
        Command::Ps => ps(),
        Command::Logs {
            name,
            project,
            follow,
        } => logs(name, project, follow),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if broken_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "dev: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Whether `error` is stdout's reader going away (`dev logs | head`). Socket
/// errors are reported as plain messages, so they never match.
fn broken_pipe(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let Some(command) = args.next() else {
        return Err("missing command".into());
    };
    let rest: Vec<OsString> = args.collect();
    if [&command]
        .into_iter()
        .chain(&rest)
        .any(|arg| arg == "-h" || arg == "--help")
    {
        return Ok(Command::Help);
    }
    match command.to_str() {
        Some("help") => Ok(Command::Help),
        Some("ps") => match rest.first() {
            Some(extra) => Err(format!("unexpected argument {}", extra.display())),
            None => Ok(Command::Ps),
        },
        Some("logs") => {
            let (mut name, mut project, mut follow) = (None, None, false);
            let mut rest = rest.into_iter();
            while let Some(arg) = rest.next() {
                match arg.to_str() {
                    Some("-f" | "--follow") => follow = true,
                    Some("-p" | "--project") => match rest.next() {
                        Some(path) => project = Some(PathBuf::from(path)),
                        None => return Err("-p needs a PATH".into()),
                    },
                    Some(option) if option.starts_with('-') => {
                        return Err(format!("unknown option {option}"));
                    }
                    Some(arg) if name.is_none() => name = Some(arg.to_owned()),
                    _ => return Err(format!("unexpected argument {}", arg.display())),
                }
            }
            Ok(Command::Logs {
                name,
                project,
                follow,
            })
        }
        _ => Err(format!("unknown command {}", command.display())),
    }
}

fn ps() -> Result<()> {
    let result = Daemon::connect()?.request("dev/roots", json!({}))?;
    let roots = result["roots"].as_array().cloned().unwrap_or_default();
    let mut out = io::stdout().lock();
    if roots.is_empty() {
        writeln!(out, "no sessions")?;
        return Ok(());
    }
    const COLUMNS: [&str; 7] = [
        "root", "agent", "model", "effort", "state", "turns", "queued",
    ];
    let mut rows = vec![COLUMNS.map(str::to_uppercase)];
    rows.extend(roots.iter().map(|root| {
        let field = |key: &str| match &root[key] {
            Value::String(s) => s.clone(),
            Value::Null => "-".into(),
            other => other.to_string(),
        };
        COLUMNS.map(field)
    }));
    let mut widths = [0; COLUMNS.len()];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let subagents = [&Value::Null].into_iter().chain(&roots);
    for (row, root) in rows.iter().zip(subagents) {
        let mut line = String::new();
        for (i, (cell, width)) in row.iter().zip(widths).enumerate() {
            if i + 1 == row.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:width$}  "));
            }
        }
        writeln!(out, "{line}")?;
        for subagent in root["subagents"].as_array().into_iter().flatten() {
            let name = subagent["name"].as_str().unwrap_or_default();
            let calls = match subagent["tools"].as_u64().unwrap_or_default() {
                1 => "1 tool call".to_owned(),
                n => format!("{n} tool calls"),
            };
            writeln!(out, "  {name}  ({calls})")?;
        }
    }
    out.flush()?;
    Ok(())
}

fn logs(name: Option<String>, project: Option<PathBuf>, follow: bool) -> Result<()> {
    let root = match project {
        Some(path) => workspace_root(&path)
            .map_err(|error| anyhow!("cannot open the directory {}: {error}", path.display()))?,
        None => workspace_root(Path::new("."))?,
    };
    let Some(root_str) = root.to_str() else {
        bail!("{} is not valid UTF-8", root.display());
    };
    let mut daemon = Daemon::connect()?;
    let replay = daemon.request("dev/subscribe", json!({ "root": root_str }))?;

    let events = replay["events"].as_array().map_or(&[][..], Vec::as_slice);
    let permissions = replay["permissions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut subagents = Subagents::default();
    for event in events {
        subagents.track(event);
    }
    let view = match name.as_deref() {
        None | Some("main") => View::Main,
        Some(name) => View::Subagent(subagents.find(name)?),
    };
    let main = matches!(view, View::Main);

    let stdout = io::stdout();
    let color = stdout.is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut out = Renderer::new(stdout.lock(), color, root.clone(), view, subagents);
    if replay["session"].is_null() && events.is_empty() && permissions.is_empty() {
        let _ = writeln!(io::stderr(), "dev: no activity on {}", root.display());
    }
    for event in events {
        out.update(event, false)?;
    }
    if follow && replay["session"]["state"] == "working" {
        out.running_tools()?;
    }
    for permission in permissions.iter().filter(|_| main) {
        out.permission(permission)?;
    }
    out.flush()?;
    if !follow {
        out.finish()?;
        return Ok(());
    }
    loop {
        let Some(Notification { method, params }) = daemon.notification()? else {
            out.finish()?;
            let _ = writeln!(io::stderr(), "dev: dev-daemon closed the connection");
            return Ok(());
        };
        match method.as_str() {
            "dev/update" => out.update(&params["update"], true)?,
            "dev/permission" if main => out.permission(&params)?,
            _ => {}
        }
        out.flush()?;
    }
}

/// The root the editor plugin would pick in `dir`: its nearest ancestor holding
/// `.git`, else `dir` itself.
fn workspace_root(dir: &Path) -> io::Result<PathBuf> {
    let dir = dir.canonicalize()?;
    let root = dir
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&dir);
    Ok(root.to_path_buf())
}

struct Daemon {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: i32,
}

impl Daemon {
    /// Connects to a running daemon; never spawns one.
    fn connect() -> Result<Self> {
        let socket = dev_socket::socket_path()?;
        let stream = UnixStream::connect(&socket).map_err(|e| not_running(&socket, &e))?;
        let reader = BufReader::new(stream.try_clone().map_err(lost)?);
        Ok(Self {
            reader,
            writer: stream,
            next_id: 0,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = RequestId::from(self.next_id);
        Message::from(Request::new(id.clone(), method.into(), params))
            .write(&mut self.writer)
            .map_err(lost)?;
        loop {
            match Message::read(&mut self.reader).map_err(lost)? {
                None => bail!("dev-daemon closed the connection"),
                Some(Message::Response(response)) if response.id == id => {
                    return response
                        .response_result
                        .map_err(|error| anyhow!("{method} failed: {}", error.message));
                }
                Some(_) => {}
            }
        }
    }

    /// The next notification; `None` once the daemon has gone away.
    fn notification(&mut self) -> Result<Option<Notification>> {
        loop {
            match Message::read(&mut self.reader) {
                Ok(Some(Message::Notification(notification))) => return Ok(Some(notification)),
                Ok(Some(_)) => {}
                Ok(None) => return Ok(None),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(lost(e)),
            }
        }
    }
}

fn not_running(socket: &Path, error: &io::Error) -> anyhow::Error {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            anyhow!("dev-daemon is not running")
        }
        _ => anyhow!("cannot reach dev-daemon at {}: {error}", socket.display()),
    }
}

/// Flattens a socket error into a message, so [`broken_pipe`] cannot mistake it for stdout's.
fn lost(error: io::Error) -> anyhow::Error {
    anyhow!("lost connection to dev-daemon: {error}")
}
