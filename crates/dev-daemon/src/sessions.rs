//! `dev/session/*`: the sessions of a workspace, made, renamed, closed, opened
//! and deleted by the user. A session forked from another goes on from that
//! one's conversation: forked by the agent itself when it can, else with that
//! conversation rendered ahead of its first prompt (see [`crate::handover`]).

use std::path::Path;
use std::sync::Arc;

use agent_client_protocol::v1::schema::SessionId;
use dev_socket::MAIN_SESSION;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::contexts::poll;
use crate::conversation::Conversation;
use crate::handover;
use crate::isolation;
use crate::registry;
use crate::state::{Daemon, Root};
use crate::store::Saved;
use crate::turn;
use crate::wire::RpcError;

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    Fork,
    Blank,
}

#[derive(Deserialize)]
pub struct Create {
    #[serde(default)]
    mode: Mode,
    /// The session forked from, by its name or id: `main` when absent.
    source: Option<String>,
    agent: Option<String>,
    name: Option<String>,
    /// It works in a worktree of its own.
    #[serde(default)]
    isolated: bool,
    /// The tree its worktree is made from, for an isolated one.
    tree: Option<String>,
}

#[derive(Deserialize)]
pub struct Isolate {
    session: String,
    tree: Option<String>,
}

#[derive(Deserialize)]
pub struct Land {
    session: String,
    #[serde(default)]
    pub confirm: bool,
    /// Tells what a landing would do, changing nothing.
    #[serde(default)]
    pub dry_run: bool,
    /// Lands the session's work as one commit.
    #[serde(default)]
    pub squash: bool,
    /// The squashed commit's message.
    pub message: Option<String>,
}

#[derive(Deserialize)]
pub struct Named {
    session: String,
}

#[derive(Deserialize)]
pub struct Rename {
    session: String,
    name: String,
}

#[derive(Deserialize)]
pub struct Close {
    session: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
pub struct Delete {
    session: String,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    force: bool,
}

/// `dev/session/list`.
pub fn list(root: &Root) -> Value {
    let mut list = json!({ "root": root.path, "sessions": root.list() });
    if let Some(name) = root.layout().name {
        list["workspace"] = name.into();
    }
    list
}

/// `dev/session/create`: a session made from the session `source` of the same
/// context (`fork`, the default) or empty (`blank`), with `agent` or else the
/// source's (the default agent for a blank one), and the options the user
/// picked for the source (for main, for a blank one). Answers its list entry.
pub async fn create(daemon: &Daemon, root: &Arc<Root>, create: Create) -> Result<Value, RpcError> {
    if let Some(agent) = &create.agent {
        let spec = daemon
            .registry
            .get(agent)
            .ok_or_else(|| RpcError::new(format!("unknown agent {agent}")))?;
        if !registry::is_available(&spec.command[0]) {
            return Err(RpcError::new(format!(
                "{} is not installed: {} is not on the daemon's PATH",
                spec.name, spec.command[0]
            )));
        }
    }
    if create.tree.is_some() && !create.isolated {
        return Err(RpcError::invalid_params(
            "tree is where an isolated session's worktree is made from: give isolated: true",
        ));
    }
    let origin = if create.isolated {
        let source = match create.mode {
            Mode::Fork => root.session(create.source.as_deref())?,
            Mode::Blank => root.main().clone(),
        };
        Some(isolation::origin(root, &source, create.tree.as_deref())?)
    } else {
        None
    };
    let conversation = match create.mode {
        Mode::Blank => {
            if create.source.is_some() {
                return Err(RpcError::invalid_params("a blank session has no source"));
            }
            let saved = Saved {
                agent: create.agent,
                origin: Some(json!({ "how": "blank" })),
                preferences: root.main().state().saved.preferences.clone(),
                ..Saved::default()
            };
            let conversation = root.create(create.name.as_deref(), saved)?;
            if let Some(origin) = &origin {
                isolate_new(daemon, root, &conversation, origin).await?;
            }
            conversation
        }
        Mode::Fork => fork(daemon, root, create, origin.as_deref()).await?,
    };
    let event =
        json!({ "kind": "created", "session": conversation.name(), "id": conversation.id() });
    root.tell_sessions(Some(event));
    poll::contexts_changed(daemon);
    Ok(conversation.entry(false))
}

/// Makes the worktree of `conversation`, a session just created, from the
/// tree `origin`; the session is deleted again if it cannot be made.
async fn isolate_new(
    daemon: &Daemon,
    root: &Arc<Root>,
    conversation: &Arc<Conversation>,
    origin: &Path,
) -> Result<(), RpcError> {
    match isolation::make(daemon, root, conversation, origin).await {
        Ok(made) => {
            {
                let mut state = conversation.state();
                state.saved.isolated = Some(made.isolated.clone());
                state.save();
            }
            conversation.push(made.note("isolated in"));
            Ok(())
        }
        Err(error) => {
            let _ = root.delete(&conversation.id(), true);
            Err(error)
        }
    }
}

async fn fork(
    daemon: &Daemon,
    root: &Arc<Root>,
    create: Create,
    origin: Option<&Path>,
) -> Result<Arc<Conversation>, RpcError> {
    let source = root.session(create.source.as_deref())?;
    let from = source.name();
    let (agent, native, preferences) = {
        let state = source.state();
        let current = state.agent().map(str::to_owned);
        let agent = create.agent.clone().or_else(|| current.clone());
        // Natively only from a native session that holds the whole conversation
        // and is at rest: a turn in flight is no point to fork at.
        let native = state
            .saved
            .session_id
            .clone()
            .filter(|_| agent.is_some() && agent == current)
            .filter(|_| state.at_work().is_none())
            .filter(|_| state.saved.handover.is_none() && state.saved.seed.is_none());
        (agent, native, state.saved.preferences.clone())
    };
    let saved = Saved {
        agent: agent.clone(),
        preferences,
        ..Saved::default()
    };
    let conversation = root.create(create.name.as_deref(), saved)?;
    if let Some(origin) = origin {
        isolate_new(daemon, root, &conversation, origin).await?;
    }
    let spec = agent
        .as_deref()
        .and_then(|agent| daemon.registry.get(agent))
        .filter(|spec| registry::is_available(&spec.command[0]));
    if let (Some(session_id), Some(spec)) = (native, spec) {
        let epoch = conversation.state().epoch;
        let started = turn::start(
            &daemon.plugins,
            &conversation,
            spec,
            epoch,
            Some(SessionId::new(session_id)),
        );
        match started.await {
            Ok(live) if live.forked => {
                let origin = json!({ "from": from, "how": "native" });
                let text = format!("forked from {from}: {} forked its session", spec.name);
                seed(&conversation, origin, text, None);
                return Ok(conversation);
            }
            Ok(_) => {}
            Err(error) => tracing::info!(
                root = %root.path.display(),
                "cannot fork {from} natively: {}",
                error.message
            ),
        }
    }
    let rendered = source.state().render(0, |id| turn::name(daemon, id));
    match rendered {
        Some(rendered) => {
            let handover = rendered.forked(&from).bounded(handover::budget());
            let mut origin = handover.estimate();
            origin["from"] = from.as_str().into();
            let mut text = format!(
                "forked from {from}: its conversation goes ahead of the first prompt, ~{} tokens",
                handover.tokens()
            );
            match origin["how"].as_str() {
                Some("summary_stored") => {
                    text.push_str(", a stored compaction summary standing for the earlier part");
                }
                Some("cut") => text.push_str(", its earlier parts left out"),
                _ => {}
            }
            seed(&conversation, origin, text, Some(handover.text));
        }
        None => {
            let origin = json!({ "from": from, "how": "empty" });
            let text = format!("forked from {from}, which had no conversation yet");
            seed(&conversation, origin, text, None);
        }
    }
    Ok(conversation)
}

/// Records how `conversation` was forked, with the `seed` its first prompt
/// is to carry, and starts its transcript with a note saying so.
fn seed(conversation: &Conversation, origin: Value, text: String, seed: Option<String>) {
    {
        let mut state = conversation.state();
        state.saved.origin = Some(origin.clone());
        state.saved.seed = seed;
        state.save();
    }
    conversation.push(json!({ "kind": "note", "text": text, "fork": origin }));
}

/// `dev/session/rename`.
pub fn rename(root: &Root, rename: Rename) -> Result<Value, RpcError> {
    let (conversation, from) = root.rename(&rename.session, &rename.name)?;
    let event = json!({
        "kind": "renamed",
        "session": rename.name,
        "id": conversation.id(),
        "from": from,
    });
    root.tell_sessions(Some(event));
    Ok(json!({}))
}

/// `dev/session/close`: stops the session's agent and keeps its conversation.
pub fn close(root: &Root, close: Close) -> Result<Value, RpcError> {
    if close.session == MAIN_SESSION {
        return Err(RpcError::new("the main session cannot be closed"));
    }
    let conversation = root.session(Some(&close.session))?;
    conversation.stop(false, close.force)?;
    let event =
        json!({ "kind": "closed", "session": conversation.name(), "id": conversation.id() });
    root.tell_sessions(Some(event));
    Ok(json!({}))
}

/// `dev/session/open`: opens a closed session again; its agent starts with
/// its next prompt.
pub fn open(root: &Root, named: Named) -> Result<Value, RpcError> {
    let conversation = root.session(Some(&named.session))?;
    reopen(root, &conversation);
    Ok(conversation.entry(false))
}

/// Opens `conversation` again if it is closed, telling so.
pub fn reopen(root: &Root, conversation: &Conversation) {
    if conversation.reopen() {
        let event =
            json!({ "kind": "opened", "session": conversation.name(), "id": conversation.id() });
        root.tell_sessions(Some(event));
    }
}

/// `dev/session/delete`: retires the session, its conversation archived, with
/// the worktree and branch of an isolated one: refused, unless `force`, while
/// that would lose uncommitted changes there or commits of its branch that
/// are neither in the branch it was made from nor pushed.
pub async fn delete(daemon: &Daemon, root: &Root, delete: Delete) -> Result<Value, RpcError> {
    if !delete.confirm {
        return Err(RpcError::new(format!(
            "retiring the session {} removes it, its conversation archived: ask the user, then send confirm: true",
            delete.session
        )));
    }
    let isolated = if delete.session == MAIN_SESSION {
        None
    } else {
        root.session(Some(&delete.session))?
            .state()
            .saved
            .isolated
            .clone()
    };
    if let Some(isolated) = &isolated
        && !delete.force
        && let Some(lost) = isolation::unsafe_to_delete(isolated).await
    {
        return Err(RpcError::new(format!(
            "the session {} is kept: {lost}; land it, push it or commit it, or delete with force: true to lose that",
            delete.session
        )));
    }
    root.delete(&delete.session, delete.force)?;
    if let Some(isolated) = &isolated {
        isolation::remove(daemon, &root.path, isolated).await;
    }
    poll::contexts_changed(daemon);
    Ok(json!({}))
}

/// `dev/session/isolate`: moves the shared session `session` into a worktree
/// of its own, made from `tree` or the tree it runs in; its conversation goes
/// on there with its next prompt. Refused while it is at work.
pub async fn isolate(
    daemon: &Daemon,
    root: &Arc<Root>,
    isolate: Isolate,
) -> Result<Value, RpcError> {
    isolation::isolable(&isolate.session)?;
    let conversation = root.session(Some(&isolate.session))?;
    let refused = |state: &crate::conversation::ConversationState| -> Result<(), RpcError> {
        if state.saved.isolated.is_some() {
            return Err(RpcError::new(format!(
                "the session {} has its own worktree already",
                state.name
            )));
        }
        if let Some(busy) = state.at_work() {
            return Err(RpcError::new(format!(
                "{busy}: isolate it once it is done, or cancel it first"
            )));
        }
        Ok(())
    };
    refused(&conversation.state())?;
    let origin = isolation::origin(root, &conversation, isolate.tree.as_deref())?;
    let made = isolation::make(daemon, root, &conversation, &origin).await?;
    let session = {
        let mut state = conversation.state();
        state.saved.isolated = Some(made.isolated.clone());
        state.save();
        // A turn that started meanwhile ends where it is: the agent moves with the next one.
        if state.busy() {
            None
        } else {
            state.session.take()
        }
    };
    drop(session);
    conversation.push(made.note("moved into"));
    let event = json!({
        "kind": "isolated",
        "session": conversation.name(),
        "id": conversation.id(),
        "tree": made.isolated.tree,
        "branch": made.isolated.branch,
    });
    root.tell_sessions(Some(event));
    poll::contexts_changed(daemon);
    Ok(conversation.entry(false))
}

/// `dev/session/land`: see [`isolation::land`].
pub async fn land(daemon: &Daemon, root: &Arc<Root>, land: Land) -> Result<Value, RpcError> {
    let conversation = root.session(Some(&land.session))?;
    isolation::land(daemon, root, &conversation, &land).await
}
