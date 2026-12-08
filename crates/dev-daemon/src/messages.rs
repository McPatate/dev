//! Messages between sessions: what one session's agent sends another (of its
//! workspace or of another) through `dev mcp`'s `send_message`, or an editor
//! through `dev/session/tell`.
//!
//! A message is never steered into a running turn: it starts a turn in an
//! idle session (a closed one is opened again) or waits behind the running
//! one, in arrival order with the user's own queued prompts. A `draft` does
//! not run: it is kept for the editor to place in the target's input. Each
//! hop of a chain of turns started by messages counts one more than the turn
//! that sent it, a user prompt counting 0: past the cap (`$DEV_MESSAGE_HOPS`,
//! default 3), a message is held for the user to release or drop. Both
//! transcripts record it: `message_sent` in the sender's, `message_received`
//! in the target's.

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
static HOPS: LazyLock<u32> = LazyLock::new(|| {
    const DEFAULT: u32 = 3;
    match std::env::var("DEV_MESSAGE_HOPS") {
        Ok(value) => value.trim().parse().unwrap_or_else(|_| {
            tracing::warn!("ignoring DEV_MESSAGE_HOPS={value}: not a number");
            DEFAULT
        }),
        Err(_) => DEFAULT,
    }
});

#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Queue,
    Draft,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Queue => "queue",
            Mode::Draft => "draft",
        }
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
    #[serde(default)]
    mode: Mode,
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
/// text}`: `delivery` is `started`, `queued`, `held` or `drafted`, `message`
/// the message's id among those of its target, `text` what happened in words.
pub async fn tell(daemon: &Arc<Daemon>, tell: Tell) -> Result<Value, RpcError> {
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
        "mode": tell.mode.name(),
        "hops": hops,
    });
    if let Some(workspace) = &message.from_workspace {
        received["from_workspace"] = workspace.as_str().into();
    }
    let to = target.name();
    let mut reason = None;
    let delivery = match tell.mode {
        Mode::Draft => {
            keep(&target_root, &target, message.clone(), received, "drafted");
            "drafted"
        }
        Mode::Queue if hops > *HOPS => {
            reason = Some("hop_cap");
            let held = Message {
                reason: Some("hop_cap".to_owned()),
                ..message.clone()
            };
            received["reason"] = "hop_cap".into();
            keep(&target_root, &target, held, received, "held");
            "held"
        }
        Mode::Queue => {
            sessions::reopen(&target_root, &target);
            let incoming = Incoming {
                id: message.id,
                from: message.from.clone(),
                from_id: message.from_id.clone(),
                workspace: message.from_workspace.clone(),
                text: message.text.clone(),
                hops,
            };
            turn::deliver(daemon, &target_root, &target, incoming, Some(received)).await
        }
    };
    let mut sent = json!({
        "kind": "message_sent",
        "message": message.id,
        "to": to,
        "to_id": target.id(),
        "text": message.text,
        "mode": tell.mode.name(),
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
    let delivery = turn::deliver(daemon, root, &target, incoming, Some(released)).await;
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
        assert!(tell.mode == Mode::Draft);
        let tell: Tell = serde_json::from_value(json!({
            "root": "w", "session": "main", "from": "1", "message": "hi",
        }))
        .unwrap();
        assert!(tell.mode == Mode::Queue);
    }
}
