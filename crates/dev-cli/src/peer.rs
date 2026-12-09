//! `dev peer`: the other hosts' daemons this one reaches. A peer is declared
//! as `[peers.NAME]` in dev's config file; its token is kept apart, in
//! `peers/NAME.token` of the daemon's state directory.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use dev_socket::ws::RemoteUrl;
use serde_json::{Value, json};
use toml_edit::{Item, Table, value};

use crate::Daemon;
use crate::remote::{edit_config, state_dir};

pub enum Peer {
    List,
    Add {
        name: String,
        url: String,
        prefer: bool,
    },
    Remove {
        name: String,
    },
}

pub fn parse(rest: Vec<OsString>) -> Result<Peer, String> {
    let mut words = Vec::new();
    let mut prefer = false;
    for arg in rest {
        match arg.to_str() {
            Some("--prefer") => prefer = true,
            Some(option) if option.starts_with('-') => {
                return Err(format!("unknown option {option}"));
            }
            Some(word) => words.push(word.to_owned()),
            None => return Err(format!("unexpected argument {}", arg.display())),
        }
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let peer = match words[..] {
        [] | ["list"] => Peer::List,
        ["add", name, url] => Peer::Add {
            name: name.to_owned(),
            url: url.to_owned(),
            prefer,
        },
        ["remove", name] => Peer::Remove {
            name: name.to_owned(),
        },
        ["add", ..] => return Err("peer add expects NAME URL".into()),
        ["remove", ..] => return Err("peer remove expects NAME".into()),
        [other, ..] => return Err(format!("unknown peer subcommand {other}")),
    };
    if prefer && !matches!(peer, Peer::Add { .. }) {
        return Err("--prefer goes with peer add".into());
    }
    Ok(peer)
}

pub fn run(peer: Peer) -> Result<()> {
    match peer {
        Peer::List => list(),
        Peer::Add { name, url, prefer } => add(&name, &url, prefer),
        Peer::Remove { name } => remove(&name),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn token_file(name: &str) -> Result<PathBuf> {
    let dir = state_dir()?.join("peers");
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    Ok(dir.join(format!("{name}.token")))
}

fn add(name: &str, url: &str, prefer: bool) -> Result<()> {
    if !valid_name(name) {
        bail!("a peer's name is letters, digits, - and _");
    }
    let parsed = RemoteUrl::parse(url).map_err(|error| anyhow::anyhow!("{url}: {error}"))?;
    let token = parsed
        .token
        .or_else(|| std::env::var("DEV_REMOTE_TOKEN").ok())
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty());
    let Some(token) = token else {
        bail!(
            "{url} has no token: give the pair URL that `dev remote` prints on that host \
             (http://HOST:PORT/#t=TOKEN), or set DEV_REMOTE_TOKEN"
        );
    };
    let path = token_file(name)?;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    writeln!(file, "{token}")?;

    let address = format!("ws://{}", parsed.host_port);
    edit_config("peers", |peers| {
        let mut peer = Table::new();
        peer["url"] = value(&address);
        if prefer {
            peer["prefer"] = value(true);
        }
        peers[name] = Item::Table(peer);
    })?;
    reload()?;
    writeln!(io::stdout(), "{name}: {address}")?;
    Ok(())
}

fn remove(name: &str) -> Result<()> {
    if !valid_name(name) {
        bail!("a peer's name is letters, digits, - and _");
    }
    let mut known = false;
    edit_config("peers", |peers| known = peers.remove(name).is_some())?;
    match fs::remove_file(token_file(name)?) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if !known {
        bail!("there is no peer named {name}");
    }
    reload()?;
    writeln!(io::stdout(), "removed {name}")?;
    Ok(())
}

fn reload() -> Result<()> {
    if let Ok(mut daemon) = Daemon::connect_local() {
        daemon.request("dev/peers/reload", json!({}))?;
    }
    Ok(())
}

fn list() -> Result<()> {
    let mut daemon = Daemon::connect_local()?;
    let listed = daemon.request("dev/peers", json!({}))?;
    let peers = listed["peers"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = io::stdout().lock();
    if peers.is_empty() {
        writeln!(out, "no peers (see `dev peer add`)")?;
    }
    let width = peers
        .iter()
        .filter_map(|peer| peer["name"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(0);
    for peer in peers {
        let text = |key: &str| peer[key].as_str().unwrap_or_default();
        let mut line = format!(
            "{:width$}  {}  {}",
            text("name"),
            text("url"),
            text("state")
        );
        if let Some(error) = peer["error"].as_str() {
            line.push_str(&format!(" ({error})"));
        }
        if peer["prefer"] == Value::Bool(true) {
            line.push_str(", preferred");
        }
        writeln!(out, "{line}")?;
    }
    Ok(())
}
