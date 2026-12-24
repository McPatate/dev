//! `dev`: watch what dev-daemon's agents are doing from a terminal.

mod mcp;
mod peer;
mod plugins;
mod remote;
mod render;
mod stack;

use std::ffi::OsString;
use std::io::{self, BufReader, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use dev_socket::ws::{RemoteUrl, SyncWsClient};
use lsp_server::{Message, Notification, Request, RequestId};
use serde_json::{Value, json};

use crate::render::{Renderer, Subagents, View};

const MAIN: &str = dev_socket::MAIN_SESSION;

const USAGE: &str = "\
usage: dev ps
       dev top
       dev logs [NAME] [-p PATH] [-f|--follow]
       dev logs --archive [SESSION] [-p PATH]
       dev archives
       dev review [-p PATH]
       dev mcp
       dev plugins [-r|--refresh]
       dev plugins add NAME --list CMD --connect CMD [--statusline CMD]
                           [--statusline-interval SECONDS]
                           [--statusline-env KEY=VALUE]... [--env KEY=VALUE]...
                           [--connect-arg HARNESS=ARG]... [--harness-name HARNESS=NAME]...
       dev plugins remove NAME
       dev plugins connect NAME HARNESS [--force]
       dev plugins forget NAME HARNESS
       dev remote [status] [--no-qr]
       dev remote enable [HOST:PORT] [--url URL] [--prevent-sleep|--allow-sleep] [--no-qr]
       dev remote disable
       dev remote rotate-token [--no-qr]
       dev remote notify [--discord URL|--clear-discord] [--telegram TOKEN CHAT_ID|--clear-telegram]
                         [--webhook URL|--clear-webhook] [--min-turn-secs SECS] [--test]
       dev remote service <install|uninstall|print>
       dev --remote URL <ps|top|logs|review|...>
       dev peer [list]
       dev peer add NAME URL [--prefer] [--ssh DEST]
       dev peer remove NAME
       dev peer open NAME [WORKSPACE]
       dev stack restack [TREE]
       dev version
       dev restart [--force] [--host PEER]
       dev --version

commands:
  ps      list the workspaces dev-daemon has sessions for (by name, or by
          their home for those without one), with their
          model, effort, mode, files waiting for review and running
          subagents (each with its name and task); a root's sessions other
          than main follow it, each with its agent and state
  top     show what each session's agent and its subagents are doing now:
          for how long, their tool calls, context use, cost, the agent's CPU
          and memory, the files waiting for review and the tool call running.
          Refreshed every second until interrupted; printed once when stdout
          is not a terminal
  logs    print a conversation of a workspace: its main session's (NAME
          main, the default), where each subagent is one line, another
          session's (NAME its name), or only what a subagent did (NAME the
          subagent's, of main, or SESSION/SUBAGENT). The workspace is the
          one of the nearest ancestor holding .git of the current directory,
          or of PATH with -p/--project: a git tree of a named workspace stands
          for that workspace. With -f, keep printing updates as they arrive.
          With --archive, print what a session left in the archives instead,
          the end of it when it is long: SESSION and PATH as archives lists
          them, of a workspace that may be gone
  archives list what the sessions left in the archives, the latest first:
          when, the session (main, else the id it had, with its name when
          it is still there), the workspace and its first prompt. A
          conversation is archived when its session or workspace is deleted,
          when it is reset, and at each compaction
  review  list the files of a git tree (found as for logs) that changed
          since the changes last approved, with their status and number of
          hunks
  mcp     serve the MCP tools dev-daemon gives its agents (list_sessions,
          send_message) on stdin and stdout; started by their harness
  plugins list the plugins declared in dev's config file and, per harness,
          whether each is connected, not connected, unsupported or unknown
          (its list command failed); with -r, after reading the config file
          and running the list commands again. add declares a plugin (or
          replaces it) and remove forgets it, in the config file, which a
          running daemon then reads again. CMD is split on whitespace, with
          '…' and \"…\" keeping theirs, and run without a shell; {harness}
          in it is the harness's name. --connect-arg adds ARG to connect's
          arguments for HARNESS, --harness-name gives the plugin's name of a
          harness of dev's, --env is set for list and connect,
          --statusline-env for the status line editors run, and
          --statusline-interval how often they run it. connect runs the
          plugin's connect command for HARNESS (it edits that harness's
          config files) and restarts that harness's agents before their next
          prompt, unless it is connected already (--force runs it anyway, to
          refresh what it installed); forget makes a declined offer, or the line saying the
          plugin is unsupported, come again
  remote  what dev-daemon serves to other devices: its requests over a
          WebSocket and a web app for a phone, behind a token. enable makes
          it listen on HOST:PORT (127.0.0.1:7420 by default; --url is the
          address other devices reach it at) and prints the URL that pairs a
          device, as a QR code too; notify sets where a turn that waits for
          a permission, or ends with nobody there, is announced; service
          installs the daemon as a service of the user's that is always up
  version tell the build of this command, of the daemon and of the daemons of
          the peers reached: version, commit, time up. Says when a daemon's
          binary was replaced since it started (a restart runs the new one)
          and when a daemon is of another commit than this command
  restart start the daemon again, as the build installed now: of this host, or
          of the peer PEER. It stops the agents: refused while some are at
          work, unless --force
  peer    the daemons of other hosts this one reaches, with whether each is
          reachable. add declares one, from the pair URL its `dev remote`
          prints (--prefer: new work goes there while it is reachable), and
          remove forgets it. A workspace of a peer is named dev://NAME/PATH.
          open runs the peer's editor in one of its workspaces, over ssh
          (to DEST of --ssh, an ssh destination, else the host of URL);
          without WORKSPACE it lists them

A workspace has a main session, named main, and may have others, each named
with one word (oak, cedar) or as the user renamed it. Each subagent gets a
short name of two words (brave-otter) made from the id of the call that
runs it, so it is the same in ps, top and logs and after a daemon restart;
two running at once in a session never share one (the second gets -2). ps
and top show a subagent of a session other than main as oak/brave-otter. As
NAME, a session's name wins over a subagent's of main, which main/NAME
always names; a subagent is also found by the start of its name, else of
its task.

dev's config file is $DEV_CONFIG, else $XDG_CONFIG_HOME/dev/config.toml
(default ~/.config/dev/config.toml).

dev never starts the daemon (plugins add and remove need none). It talks to the one on $DEV_SOCKET, else on
$XDG_STATE_HOME/dev/daemon.sock (default ~/.local/state/dev/daemon.sock), or over WebSocket when
--remote URL or $DEV_REMOTE (with #t=TOKEN or $DEV_REMOTE_TOKEN) is set.";

static REMOTE_FLAG: OnceLock<String> = OnceLock::new();

enum Command {
    Help,
    Ps,
    Top,
    Version,
    Restart {
        force: bool,
        host: Option<String>,
    },
    Logs {
        name: Option<String>,
        project: Option<PathBuf>,
        follow: bool,
        archive: bool,
    },
    Archives,
    Review {
        project: Option<PathBuf>,
    },
    Mcp,
    Plugins(plugins::Plugins),
    Remote(remote::RemoteCmd),
    Peer(peer::Peer),
    Stack(stack::Stack),
}

fn main() -> ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        let _ = writeln!(io::stdout(), "dev {}", dev_socket::build());
        return ExitCode::SUCCESS;
    }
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
        Command::Top => top(),
        Command::Version => version(),
        Command::Restart { force, host } => restart(force, host),
        Command::Logs {
            name,
            project,
            archive: true,
            ..
        } => archived(name, project),
        Command::Logs {
            name,
            project,
            follow,
            archive: false,
        } => logs(name, project, follow),
        Command::Archives => archives(),
        Command::Review { project } => review(project),
        Command::Mcp => mcp::serve(),
        Command::Plugins(command) => plugins::run(command),
        Command::Remote(command) => remote::run(command),
        Command::Peer(command) => peer::run(command),
        Command::Stack(command) => stack::run(command),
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

fn parse(raw_args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut filtered = Vec::new();
    let mut iter = raw_args.peekable();
    while let Some(arg) = iter.next() {
        if arg == "--remote" {
            let url = iter
                .next()
                .and_then(|s| s.into_string().ok())
                .ok_or_else(|| "--remote needs a URL".to_owned())?;
            let _ = REMOTE_FLAG.set(url);
        } else if let Some(s) = arg.to_str()
            && let Some(url) = s.strip_prefix("--remote=")
        {
            if url.is_empty() {
                return Err("--remote= needs a URL".into());
            }
            let _ = REMOTE_FLAG.set(url.to_owned());
        } else {
            filtered.push(arg);
        }
    }
    let mut args = filtered.into_iter();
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
        Some(name @ ("ps" | "top" | "mcp" | "archives" | "version")) => match rest.first() {
            Some(extra) => Err(format!("unexpected argument {}", extra.display())),
            None if name == "ps" => Ok(Command::Ps),
            None if name == "archives" => Ok(Command::Archives),
            None if name == "mcp" => Ok(Command::Mcp),
            None if name == "version" => Ok(Command::Version),
            None => Ok(Command::Top),
        },
        Some("logs") => {
            let (mut name, mut project, mut follow, mut archive) = (None, None, false, false);
            let mut rest = rest.into_iter();
            while let Some(arg) = rest.next() {
                match arg.to_str() {
                    Some("-f" | "--follow") => follow = true,
                    Some("--archive") => archive = true,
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
            if archive && follow {
                return Err("an archive does not grow: -f and --archive do not go together".into());
            }
            Ok(Command::Logs {
                name,
                project,
                follow,
                archive,
            })
        }
        Some("plugins") => plugins::parse(rest).map(Command::Plugins),
        Some("remote") => remote::parse(rest).map(Command::Remote),
        Some("peer") => peer::parse(rest).map(Command::Peer),
        Some("stack") => stack::parse(rest).map(Command::Stack),
        Some("restart") => {
            let (mut force, mut host) = (false, None);
            let mut rest = rest.into_iter();
            while let Some(arg) = rest.next() {
                match arg.to_str() {
                    Some("--force") => force = true,
                    Some("--host") => match rest.next().and_then(|h| h.into_string().ok()) {
                        Some(name) => host = Some(name),
                        None => return Err("--host needs a PEER".into()),
                    },
                    _ => return Err(format!("unexpected argument {}", arg.display())),
                }
            }
            Ok(Command::Restart { force, host })
        }
        Some("review") => {
            let mut project = None;
            let mut rest = rest.into_iter();
            while let Some(arg) = rest.next() {
                match arg.to_str() {
                    Some("-p" | "--project") => match rest.next() {
                        Some(path) => project = Some(PathBuf::from(path)),
                        None => return Err("-p needs a PATH".into()),
                    },
                    Some(option) if option.starts_with('-') => {
                        return Err(format!("unknown option {option}"));
                    }
                    _ => return Err(format!("unexpected argument {}", arg.display())),
                }
            }
            Ok(Command::Review { project })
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
    const COLUMNS: [&str; 11] = [
        "root", "name", "agent", "model", "effort", "mode", "state", "turns", "queued", "review",
        "task",
    ];
    let mut rows = vec![COLUMNS.map(str::to_uppercase)];
    for root in &roots {
        rows.push(COLUMNS.map(|key| match key {
            "root" => place(root),
            "name" => MAIN.into(),
            "review" => waiting(&root["review_files"]),
            "task" => String::new(),
            _ => field(&root[key]),
        }));
        let subagent_rows = |rows: &mut Vec<[String; 11]>, session: &Value, prefix: &str| {
            for subagent in session["subagents"].as_array().into_iter().flatten() {
                let mut task = cut(&subagent["task"], TASK_WIDTH);
                match subagent["tools"].as_u64().unwrap_or_default() {
                    1 => task.push_str("  (1 tool call)"),
                    n => task.push_str(&format!("  ({n} tool calls)")),
                }
                let mut row: [String; 11] = Default::default();
                row[1] = format!("{prefix}{}", field(&subagent["name"]));
                row[10] = task;
                rows.push(row);
            }
        };
        subagent_rows(&mut rows, root, "");
        for session in others(root) {
            let name = field(&session["name"]);
            rows.push(COLUMNS.map(|key| match key {
                "root" | "review" => String::new(),
                "name" => labelled(session),
                "state" => state(session),
                "task" => origin(session),
                _ => field(&session[key]),
            }));
            subagent_rows(&mut rows, session, &format!("{name}/"));
        }
    }
    for line in aligned(&rows) {
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(())
}

/// How a `dev/roots` or `dev/top` root entry is named: its workspace's name,
/// else its root's path.
fn place(root: &Value) -> String {
    match root["workspace"].as_str() {
        Some(name) => name.to_owned(),
        None => field(&root["root"]),
    }
}

/// The sessions of a `dev/roots` or `dev/top` root entry other than main,
/// which the entry itself describes.
fn others(root: &Value) -> impl Iterator<Item = &Value> {
    let sessions = root["sessions"].as_array().into_iter().flatten();
    sessions.filter(|session| session["name"] != MAIN)
}

/// What the TASK cell of a session tells: that it is one, and what it was made from.
fn origin(session: &Value) -> String {
    let origin = &session["origin"];
    match (origin["how"].as_str(), origin["from"].as_str()) {
        (Some("blank"), _) => "session, blank".into(),
        (_, Some(from)) if origin["archive"] == true => {
            format!("session, from the archive of {from}")
        }
        (_, Some(from)) => format!("session, forked from {from}"),
        _ => "session".into(),
    }
}

/// A session's NAME cell: its name, with the branch of its own worktree
/// when it is isolated.
fn labelled(session: &Value) -> String {
    let name = field(&session["name"]);
    match session["isolated"]["branch"].as_str() {
        Some(branch) => format!("{name} [{branch}]"),
        None => name,
    }
}

/// A session's STATE cell: its state, with the messages held for the user.
fn state(session: &Value) -> String {
    let state = field(&session["state"]);
    match session["held"].as_u64() {
        Some(held) => format!("{state} ({held} held)"),
        None => state,
    }
}

/// `value` as a table cell: a string as it is, nothing as `-`.
fn field(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "-".into(),
        other => other.to_string(),
    }
}

/// A count of files waiting for review as a table cell, `-` for none.
fn waiting(review: &Value) -> String {
    match review.as_u64() {
        Some(count) if count > 0 => count.to_string(),
        _ => "-".into(),
    }
}

/// `rows` as lines whose columns line up, without trailing blanks.
fn aligned<const N: usize>(rows: &[[String; N]]) -> Vec<String> {
    let mut widths = [0; N];
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    rows.iter()
        .map(|row| {
            let mut line = String::new();
            for (i, (cell, width)) in row.iter().zip(widths).enumerate() {
                if i + 1 == N {
                    line.push_str(cell);
                } else {
                    line.push_str(&format!("{cell:width$}  "));
                }
            }
            line.truncate(line.trim_end().len());
            line
        })
        .collect()
}

/// A daemon's answer to `dev/version` in a line: one too old to have it refuses the request.
fn daemon_build(answer: Result<Value>, now: u64) -> String {
    let Ok(v) = answer else {
        return "a build that does not tell its version: older than this command".into();
    };
    let mut line = field(&v["version"]);
    match v["commit"].as_str() {
        Some(commit) => {
            line.push_str(&format!(" ({commit})"));
            if dev_socket::COMMIT.is_some_and(|ours| ours != commit) {
                line.push_str(", another commit than this command");
            }
        }
        None => line.push_str(" (commit unknown)"),
    }
    line.push_str(&format!(", up {}", elapsed(&v["started"], now)));
    if v["replaced"] == Value::Bool(true) {
        line.push_str(", its binary was replaced since: restart it to run the new one");
    }
    line
}

fn restart(force: bool, host: Option<String>) -> Result<()> {
    let mut daemon = Daemon::connect()?;
    let mut params = json!({ "force": force });
    if let Some(host) = &host {
        params["host"] = json!(host);
    }
    daemon.request("dev/restart", params)?;
    let whose = host.map_or_else(|| "the daemon".to_owned(), |h| format!("the daemon of {h}"));
    writeln!(
        io::stdout(),
        "{whose} starts again: `dev version` tells its build"
    )?;
    Ok(())
}

fn version() -> Result<()> {
    let mut out = io::stdout().lock();
    let mut rows = vec![["dev".to_owned(), dev_socket::build()]];
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match Daemon::connect() {
        Ok(mut daemon) => {
            rows.push([
                "dev-daemon".into(),
                daemon_build(daemon.request("dev/version", json!({})), now),
            ]);
            let peers = daemon.request("dev/peers", json!({})).unwrap_or_default();
            for peer in peers["peers"].as_array().into_iter().flatten() {
                let Some(name) = peer["name"].as_str() else {
                    continue;
                };
                let build = if peer["state"] == "connected" {
                    daemon_build(daemon.request("dev/version", json!({ "host": name })), now)
                } else {
                    "not reached".into()
                };
                rows.push([format!("dev-daemon of {name}"), build]);
            }
        }
        Err(error) => rows.push(["dev-daemon".into(), format!("{error:#}")]),
    }
    for line in aligned(&rows) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

fn top() -> Result<()> {
    let mut daemon = Daemon::connect()?;
    let mut out = io::stdout().lock();
    let live = out.is_terminal();
    loop {
        let result = daemon.request("dev/top", json!({}))?;
        let roots = result["roots"].as_array().map_or(&[][..], Vec::as_slice);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let lines = top_lines(roots, now);
        if !live {
            for line in lines {
                writeln!(out, "{line}")?;
            }
            out.flush()?;
            return Ok(());
        }
        let mut frame = String::from("\x1b[H");
        for line in lines {
            frame.push_str(&line);
            frame.push_str("\x1b[K\n");
        }
        frame.push_str("\x1b[J");
        out.write_all(frame.as_bytes())?;
        out.flush()?;
        std::thread::sleep(Duration::from_secs(1));
    }
}

const DOING_WIDTH: usize = 60;

/// How much of a subagent's task the tables show.
const TASK_WIDTH: usize = 40;

/// The `dev top` table of the `dev/top` `roots` at `now`, in unix seconds:
/// each root, then its subagents indented under it.
fn top_lines(roots: &[Value], now: u64) -> Vec<String> {
    if roots.is_empty() {
        return vec!["no sessions".into()];
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let header = [
        "ROOT", "NAME", "AGENT", "MODEL", "STATE", "TIME", "TOOLS", "CTX", "COST", "CPU", "MEM",
        "REVIEW", "DOING",
    ];
    let mut rows = vec![header.map(String::from)];
    for root in roots {
        let path = root["root"].as_str().unwrap_or_default();
        let path = match path.strip_prefix(home.as_str()) {
            _ if root["workspace"].is_string() => place(root),
            Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
                format!("~{rest}")
            }
            _ => path.to_owned(),
        };
        top_rows(&mut rows, root, path, MAIN, now);
        for session in others(root) {
            top_rows(&mut rows, session, String::new(), &labelled(session), now);
        }
    }
    aligned(&rows)
}

/// The `dev top` rows of `session`, the entry of a root (`main`) or of one of
/// its other sessions, then its subagents'.
fn top_rows(rows: &mut Vec<[String; 13]>, root: &Value, path: String, name: &str, now: u64) {
    let mut state = state(root);
    if let Some(queued) = root["queued"].as_u64().filter(|&n| n > 0) {
        state.push_str(&format!(" +{queued}"));
    }
    let usage = &root["usage"];
    let context = match (usage["used"].as_u64(), usage["size"].as_u64()) {
        (Some(used), Some(size)) if size > 0 => format!("{}%", used * 100 / size),
        _ => "-".into(),
    };
    let cost = match (
        root["cost"]["amount"].as_f64(),
        root["cost"]["currency"].as_str(),
    ) {
        (Some(amount), Some("USD")) => format!("${amount:.2}"),
        (Some(amount), Some(currency)) => format!("{amount:.2} {currency}"),
        _ => "-".into(),
    };
    let cpu = root["cpu"]
        .as_f64()
        .map_or_else(|| "-".into(), |cpu| format!("{cpu:.1}%"));
    let memory = root["rss"].as_u64().map_or_else(|| "-".into(), bytes);
    let activity = if root["permission"] == true {
        "waiting for permission".into()
    } else if root["compacting"] == true {
        "compacting…".into()
    } else {
        cut(&root["activity"], DOING_WIDTH)
    };
    rows.push([
        path,
        name.to_owned(),
        field(&root["agent"]),
        field(&root["model"]),
        state,
        elapsed(&root["since"], now),
        field(&root["tools"]),
        context,
        cost,
        cpu,
        memory,
        waiting(&root["review_files"]),
        activity,
    ]);
    let prefix = match root["name"].as_str() {
        Some(session) if session != MAIN => format!("{session}/"),
        _ => String::new(),
    };
    for subagent in root["subagents"].as_array().into_iter().flatten() {
        let mut row: [String; 13] = Default::default();
        row[1] = format!("{prefix}{}", field(&subagent["name"]));
        row[5] = elapsed(&subagent["since"], now);
        row[6] = field(&subagent["tools"]);
        let mut doing = cut(&subagent["task"], TASK_WIDTH);
        let activity = cut(&subagent["activity"], DOING_WIDTH);
        if !activity.is_empty() {
            doing = format!("{doing} · {activity}");
        }
        row[12] = cut(&doing.into(), DOING_WIDTH);
        if subagent["background"] == true {
            row[4] = "background".into();
        }
        rows.push(row);
    }
}

/// The time since `since`, in unix seconds, as `42s`, `3m12s` or `1h05m30s`.
fn elapsed(since: &Value, now: u64) -> String {
    let Some(since) = since.as_u64() else {
        return "-".into();
    };
    let seconds = now.saturating_sub(since);
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, _) => format!("{minutes}m{seconds:02}s"),
        _ => format!("{hours}h{minutes:02}m{seconds:02}s"),
    }
}

/// A text on one line, cut to `width` characters.
fn cut(text: &Value, width: usize) -> String {
    let text = text.as_str().unwrap_or_default();
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= width {
        return line;
    }
    let mut cut: String = line.chars().take(width - 1).collect();
    cut.push('…');
    cut
}

/// `bytes` in B, K, M or G, with one decimal under 10.
fn bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for larger in ["K", "M", "G"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = larger;
    }
    if value < 10.0 && unit != "B" {
        format!("{value:.1}{unit}")
    } else {
        format!("{value:.0}{unit}")
    }
}

/// The workspace `dev logs` and `dev review` are about: that of `project`, else
/// of the current directory.
fn workspace(project: Option<PathBuf>) -> Result<PathBuf> {
    match project {
        Some(path) => match workspace_root(&path) {
            Ok(resolved) => Ok(resolved),
            Err(_) if Daemon::is_remote() || !path.as_os_str().to_string_lossy().contains('/') => {
                Ok(path)
            }
            Err(error) => Err(anyhow!(
                "cannot open the directory {}: {error}",
                path.display()
            )),
        },
        None => Ok(workspace_root(Path::new("."))?),
    }
}

fn review(project: Option<PathBuf>) -> Result<()> {
    let root = workspace(project)?;
    let Some(root) = root.to_str() else {
        bail!("{} is not valid UTF-8", root.display());
    };
    let result = Daemon::connect()?.request("dev/review", json!({ "root": root }))?;
    let files = result["files"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = io::stdout().lock();
    if files.is_empty() {
        writeln!(out, "nothing to review")?;
        return Ok(());
    }
    let rows: Vec<[String; 3]> = files
        .iter()
        .map(|file| {
            let mut path = field(&file["path"]);
            if let Some(skipped) = file["skipped"].as_str() {
                path.push_str(&format!("  ({skipped})"));
            }
            [field(&file["status"]), field(&file["hunks"]), path]
        })
        .collect();
    for line in aligned(&rows) {
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(())
}

fn logs(name: Option<String>, project: Option<PathBuf>, follow: bool) -> Result<()> {
    let root = workspace(project)?;
    let Some(root_str) = root.to_str() else {
        bail!("{} is not valid UTF-8", root.display());
    };
    let mut daemon = Daemon::connect()?;
    let listed = daemon.request("dev/session/list", json!({ "root": root_str }))?;
    let sessions: Vec<&str> = listed["sessions"]
        .as_array()
        .map(|sessions| sessions.iter().filter_map(|s| s["name"].as_str()).collect())
        .unwrap_or_default();
    let (session, subagent) = address(name.as_deref(), &sessions)?;
    let replay = daemon.request(
        "dev/subscribe",
        json!({ "root": root_str, "session": session }),
    )?;

    let events = replay["events"].as_array().map_or(&[][..], Vec::as_slice);
    let permissions = replay["permissions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut subagents = Subagents::default();
    for event in events {
        subagents.track(event);
    }
    let view = match subagent {
        None => View::Main,
        Some(name) => match subagents.find(name) {
            Ok(id) => View::Subagent(id),
            Err(error) if session == MAIN && sessions.len() > 1 => {
                bail!(
                    "{error}\nnor a session named {name}; the sessions are: {}",
                    sessions.join(", ")
                )
            }
            Err(error) => return Err(error),
        },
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
    if follow && main && replay["session"]["compacting"] == true {
        out.compacting()?;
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

/// `dev logs --archive`: what the session `session` of the workspace at
/// `project`, which may be gone, left in the archives.
fn archived(session: Option<String>, project: Option<PathBuf>) -> Result<()> {
    let root = match project {
        Some(path) => workspace_root(&path).unwrap_or(path),
        None => workspace_root(Path::new("."))?,
    };
    let Some(root_str) = root.to_str() else {
        bail!("{} is not valid UTF-8", root.display());
    };
    let read = Daemon::connect()?.request(
        "dev/archive/read",
        json!({ "root": root_str, "session": session }),
    )?;
    let events = read["events"].as_array().map_or(&[][..], Vec::as_slice);
    let mut subagents = Subagents::default();
    for event in events {
        subagents.track(event);
    }
    if read["earlier"] == true {
        let _ = writeln!(
            io::stderr(),
            "dev: the end of a longer conversation: dev-archive restore gets all of it"
        );
    }
    let stdout = io::stdout();
    let color = stdout.is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut out = Renderer::new(stdout.lock(), color, root.clone(), View::Main, subagents);
    for event in events {
        out.update(event, false)?;
    }
    out.finish()?;
    Ok(())
}

/// `20261217T191045Z` as `2026-12-17 19:10`.
fn stamped(stamp: &str) -> String {
    match (
        stamp.get(..4),
        stamp.get(4..6),
        stamp.get(6..8),
        stamp.get(9..11),
        stamp.get(11..13),
    ) {
        (Some(year), Some(month), Some(day), Some(hour), Some(minute)) => {
            format!("{year}-{month}-{day} {hour}:{minute}")
        }
        _ => stamp.to_owned(),
    }
}

/// `dev archives`.
fn archives() -> Result<()> {
    const TITLE: usize = 60;
    let listed = Daemon::connect()?.request("dev/archives", json!({}))?;
    let archives = listed["archives"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = io::stdout().lock();
    if archives.is_empty() {
        writeln!(out, "no archives")?;
        return Ok(());
    }
    let rows: Vec<[String; 4]> = archives
        .iter()
        .map(|archive| {
            let mut session = field(&archive["session"]);
            match archive["live"].as_str() {
                Some(name) if name != session => session.push_str(&format!(" ({name})")),
                _ => {}
            }
            let title = archive["title"].as_str().unwrap_or("");
            let mut title: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
            if title.chars().count() > TITLE {
                title = title.chars().take(TITLE - 1).collect();
                title.push('…');
            }
            [
                stamped(archive["last"].as_str().unwrap_or("")),
                session,
                field(&archive["root"]),
                title,
            ]
        })
        .collect();
    for line in aligned(&rows) {
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(())
}

/// The session and the subagent `dev logs NAME` is about, `sessions` being
/// those of the workspace: `main` or another session by its name, `SESSION/NAME`
/// a subagent of that session, any other NAME one of main.
fn address<'a>(name: Option<&'a str>, sessions: &[&str]) -> Result<(&'a str, Option<&'a str>)> {
    let Some(name) = name else {
        return Ok((MAIN, None));
    };
    let (session, subagent) = match name.split_once('/') {
        Some((session, subagent)) => (session, Some(subagent)),
        None if name == MAIN || sessions.contains(&name) => (name, None),
        None => (MAIN, Some(name)),
    };
    if !sessions.contains(&session) && session != MAIN {
        bail!(
            "no session named {session}; the sessions are: {}",
            sessions.join(", ")
        );
    }
    Ok((session, subagent.filter(|subagent| !subagent.is_empty())))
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

enum Transport {
    Unix {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    },
    Remote(SyncWsClient),
}

struct Daemon {
    transport: Transport,
    next_id: i32,
}

impl Daemon {
    fn remote_target() -> Option<String> {
        if let Some(flag) = REMOTE_FLAG.get() {
            return Some(flag.clone());
        }
        std::env::var("DEV_REMOTE")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    pub fn is_remote() -> bool {
        Self::remote_target().is_some()
    }

    /// Connects to a running daemon (over WebSocket if `--remote` / `$DEV_REMOTE` is set, else local Unix socket).
    pub fn connect() -> Result<Self> {
        if let Some(raw_url) = Self::remote_target() {
            let parsed =
                RemoteUrl::parse(&raw_url).map_err(|e| anyhow!("invalid remote URL: {e}"))?;
            let env_token = std::env::var("DEV_REMOTE_TOKEN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let ws = SyncWsClient::connect(&parsed, env_token.as_deref()).map_err(|e| {
                anyhow!(
                    "cannot reach remote dev-daemon at {}: {e}",
                    parsed.host_port
                )
            })?;
            return Ok(Self {
                transport: Transport::Remote(ws),
                next_id: 0,
            });
        }
        Self::connect_local()
    }

    /// Connects strictly to the local host's Unix socket (`dev remote` management commands).
    pub fn connect_local() -> Result<Self> {
        let socket = dev_socket::socket_path()?;
        let stream = UnixStream::connect(&socket).map_err(|e| not_running(&socket, &e))?;
        let reader = BufReader::new(stream.try_clone().map_err(lost)?);
        Ok(Self {
            transport: Transport::Unix {
                reader,
                writer: stream,
            },
            next_id: 0,
        })
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let num_id = self.next_id;
        match &mut self.transport {
            Transport::Unix { reader, writer } => {
                let id = RequestId::from(num_id);
                Message::from(Request::new(id.clone(), method.into(), params))
                    .write(writer)
                    .map_err(lost)?;
                loop {
                    match Message::read(reader).map_err(lost)? {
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
            Transport::Remote(ws) => {
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": num_id,
                    "method": method,
                    "params": params,
                });
                ws.send_text(&payload.to_string()).map_err(lost)?;
                loop {
                    let Some(text) = ws.read_text().map_err(lost)? else {
                        bail!("dev-daemon closed the connection");
                    };
                    let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if msg.get("id").and_then(Value::as_i64) == Some(i64::from(num_id)) {
                        if let Some(err) = msg.get("error") {
                            let m = err["message"].as_str().unwrap_or("RPC error");
                            bail!("{method} failed: {m}");
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
            }
        }
    }

    /// The next notification; `None` once the daemon has gone away.
    fn notification(&mut self) -> Result<Option<Notification>> {
        match &mut self.transport {
            Transport::Unix { reader, .. } => loop {
                match Message::read(reader) {
                    Ok(Some(Message::Notification(notification))) => {
                        return Ok(Some(notification));
                    }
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
            },
            Transport::Remote(ws) => loop {
                match ws.read_text() {
                    Ok(Some(text)) => {
                        if let Ok(msg) = serde_json::from_str::<Value>(&text)
                            && msg.get("id").is_none()
                            && let Some(method) = msg.get("method").and_then(Value::as_str)
                        {
                            let params = msg.get("params").cloned().unwrap_or(Value::Null);
                            return Ok(Some(Notification::new(method.to_owned(), params)));
                        }
                    }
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
            },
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
