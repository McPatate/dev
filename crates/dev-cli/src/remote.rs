//! `dev remote`: configure, inspect, pair (QR code), notify, and install the
//! always-up service for `dev-daemon` Remote Control.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use dev_socket::qr::QrCode;
use dev_socket::ws::write_new_token;
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::Daemon;

pub enum RemoteCmd {
    Status {
        no_qr: bool,
    },
    Enable {
        bind: String,
        url: Option<String>,
        prevent_sleep: Option<bool>,
        no_qr: bool,
    },
    Disable,
    RotateToken {
        no_qr: bool,
    },
    Notify(NotifyArgs),
    Service(ServiceCmd),
}

#[derive(Default)]
pub struct NotifyArgs {
    discord: Option<Option<String>>,
    telegram: Option<Option<(String, String)>>,
    webhook: Option<Option<String>>,
    min_turn_secs: Option<u64>,
    always_notify: Option<bool>,
    test: bool,
}

pub enum ServiceCmd {
    Install { no_start: bool },
    Uninstall { no_stop: bool },
    Print,
}

pub fn parse(args: Vec<OsString>) -> Result<RemoteCmd, String> {
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(RemoteCmd::Status { no_qr: false });
    };
    match first.to_str() {
        Some("--no-qr") => {
            if let Some(extra) = iter.next() {
                return Err(format!("unexpected argument {}", extra.display()));
            }
            Ok(RemoteCmd::Status { no_qr: true })
        }
        Some("status") => {
            let mut no_qr = false;
            for arg in iter {
                match arg.to_str() {
                    Some("--no-qr") => no_qr = true,
                    _ => return Err(format!("unexpected argument {}", arg.display())),
                }
            }
            Ok(RemoteCmd::Status { no_qr })
        }
        Some("enable") => {
            let mut bind = None;
            let mut url = None;
            let mut prevent_sleep = None;
            let mut no_qr = false;
            while let Some(arg) = iter.next() {
                match arg.to_str() {
                    Some("--url") => {
                        let v = iter
                            .next()
                            .and_then(|s| s.into_string().ok())
                            .ok_or_else(|| "--url needs a URL".to_owned())?;
                        url = Some(v);
                    }
                    Some("--prevent-sleep") => prevent_sleep = Some(true),
                    Some("--allow-sleep") => prevent_sleep = Some(false),
                    Some("--no-qr") => no_qr = true,
                    Some(opt) if opt.starts_with('-') => {
                        return Err(format!("unknown option {opt}"));
                    }
                    Some(addr) if bind.is_none() => bind = Some(addr.to_owned()),
                    _ => return Err(format!("unexpected argument {}", arg.display())),
                }
            }
            Ok(RemoteCmd::Enable {
                bind: bind.unwrap_or_else(|| "127.0.0.1:7420".to_owned()),
                url,
                prevent_sleep,
                no_qr,
            })
        }
        Some("disable") => {
            if let Some(extra) = iter.next() {
                return Err(format!("unexpected argument {}", extra.display()));
            }
            Ok(RemoteCmd::Disable)
        }
        Some("rotate-token") => {
            let mut no_qr = false;
            for arg in iter {
                match arg.to_str() {
                    Some("--no-qr") => no_qr = true,
                    _ => return Err(format!("unexpected argument {}", arg.display())),
                }
            }
            Ok(RemoteCmd::RotateToken { no_qr })
        }
        Some("notify") => {
            let mut na = NotifyArgs::default();
            while let Some(arg) = iter.next() {
                match arg.to_str() {
                    Some("--discord") => {
                        let v = iter
                            .next()
                            .and_then(|s| s.into_string().ok())
                            .ok_or_else(|| "--discord needs a WEBHOOK_URL".to_owned())?;
                        na.discord = Some(Some(v));
                    }
                    Some("--clear-discord") => na.discord = Some(None),
                    Some("--telegram") => {
                        let tok = iter
                            .next()
                            .and_then(|s| s.into_string().ok())
                            .ok_or_else(|| "--telegram needs BOT_TOKEN CHAT_ID".to_owned())?;
                        let chat = iter
                            .next()
                            .and_then(|s| s.into_string().ok())
                            .ok_or_else(|| "--telegram needs CHAT_ID".to_owned())?;
                        na.telegram = Some(Some((tok, chat)));
                    }
                    Some("--clear-telegram") => na.telegram = Some(None),
                    Some("--webhook") => {
                        let v = iter
                            .next()
                            .and_then(|s| s.into_string().ok())
                            .ok_or_else(|| "--webhook needs a URL".to_owned())?;
                        na.webhook = Some(Some(v));
                    }
                    Some("--clear-webhook") => na.webhook = Some(None),
                    Some("--min-turn-secs") => {
                        let v = iter
                            .next()
                            .and_then(|s| s.into_string().ok())
                            .ok_or_else(|| "--min-turn-secs needs SECONDS".to_owned())?;
                        let secs = v
                            .parse::<u64>()
                            .map_err(|_| format!("invalid seconds: {v}"))?;
                        na.min_turn_secs = Some(secs);
                    }
                    Some("--always") => na.always_notify = Some(true),
                    Some("--unattended-only") => na.always_notify = Some(false),
                    Some("--test") => na.test = true,
                    _ => return Err(format!("unknown option {}", arg.display())),
                }
            }
            Ok(RemoteCmd::Notify(na))
        }
        Some("service") => {
            let Some(sub) = iter.next() else {
                return Err("service expects install, uninstall or print".into());
            };
            match sub.to_str() {
                Some("install") => {
                    let mut no_start = false;
                    for a in iter {
                        match a.to_str() {
                            Some("--no-start") => no_start = true,
                            _ => return Err(format!("unexpected argument {}", a.display())),
                        }
                    }
                    Ok(RemoteCmd::Service(ServiceCmd::Install { no_start }))
                }
                Some("uninstall") => {
                    let mut no_stop = false;
                    for a in iter {
                        match a.to_str() {
                            Some("--no-stop") => no_stop = true,
                            _ => return Err(format!("unexpected argument {}", a.display())),
                        }
                    }
                    Ok(RemoteCmd::Service(ServiceCmd::Uninstall { no_stop }))
                }
                Some("print") => Ok(RemoteCmd::Service(ServiceCmd::Print)),
                _ => Err(format!("unknown service subcommand {}", sub.display())),
            }
        }
        _ => Err(format!("unknown remote subcommand {}", first.display())),
    }
}

pub fn run(cmd: RemoteCmd) -> Result<()> {
    match cmd {
        RemoteCmd::Status { no_qr } => status(no_qr),
        RemoteCmd::Enable {
            bind,
            url,
            prevent_sleep,
            no_qr,
        } => {
            edit_config("remote", |remote| {
                remote["bind"] = value(bind);
                if let Some(url) = url {
                    remote["url"] = value(url);
                }
                if let Some(ps) = prevent_sleep {
                    remote["prevent_sleep"] = value(ps);
                }
            })?;
            reload_if_running()?;
            status(no_qr)
        }
        RemoteCmd::Disable => {
            edit_config("remote", |remote| {
                remote.remove("bind");
            })?;
            reload_if_running()?;
            writeln!(io::stdout(), "remote control disabled")?;
            Ok(())
        }
        RemoteCmd::RotateToken { no_qr } => {
            if let Ok(mut daemon) = Daemon::connect_local() {
                let st = daemon.request("dev/remote/rotateToken", json!({}))?;
                print_status(&st, no_qr)?;
            } else {
                let path = token_file_path()?;
                let _ = write_fresh_token(&path)?;
                writeln!(
                    io::stdout(),
                    "rotated {} (dev-daemon is not running)",
                    path.display()
                )?;
                status(no_qr)?;
            }
            Ok(())
        }
        RemoteCmd::Notify(args) => run_notify(args),
        RemoteCmd::Service(svc) => run_service(svc),
    }
}

fn status(no_qr: bool) -> Result<()> {
    if let Ok(mut daemon) = Daemon::connect_local() {
        let st = daemon.request("dev/remote/status", json!({}))?;
        return print_status(&st, no_qr);
    }
    // Offline fallback when dev-daemon is not running yet.
    let cfg_path = dev_socket::config_path()?;
    let text = fs::read_to_string(&cfg_path).unwrap_or_default();
    let doc = text.parse::<DocumentMut>().unwrap_or_default();
    let bind = doc
        .get("remote")
        .and_then(|r| r.get("bind"))
        .and_then(Item::as_str)
        .filter(|s| !s.trim().is_empty());
    let url = doc
        .get("remote")
        .and_then(|r| r.get("url"))
        .and_then(Item::as_str)
        .filter(|s| !s.trim().is_empty());
    let tok_path = token_file_path()?;
    let token = match fs::read_to_string(&tok_path) {
        Ok(s) if s.trim().len() >= 16 => s.trim().to_owned(),
        _ => write_fresh_token(&tok_path)?,
    };
    let mut out = io::stdout().lock();
    writeln!(out, "daemon:  stopped")?;
    match bind {
        Some(b) => {
            let base = url
                .map(str::to_owned)
                .unwrap_or_else(|| format!("http://{b}"));
            let pairing = format!("{}/#t={token}", base.trim_end_matches('/'));
            writeln!(out, "bind:    {b} (configured)")?;
            writeln!(out, "url:     {pairing}")?;
            if !no_qr && let Some(qr) = QrCode::encode(pairing.as_bytes()) {
                writeln!(out)?;
                write!(out, "{}", qr.render_unicode())?;
            }
        }
        None => {
            writeln!(
                out,
                "remote:  disabled (run `dev remote enable 0.0.0.0:7420 --url http://<wg-ip>:7420`)"
            )?;
        }
    }
    Ok(())
}

fn print_status(st: &Value, no_qr: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    let listening = st["listening"].as_str();
    let enabled = st["enabled"].as_bool().unwrap_or(false);
    if let Some(addr) = listening {
        let clients = st["connected_clients"].as_u64().unwrap_or(0);
        let sleep = if st["prevent_sleep"].as_bool().unwrap_or(false) {
            "inhibited"
        } else {
            "normal"
        };
        writeln!(
            out,
            "remote:  listening on {addr} ({clients} connected, sleep {sleep})"
        )?;
    } else if enabled {
        let err = st["error"].as_str().unwrap_or("not bound");
        writeln!(out, "remote:  error ({err})")?;
    } else {
        writeln!(
            out,
            "remote:  disabled (run `dev remote enable 127.0.0.1:7420`)"
        )?;
    }

    let n = &st["notify"];
    if n.is_object() {
        let mut channels = Vec::new();
        if n["discord"] == true {
            channels.push("discord");
        }
        if n["telegram"] == true {
            channels.push("telegram");
        }
        if n["webhook"] == true {
            channels.push("webhook");
        }
        if channels.is_empty() {
            writeln!(out, "notify:  off")?;
        } else {
            let min_s = n["min_turn_secs"].as_u64().unwrap_or(20);
            writeln!(out, "notify:  {} (turns >= {min_s}s)", channels.join(", "))?;
        }
    }

    if let Some(pairing) = st["pairing_url"].as_str() {
        writeln!(out, "pair:    {pairing}")?;
        let loopback = pairing.starts_with("http://127.") || pairing.starts_with("http://[::1]");
        if loopback
            && listening.is_some_and(|addr| !addr.starts_with("127.") && !addr.starts_with("[::1]"))
        {
            writeln!(
                out,
                "         (this host only: `dev remote enable {} --url http://<address>:<port>` to pair another device)",
                st["bind"].as_str().unwrap_or("HOST:PORT")
            )?;
        }
        if !no_qr {
            if let Some(qr) = st["qr_unicode"].as_str() {
                writeln!(out)?;
                write!(out, "{qr}")?;
            } else if let Some(code) = QrCode::encode(pairing.as_bytes()) {
                writeln!(out)?;
                write!(out, "{}", code.render_unicode())?;
            }
        }
    }
    Ok(())
}

fn run_notify(args: NotifyArgs) -> Result<()> {
    let changed_cfg = args.discord.is_some()
        || args.telegram.is_some()
        || args.webhook.is_some()
        || args.min_turn_secs.is_some()
        || args.always_notify.is_some();

    if changed_cfg {
        edit_config("remote", |remote| {
            let notify = remote
                .entry("notify")
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .expect("notify is a table");
            if let Some(discord) = args.discord {
                match discord {
                    Some(url) => notify["discord_webhook"] = value(url),
                    None => {
                        notify.remove("discord_webhook");
                    }
                }
            }
            if let Some(telegram) = args.telegram {
                match telegram {
                    Some((tok, chat)) => {
                        notify["telegram_bot_token"] = value(tok);
                        notify["telegram_chat_id"] = value(chat);
                    }
                    None => {
                        notify.remove("telegram_bot_token");
                        notify.remove("telegram_chat_id");
                    }
                }
            }
            if let Some(wh) = args.webhook {
                match wh {
                    Some(url) => notify["webhook_url"] = value(url),
                    None => {
                        notify.remove("webhook_url");
                    }
                }
            }
            if let Some(secs) = args.min_turn_secs {
                notify["min_turn_secs"] = value(secs as i64);
            }
            if let Some(always) = args.always_notify {
                notify["always_notify"] = value(always);
            }
        })?;
        reload_if_running()?;
    }

    if args.test {
        let mut daemon = Daemon::connect_local()?;
        let res = daemon.request("dev/remote/testNotify", json!({}))?;
        if res["sent"] == true {
            writeln!(io::stdout(), "test notification delivered")?;
        } else {
            let errs = res["errors"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .unwrap_or_default();
            bail!("notification delivery failed: {errs}");
        }
    } else {
        status(true)?;
    }
    Ok(())
}

fn run_service(cmd: ServiceCmd) -> Result<()> {
    let daemon_bin = find_daemon_binary()?;
    match cmd {
        ServiceCmd::Print => {
            write!(io::stdout(), "{}", render_service_file(&daemon_bin))?;
            Ok(())
        }
        ServiceCmd::Install { no_start } => {
            let unit_path = service_file_path()?;
            if let Some(parent) = unit_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&unit_path, render_service_file(&daemon_bin))
                .with_context(|| format!("cannot write {}", unit_path.display()))?;
            writeln!(io::stdout(), "wrote {}", unit_path.display())?;
            if !no_start {
                activate_service(&unit_path)?;
            }
            if cfg!(target_os = "linux") {
                writeln!(
                    io::stdout(),
                    "to keep it running while you are logged out: loginctl enable-linger"
                )?;
            }
            Ok(())
        }
        ServiceCmd::Uninstall { no_stop } => {
            let unit_path = service_file_path()?;
            if !no_stop && unit_path.exists() {
                let _ = deactivate_service(&unit_path);
            }
            match fs::remove_file(&unit_path) {
                Ok(()) => writeln!(io::stdout(), "removed {}", unit_path.display())?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    writeln!(io::stdout(), "service is not installed")?;
                }
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
    }
}

fn find_daemon_binary() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("dev-daemon");
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("dev-daemon");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!("cannot locate dev-daemon binary alongside `dev` or on PATH")
}

fn service_file_path() -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?);
    if cfg!(target_os = "macos") {
        Ok(home.join("Library/LaunchAgents/io.dev.daemon.plist"))
    } else {
        let cfg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Ok(cfg.join("systemd/user/dev-daemon.service"))
    }
}

fn render_service_file(daemon_bin: &Path) -> String {
    let bin = daemon_bin.display();
    let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    if cfg!(target_os = "macos") {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>io.dev.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>--foreground</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>DEV_IDLE_STOP_SECS</key>
    <string>0</string>
    <key>PATH</key>
    <string>{path_env}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
</dict>
</plist>
"#
        )
    } else {
        format!(
            "[Unit]\n\
             Description=dev coding agent daemon\n\n\
             [Service]\n\
             Type=simple\n\
             Environment=DEV_IDLE_STOP_SECS=0\n\
             Environment=\"PATH={path_env}\"\n\
             ExecStart={bin} --foreground\n\
             Restart=always\n\
             RestartSec=2\n\n\
             [Install]\n\
             WantedBy=default.target\n"
        )
    }
}

fn activate_service(unit_path: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(unit_path)
            .output();
        let status = Command::new("launchctl")
            .args(["load", "-w"])
            .arg(unit_path)
            .status()
            .context("cannot run launchctl")?;
        if !status.success() {
            bail!("launchctl load failed");
        }
    } else {
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        let status = Command::new("systemctl")
            .args(["--user", "enable", "--now", "dev-daemon.service"])
            .status()
            .context("cannot run systemctl --user")?;
        if !status.success() {
            bail!("systemctl --user enable --now dev-daemon.service failed");
        }
    }
    Ok(())
}

fn deactivate_service(unit_path: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(unit_path)
            .status();
    } else {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", "dev-daemon.service"])
            .status();
    }
    Ok(())
}

/// Rewrites the table `name` of dev's config file, which is made if need be.
pub fn edit_config(name: &str, mutate: impl FnOnce(&mut Table)) -> Result<()> {
    let path = dev_socket::config_path()?;
    let existing = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut doc: DocumentMut = existing
        .parse()
        .with_context(|| format!("cannot parse {}", path.display()))?;
    let table = doc
        .entry(name)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow!("[{name}] in {} is not a table", path.display()))?;
    mutate(table);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, doc.to_string())
        .with_context(|| format!("cannot write {}", path.display()))?;
    // [remote.notify] holds a bot token and webhook URLs.
    fs::set_permissions(&path, Permissions::from_mode(0o600))
        .with_context(|| format!("cannot restrict {}", path.display()))?;
    Ok(())
}

fn reload_if_running() -> Result<()> {
    if let Ok(mut daemon) = Daemon::connect_local() {
        daemon.request("dev/remote/reload", json!({}))?;
    }
    Ok(())
}

/// The daemon's state directory, made if need be.
pub fn state_dir() -> Result<PathBuf> {
    let sock = dev_socket::socket_path()?;
    let parent = sock
        .parent()
        .ok_or_else(|| anyhow!("socket path has no parent"))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    Ok(parent.to_path_buf())
}

fn token_file_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("remote.token"))
}

fn write_fresh_token(path: &Path) -> Result<String> {
    write_new_token(path).with_context(|| format!("cannot write {}", path.display()))
}
