//! Messages between sessions: what one session's agent sends another (of its
//! workspace or of another) through `dev mcp`'s `send_message`, or an editor
//! through `dev/session/tell`.
//!
//! A message in `now` mode goes as a user's raw prompt does: it starts a turn
//! in an idle session (a closed one is opened again), is steered into the
//! running one when its agent can take it, and else waits behind it. In
//! `queue` mode it always waits behind the running turn, in arrival order with
//! the user's own queued prompts. A `draft` does not run: it is kept for the
//! editor to place in the target's input. The default mode is `now`, or
//! `$DEV_MESSAGE_MODE`.
//!
//! Each hop of a chain of turns started by messages counts one more than the
//! turn that sent it, a user prompt counting 0; a steered message is a hop
//! too, the turn it lands in counting from then on the most of its own hops
//! and the message's. Past the cap (`$DEV_MESSAGE_HOPS`, default 10), a
//! message is held for the user to release or drop. Both transcripts record
//! it: `message_sent` in the sender's, `message_received` in the target's.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::conversation::Conversation;
use crate::sessions;
use crate::state::{Daemon, Root, now};
use crate::store::{self, Message};
use crate::turn::{self, Incoming};
use crate::wire::{self, RpcError};

/// The largest message, in bytes.
pub const LIMIT: usize = 512 * 1024;

/// How many agent-to-agent hops run without the user.
static HOPS: LazyLock<u32> = LazyLock::new(|| hops(std::env::var("DEV_MESSAGE_HOPS").ok()));

/// The hop cap `$DEV_MESSAGE_HOPS` (`value`) sets.
fn hops(value: Option<String>) -> u32 {
    const DEFAULT: u32 = 10;
    match value {
        Some(value) => value.trim().parse().unwrap_or_else(|_| {
            tracing::warn!("ignoring DEV_MESSAGE_HOPS={value}: not a number");
            DEFAULT
        }),
        None => DEFAULT,
    }
}

/// The mode of a message that names none.
static MODE: LazyLock<Mode> = LazyLock::new(|| match std::env::var("DEV_MESSAGE_MODE") {
    Ok(value) => Mode::parse(value.trim()).unwrap_or_else(|| {
        tracing::warn!("ignoring DEV_MESSAGE_MODE={value}: not now, queue or draft");
        Mode::Now
    }),
    Err(_) => Mode::Now,
});

#[derive(Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Now,
    Queue,
    Draft,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Now => "now",
            Mode::Queue => "queue",
            Mode::Draft => "draft",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Mode::Now, Mode::Queue, Mode::Draft]
            .into_iter()
            .find(|mode| mode.name() == name)
    }
}

#[derive(Deserialize)]
pub struct Tell {
    /// The target's workspace: a workspace's name, or its home or a tree's path.
    root: String,
    session: String,
    /// The sender's workspace, as `root`; the target's when absent.
    from_root: Option<String>,
    /// The sending session, by id or name.
    from: String,
    message: String,
    /// `$DEV_MESSAGE_MODE`, else `now`, when absent.
    mode: Option<Mode>,
}

#[derive(Deserialize)]
pub struct Pick {
    session: String,
    id: u64,
}

#[derive(Deserialize)]
pub struct Named {
    session: String,
}

/// The home of the workspace `key` names: a workspace's name, or the absolute
/// path of its home or of one of its trees.
pub fn home(daemon: &Daemon, key: &str) -> Result<PathBuf, RpcError> {
    let path = Path::new(key);
    if path.is_absolute() {
        let path: PathBuf = path.components().collect();
        return Ok(daemon.home(&store::resolve(&path)));
    }
    daemon
        .workspaces
        .find(key)
        .map(|workspace| workspace.home)
        .ok_or_else(|| RpcError::new(format!("there is no workspace {key}")))
}

/// How a message names the workspace at `home`: its name, else its path.
fn workspace_name(daemon: &Daemon, home: &Path) -> String {
    daemon
        .workspaces
        .by_home(home)
        .map_or_else(|| home.display().to_string(), |w| w.name)
}

/// `dev/session/tell`: see the module's docs. Answers `{delivery, message,
/// text}`: `delivery` is `started`, `steered`, `queued`, `held` or `drafted`,
/// `message` the message's id among those of its target, `text` what happened
/// in words.
pub async fn tell(daemon: &Arc<Daemon>, tell: Tell) -> Result<Value, RpcError> {
    let mode = tell.mode.unwrap_or(*MODE);
    let target_home = home(daemon, &tell.root)?;
    let from_home = match &tell.from_root {
        Some(from_root) => home(daemon, from_root)?,
        None => target_home.clone(),
    };
    let target_root = daemon.root(&target_home);
    let from_root = daemon.root(&from_home);
    let sender = from_root.session(Some(&tell.from))?;
    let target = target_root.session(Some(&tell.session))?;
    if Arc::ptr_eq(&sender, &target) {
        return Err(RpcError::new("a session cannot send a message to itself"));
    }
    let text = tell.message;
    if text.trim().is_empty() {
        return Err(RpcError::invalid_params("the message is empty"));
    }
    if text.len() > LIMIT {
        return Err(RpcError::new(format!(
            "the message is {} bytes, over the limit of {LIMIT}: send a summary, or write the details to a file and send its path",
            text.len()
        )));
    }
    let other = from_home != target_home;
    let (from_workspace, to_workspace) = if other {
        (
            Some(workspace_name(daemon, &from_home)),
            Some(workspace_name(daemon, &target_home)),
        )
    } else {
        (None, None)
    };
    let hops = sender.state().hops + 1;
    let message = {
        let mut state = target.state();
        state.saved.messages += 1;
        state.save();
        Message {
            id: state.saved.messages,
            from: sender.name(),
            from_id: sender.id(),
            from_workspace,
            text,
            at: now(),
            reason: None,
        }
    };
    let mut received = json!({
        "kind": "message_received",
        "message": message.id,
        "from": message.from,
        "from_id": message.from_id,
        "text": message.text,
        "mode": mode.name(),
        "hops": hops,
    });
    if let Some(workspace) = &message.from_workspace {
        received["from_workspace"] = workspace.as_str().into();
    }
    let to = target.name();
    let mut reason = None;
    let delivery = match mode {
        Mode::Draft => {
            keep(&target_root, &target, message.clone(), received, "drafted");
            "drafted"
        }
        Mode::Now | Mode::Queue if hops > *HOPS => {
            reason = Some("hop_cap");
            let held = Message {
                reason: Some("hop_cap".to_owned()),
                ..message.clone()
            };
            received["reason"] = "hop_cap".into();
            keep(&target_root, &target, held, received, "held");
            let (_, base) = daemon.remote.notify_config();
            let ws_name = target_root.layout().name;
            daemon.remote.emit_alert(crate::notify::Alert {
                event: "held",
                workspace: crate::notify::workspace_label(&target_root.path, ws_name.as_deref()),
                root: target_root.path.to_string_lossy().into_owned(),
                deep_link: crate::notify::deep_link(base.as_deref(), &target_root.path, &to),
                session: to.clone(),
                agent: None,
                headline: format!("message from {} held (agent hop cap reached)", message.from),
                detail: Some(message.text.chars().take(160).collect()),
            });
            "held"
        }
        Mode::Now | Mode::Queue => {
            sessions::reopen(&target_root, &target);
            let incoming = Incoming {
                id: message.id,
                from: message.from.clone(),
                from_id: message.from_id.clone(),
                workspace: message.from_workspace.clone(),
                text: message.text.clone(),
                hops,
            };
            let steering = mode == Mode::Now;
            turn::deliver(
                daemon,
                &target_root,
                &target,
                incoming,
                Some(received),
                steering,
            )
            .await
        }
    };
    let mut sent = json!({
        "kind": "message_sent",
        "message": message.id,
        "to": to,
        "to_id": target.id(),
        "text": message.text,
        "mode": mode.name(),
        "delivery": delivery,
    });
    if let Some(workspace) = &to_workspace {
        sent["to_workspace"] = workspace.as_str().into();
    }
    if let Some(reason) = reason {
        sent["reason"] = reason.into();
    }
    sender.push(sent);
    let named = match &to_workspace {
        Some(workspace) => format!("{to} in {workspace}"),
        None => to.clone(),
    };
    let text = match delivery {
        "started" => format!("delivered to {named}, which was idle: a turn started there"),
        "steered" => {
            format!("steered into the running turn of {named}: its agent reads it at its next step")
        }
        "queued" => {
            format!("queued in {named}, which is at work: it runs once what is ahead of it is done")
        }
        "held" => format!(
            "held: {named} would be {hops} agent-to-agent turns from a user prompt, over the cap of {}; it waits for the user to release or drop it",
            *HOPS
        ),
        _ => {
            format!("drafted: offered to the user in {named}'s input; it runs only if they send it")
        }
    };
    Ok(json!({ "delivery": delivery, "message": message.id, "text": text }))
}

/// Keeps `message` in `target` as a draft or held (`how`), pushing `received`
/// with that delivery, and tells the editors.
fn keep(root: &Root, target: &Conversation, message: Message, mut received: Value, how: &str) {
    received["delivery"] = how.into();
    {
        let mut state = target.state();
        match how {
            "drafted" => state.saved.drafts.push(message.clone()),
            _ => state.saved.held.push(message.clone()),
        }
        state.save();
    }
    target.push(received);
    let (session, id) = (target.name(), target.id());
    if how == "drafted" {
        let params = json!({
            "root": root.path,
            "session": session,
            "id": id,
            "draft": entry(&message),
        });
        root.notify(&wire::notification("dev/session/draft", params));
    }
    let mut event = json!({ "kind": how, "session": session, "id": id, "message": message.id });
    if let Some(reason) = &message.reason {
        event["reason"] = reason.as_str().into();
    }
    root.tell_sessions(Some(event));
}

/// A kept message as the wire tells it.
fn entry(message: &Message) -> Value {
    serde_json::to_value(message).unwrap_or(Value::Null)
}

/// `dev/session/messages`: the messages kept for the session, `{held, drafts}`.
pub fn messages(root: &Root, named: Named) -> Result<Value, RpcError> {
    let conversation = root.session(Some(&named.session))?;
    let state = conversation.state();
    let list = |kept: &[Message]| kept.iter().map(entry).collect::<Vec<_>>();
    Ok(json!({ "held": list(&state.saved.held), "drafts": list(&state.saved.drafts) }))
}

/// Takes the kept message `id` out of `conversation`'s held ones (`held`) or
/// its drafts, if it is there.
fn take(conversation: &Conversation, id: u64, held: bool) -> Option<Message> {
    let mut state = conversation.state();
    let kept = if held {
        &mut state.saved.held
    } else {
        &mut state.saved.drafts
    };
    let at = kept.iter().position(|m| m.id == id)?;
    let message = kept.remove(at);
    state.save();
    Some(message)
}

fn no_message(session: &str, id: u64, what: &str) -> RpcError {
    RpcError::new(format!("the session {session} has no {what} message {id}"))
}

/// `dev/session/release`: runs the held message `id`, as the user's
/// confirmation: its turn counts no hop. Answers `{delivery}`.
pub async fn release(
    daemon: &Arc<Daemon>,
    root: &Arc<Root>,
    pick: Pick,
) -> Result<Value, RpcError> {
    let target = root.session(Some(&pick.session))?;
    let message =
        take(&target, pick.id, true).ok_or_else(|| no_message(&pick.session, pick.id, "held"))?;
    sessions::reopen(root, &target);
    let incoming = Incoming {
        id: message.id,
        from: message.from,
        from_id: message.from_id,
        workspace: message.from_workspace,
        text: message.text,
        hops: 0,
    };
    let released = json!({ "kind": "message_released", "message": message.id });
    let delivery = turn::deliver(daemon, root, &target, incoming, Some(released), false).await;
    let event = json!({
        "kind": "released",
        "session": target.name(),
        "id": target.id(),
        "message": message.id,
    });
    root.tell_sessions(Some(event));
    Ok(json!({ "delivery": delivery }))
}

/// `dev/session/drop`: forgets the held message or draft `id`.
pub fn drop(root: &Root, pick: Pick) -> Result<Value, RpcError> {
    let target = root.session(Some(&pick.session))?;
    let message = take(&target, pick.id, true)
        .or_else(|| take(&target, pick.id, false))
        .ok_or_else(|| no_message(&pick.session, pick.id, "held or drafted"))?;
    target.push(json!({ "kind": "message_dropped", "message": message.id }));
    let event = json!({
        "kind": "dropped",
        "session": target.name(),
        "id": target.id(),
        "message": message.id,
    });
    root.tell_sessions(Some(event));
    Ok(json!({}))
}

/// `dev/session/takeDraft`: the draft `id`, which is no longer kept: the
/// editor places its text in the session's input. Answers `{draft}`.
pub fn take_draft(root: &Root, pick: Pick) -> Result<Value, RpcError> {
    let target = root.session(Some(&pick.session))?;
    let message = take(&target, pick.id, false)
        .ok_or_else(|| no_message(&pick.session, pick.id, "drafted"))?;
    target.push(json!({ "kind": "draft_taken", "message": message.id }));
    let event = json!({
        "kind": "draft_taken",
        "session": target.name(),
        "id": target.id(),
        "message": message.id,
    });
    root.tell_sessions(Some(event));
    Ok(json!({ "draft": entry(&message) }))
}

/// `dev/sessions/all`: the sessions of every named workspace and of every
/// workspace the daemon has loaded, each as `{workspace, root, sessions}`
/// with the entries of `dev/session/list`.
pub fn all(daemon: &Daemon) -> Value {
    let mut homes: Vec<PathBuf> = daemon
        .workspaces
        .all()
        .into_iter()
        .map(|w| w.home)
        .collect();
    for root in daemon.roots() {
        if !homes.contains(&root.path) {
            homes.push(root.path.clone());
        }
    }
    let workspaces: Vec<Value> = homes
        .iter()
        .map(|home| {
            json!({
                "workspace": workspace_name(daemon, home),
                "root": home,
                "sessions": daemon.root(home).list(),
            })
        })
        .collect();
    json!({ "workspaces": workspaces })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_read_from_the_wire() {
        let tell: Tell = serde_json::from_value(json!({
            "root": "/w", "session": "main", "from": "1", "message": "hi", "mode": "draft",
        }))
        .unwrap();
        assert_eq!(tell.mode, Some(Mode::Draft));
        let tell: Tell = serde_json::from_value(json!({
            "root": "w", "session": "main", "from": "1", "message": "hi",
        }))
        .unwrap();
        assert_eq!(tell.mode, None);
        assert_eq!(Mode::parse("queue"), Some(Mode::Queue));
        assert_eq!(Mode::parse("later"), None);
    }

    #[test]
    fn the_hop_cap_is_ten_unless_set() {
        assert_eq!(hops(None), 10);
        assert_eq!(hops(Some(" 3".into())), 3);
        assert_eq!(hops(Some("many".into())), 10);
    }
}
