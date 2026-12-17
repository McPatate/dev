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
        ssh: Option<String>,
    },
    Remove {
        name: String,
    },
    Open {
        name: String,
        workspace: Option<String>,
    },
}

pub fn parse(rest: Vec<OsString>) -> Result<Peer, String> {
    let mut words = Vec::new();
    let mut prefer = false;
    let mut ssh = None;
    let mut rest = rest.into_iter();
    while let Some(arg) = rest.next() {
        match arg.to_str() {
            Some("--prefer") => prefer = true,
            Some("--ssh") => {
                let dest = rest.next().and_then(|dest| dest.into_string().ok());
                ssh = Some(dest.ok_or("--ssh expects where ssh reaches the peer")?);
            }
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
            ssh: ssh.take(),
        },
        ["remove", name] => Peer::Remove {
            name: name.to_owned(),
        },
        ["open", name] => Peer::Open {
            name: name.to_owned(),
            workspace: None,
        },
        ["open", name, workspace] => Peer::Open {
            name: name.to_owned(),
            workspace: Some(workspace.to_owned()),
        },
        ["add", ..] => return Err("peer add expects NAME URL".into()),
        ["remove", ..] => return Err("peer remove expects NAME".into()),
        ["open", ..] => return Err("peer open expects NAME [WORKSPACE]".into()),
        [other, ..] => return Err(format!("unknown peer subcommand {other}")),
    };
    if (prefer || ssh.is_some()) && !matches!(peer, Peer::Add { .. }) {
        return Err("--prefer and --ssh go with peer add".into());
    }
    Ok(peer)
}

pub fn run(peer: Peer) -> Result<()> {
    match peer {
        Peer::List => list(),
        Peer::Add {
            name,
            url,
            prefer,
            ssh,
        } => add(&name, &url, prefer, ssh.as_deref()),
        Peer::Remove { name } => remove(&name),
        Peer::Open { name, workspace } => open(&name, workspace.as_deref()),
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

fn add(name: &str, url: &str, prefer: bool, ssh: Option<&str>) -> Result<()> {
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
        if let Some(ssh) = ssh {
            peer["ssh"] = value(ssh);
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

/// Where ssh reaches the peer `name`: the `ssh` of its declaration, else the
/// host of its `url`.
fn ssh_of(name: &str, url: &str) -> Result<String> {
    let path = dev_socket::config_path()?;
    let config = fs::read_to_string(&path).unwrap_or_default();
    let declared = config
        .parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|doc| {
            Some(
                doc.get("peers")?
                    .get(name)?
                    .get("ssh")?
                    .as_str()?
                    .to_owned(),
            )
        });
    if let Some(declared) = declared {
        return Ok(declared);
    }
    let known = std::process::Command::new("ssh")
        .args(["-G", name])
        .output()
        .is_ok_and(|told| {
            String::from_utf8_lossy(&told.stdout)
                .lines()
                .filter_map(|line| line.strip_prefix("hostname "))
                .any(|host| host != name)
        });
    if known {
        return Ok(name.to_owned());
    }
    let parsed = RemoteUrl::parse(url).map_err(|error| anyhow::anyhow!("{url}: {error}"))?;
    let host = parsed
        .host_port
        .rsplit_once(':')
        .map_or(parsed.host_port.as_str(), |(host, _)| host);
    Ok(host.to_owned())
}

/// What ssh runs on the peer to open the editor in `dir`: through the shell
/// the user gets when logging in there, interactive too, as the editor is the
/// one its startup files put first on the path. What those files print is
/// dropped: it would stay on the screen once the editor is left. With `agent`, the ssh agent
/// of the peer's daemon, git reaches its remotes from that editor as the
/// daemon does, unless the session has an agent of its own.
fn editor_in(dir: &str, agent: Option<&str>) -> String {
    let quoted = |text: &str| text.replace('\'', r"'\''");
    let agent = agent.map_or_else(String::new, |agent| {
        format!(
            r#"{{ [ -n "$SSH_AUTH_SOCK" ] || export SSH_AUTH_SOCK='{}'; }} && "#,
            quoted(agent)
        )
    });
    format!(
        r#"cd '{}' && {agent}exec "${{SHELL:-sh}}" -lic 'exec nvim </dev/tty >/dev/tty 2>&1' >/dev/null 2>&1"#,
        quoted(dir)
    )
}

/// `dev peer open`: the editor of the peer, over ssh, in a workspace of its
/// own: the files, git and the PRs under review are at hand there as they are
/// here for a local one. Without a workspace, lists those of the peer.
fn open(name: &str, workspace: Option<&str>) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let mut daemon = Daemon::connect_local()?;
    let peers = daemon.request("dev/peers", json!({}))?;
    let peer = peers["peers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|peer| peer["name"] == name)
        .with_context(|| format!("there is no peer named {name}"))?;
    let listed = daemon.request("dev/workspaces", json!({ "host": name }))?;
    let workspaces = listed["workspaces"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let Some(wanted) = workspace else {
        let mut out = io::stdout().lock();
        if workspaces.is_empty() {
            writeln!(out, "{name} has no workspace")?;
        }
        for workspace in workspaces {
            let text = |key: &str| workspace[key].as_str().unwrap_or_default();
            writeln!(out, "{}  {}", text("name"), text("home"))?;
        }
        return Ok(());
    };
    let found = workspaces
        .iter()
        .find(|workspace| workspace["name"] == wanted || workspace["home"] == wanted)
        .with_context(|| format!("{name} has no workspace {wanted}: see `dev peer open {name}`"))?;
    let dir = found["cwd"]
        .as_str()
        .or(found["home"].as_str())
        .context("the workspace has no directory")?;
    let dest = ssh_of(name, peer["url"].as_str().unwrap_or_default())?;
    // An older daemon does not say.
    let host = daemon.request("dev/host", json!({ "host": name })).ok();
    let agent = host.as_ref().and_then(|host| host["agent"].as_str());
    let error = std::process::Command::new("ssh")
        .args(["-qt", &dest, &editor_in(dir, agent)])
        .exec();
    Err(error).context("cannot run ssh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_editor_opens_in_the_workspace_s_directory() {
        assert_eq!(
            editor_in("/srv/it's here", None),
            r#"cd '/srv/it'\''s here' && exec "${SHELL:-sh}" -lic 'exec nvim </dev/tty >/dev/tty 2>&1' >/dev/null 2>&1"#
        );
        assert_eq!(
            editor_in("/srv", Some("/run/user/1000/gcr/ssh")),
            r#"cd '/srv' && { [ -n "$SSH_AUTH_SOCK" ] || export SSH_AUTH_SOCK='/run/user/1000/gcr/ssh'; } && exec "${SHELL:-sh}" -lic 'exec nvim </dev/tty >/dev/tty 2>&1' >/dev/null 2>&1"#
        );
    }
}
