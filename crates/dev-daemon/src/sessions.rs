//! `dev/session/*`: the sessions of a workspace, made, renamed, closed, opened
//! and deleted by the user. A session forked from another goes on from that
//! one's conversation: forked by the agent itself when it can, else with that
//! conversation rendered ahead of its first prompt (see [`crate::handover`]).
//! One made from the archives goes on the same way from a conversation whose
//! session, or whose whole workspace, is gone.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::v1::schema::SessionId;
use dev_socket::MAIN_SESSION;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::contexts::poll;
use crate::conversation::Conversation;
use crate::handover;
use crate::isolation;
use crate::mirror;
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
    /// From a session of a peer, as far as it is mirrored here.
    Takeover,
    /// From a conversation of the archives.
    Archive,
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
    /// For a takeover: the peer, and the root on it of the session `source`.
    /// For one from the archives: the root of the session `source` there.
    peer: Option<String>,
    from: Option<PathBuf>,
}

/// The updates an archived conversation is read back with at most, whole
/// archives at a time.
const ARCHIVED: usize = 4000;

#[derive(Deserialize)]
pub struct ReadArchive {
    root: PathBuf,
    /// `main`, else the id the session had.
    session: Option<String>,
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
            Mode::Blank | Mode::Takeover | Mode::Archive => root.main().clone(),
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
            // Without one asked for, the agent of the workspace's conversation, as its
            // preferences are: a session made beside it goes on with what is in use there.
            let agent = create
                .agent
                .or_else(|| root.main().state().agent().map(str::to_owned));
            let saved = Saved {
                agent,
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
        Mode::Takeover => takeover(daemon, root, create, origin.as_deref()).await?,
        Mode::Archive => revive(daemon, root, create, origin.as_deref()).await?,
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
        // and is at rest: a turn in flight is no point to fork at. A large
        // context is not copied either: the fork would pay for it at each turn.
        let large = state
            .context()
            .is_some_and(|(used, size)| daemon.compaction.forks_summarised(used, size));
        let native = state
            .saved
            .session_id
            .clone()
            .filter(|_| agent.is_some() && agent == current)
            .filter(|_| state.at_work().is_none() && !large)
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

/// A session that goes on here from the session `source` of the root `from`
/// of a peer, as far as that one is mirrored (see [`crate::mirror`]): its
/// conversation goes ahead of the first prompt. Made by the user when the
/// peer cannot be reached; the peer is told once it can be (see
/// [`crate::mirror::fence`]), so that the two do not go on side by side.
async fn takeover(
    daemon: &Daemon,
    root: &Arc<Root>,
    create: Create,
    origin: Option<&Path>,
) -> Result<Arc<Conversation>, RpcError> {
    let (Some(peer), Some(from)) = (&create.peer, &create.from) else {
        return Err(RpcError::invalid_params(
            "a takeover names the peer and, as from, the root of the session on it",
        ));
    };
    let mirrored = mirror::mirrored(&daemon.peers, peer, from, create.source.as_deref())?;
    let seq = mirrored
        .updates
        .last()
        .and_then(|update| update["seq"].as_u64());
    let rendered = handover::render(mirrored.updates.iter(), 0, |id| turn::name(daemon, id))
        .ok_or_else(|| {
            RpcError::new(format!(
                "{} of {peer} had no conversation yet: start a blank session",
                mirrored.name
            ))
        })?;
    let last = mirrored
        .updates
        .iter()
        .rev()
        .find_map(|update| update["agent"].as_str());
    let agent = create.agent.clone().or_else(|| {
        last.filter(|agent| {
            let spec = daemon.registry.get(agent);
            spec.is_some_and(|spec| registry::is_available(&spec.command[0]))
        })
        .map(str::to_owned)
    });
    let saved = Saved {
        agent,
        preferences: root.main().state().saved.preferences.clone(),
        ..Saved::default()
    };
    let conversation = root.create(create.name.as_deref(), saved)?;
    if let Some(origin) = origin {
        isolate_new(daemon, root, &conversation, origin).await?;
    }
    let handover = rendered
        .taken_over(peer, &mirrored.name)
        .bounded(handover::budget());
    let mut how = handover.estimate();
    how["from"] = mirrored.name.as_str().into();
    how["peer"] = peer.as_str().into();
    how["root"] = json!(from);
    how["seq"] = json!(seq);
    let text = format!(
        "taken over from {} of {peer}, as far as it was mirrored here: its conversation goes \
         ahead of the first prompt, ~{} tokens. What it changed in its files there is not here \
         unless it was pushed",
        mirrored.name,
        handover.tokens()
    );
    seed(&conversation, how, text, Some(handover.text));
    let by = format!("{} of {}", conversation.name(), root.path.display());
    mirror::fence(
        &daemon.peers,
        peer,
        from,
        mirrored.id,
        &by,
        seq.unwrap_or(0),
    );
    Ok(conversation)
}

#[derive(Deserialize)]
pub struct Receive {
    /// The conversation of the session moved, as its host handed it over.
    seed: String,
    /// What the session was there: `main of /srv/proj`.
    from: String,
    agent: Option<String>,
    name: Option<String>,
    /// The session there goes on too: the one here is a fork of it.
    #[serde(default)]
    fork: bool,
}

/// `dev/session/handover`: the conversation of a session at rest as a session
/// of another host is to get it ahead of its first prompt, for a move there
/// (see [`receive`]).
pub fn handover(
    daemon: &Daemon,
    root: &Root,
    conversation: &Conversation,
) -> Result<Value, RpcError> {
    // Before its state is held: the name is read from it.
    let name = conversation.name();
    let state = conversation.state();
    if let Some(busy) = state.at_work() {
        return Err(RpcError::new(format!("{busy}: it is moved once at rest")));
    }
    let rendered = state
        .render(0, |id| turn::name(daemon, id))
        .ok_or_else(|| RpcError::new(format!("{name} has no conversation yet: nothing to move")))?;
    let handover = rendered.moved(&name).bounded(handover::budget());
    let mut told = handover.estimate();
    told["session"] = name.as_str().into();
    told["from"] = format!("{name} of {}", root.path.display()).into();
    told["agent"] = json!(state.agent());
    told["seed"] = handover.text.into();
    Ok(told)
}

/// `dev/session/receive`: a session of another host goes on here, with its
/// conversation as that host handed it over (see [`handover`]) ahead of its
/// first prompt. It is the main session where that one holds nothing and no
/// name is asked, else a new one.
pub fn receive(daemon: &Daemon, root: &Arc<Root>, receive: Receive) -> Result<Value, RpcError> {
    let agent = receive.agent.filter(|agent| {
        let spec = daemon.registry.get(agent);
        spec.is_some_and(|spec| registry::is_available(&spec.command[0]))
    });
    let main = root.main().clone();
    let fresh = {
        let state = main.state();
        state.render(0, |id| id.to_owned()).is_none() && state.saved.seed.is_none()
    };
    let conversation = if fresh && receive.name.is_none() {
        if let Some(agent) = agent {
            let mut state = main.state();
            state.saved.agent = Some(agent);
            state.save();
        }
        main
    } else {
        let saved = Saved {
            agent,
            preferences: main.state().saved.preferences.clone(),
            ..Saved::default()
        };
        root.create(receive.name.as_deref(), saved)?
    };
    let (how, what) = if receive.fork {
        ("fork", "a fork of")
    } else {
        ("moved", "moved here from")
    };
    let origin = json!({ "how": how, "from": receive.from });
    let text = format!(
        "{what} {} on another host: its conversation goes ahead of the first prompt, \
         ~{} tokens. What it changed in its files there is not here unless it was pushed",
        receive.from,
        handover::tokens(receive.seed.chars().count())
    );
    seed(&conversation, origin, text, Some(receive.seed));
    if conversation.name() != MAIN_SESSION {
        let event =
            json!({ "kind": "created", "session": conversation.name(), "id": conversation.id() });
        root.tell_sessions(Some(event));
    }
    poll::contexts_changed(daemon);
    Ok(conversation.entry(false))
}

#[derive(Deserialize)]
pub struct Moved {
    /// Where it goes on: `main of home:/srv/proj`.
    to: String,
}

/// `dev/session/moved`: `conversation` goes on on another host. Its transcript
/// says so, and it is closed, unless it is the main session.
pub fn moved(
    root: &Root,
    conversation: &Arc<Conversation>,
    moved: Moved,
) -> Result<Value, RpcError> {
    if let Some(busy) = conversation.state().at_work() {
        return Err(RpcError::new(format!("{busy}: it is moved once at rest")));
    }
    conversation.push(json!({
        "kind": "note",
        "text": format!("moved to {}: the conversation goes on there", moved.to),
        "moved": { "to": moved.to },
    }));
    let closed = conversation.name() != MAIN_SESSION && conversation.stop(false, false).is_ok();
    if closed {
        let event =
            json!({ "kind": "closed", "session": conversation.name(), "id": conversation.id() });
        root.tell_sessions(Some(event));
    }
    Ok(json!({ "closed": closed }))
}

/// `dev/mirror/supersede`, from a daemon one of whose sessions took over
/// `conversation`: its transcript says so, and it is closed, what it is at
/// cancelled. False for the main session, which cannot be closed.
pub fn superseded(root: &Root, conversation: &Arc<Conversation>, by: &str, seq: u64) -> bool {
    conversation.push(json!({
        "kind": "note",
        "text": format!(
            "taken over on another host by {by}, from update {seq} on: what was done here after it is not there"
        ),
        "superseded": { "by": by, "seq": seq },
    }));
    if conversation.name() == MAIN_SESSION || conversation.stop(false, true).is_err() {
        return false;
    }
    let event =
        json!({ "kind": "closed", "session": conversation.name(), "id": conversation.id() });
    root.tell_sessions(Some(event));
    true
}

/// A session that goes on from what the session `source` of the root `from`
/// left in the archives, a root that may be gone: the latest of its
/// conversations goes ahead of the first prompt, as a fork's does.
async fn revive(
    daemon: &Daemon,
    root: &Arc<Root>,
    create: Create,
    origin: Option<&Path>,
) -> Result<Arc<Conversation>, RpcError> {
    let Some(from) = &create.from else {
        return Err(RpcError::invalid_params(
            "a session from the archives names, as from, the root of the archived one",
        ));
    };
    let session = create.source.as_deref().unwrap_or(MAIN_SESSION);
    let archived = daemon.archived(from, session, ARCHIVED);
    let updates = &archived.updates[archived.latest..];
    let of = format!("{session} of {}", from.display());
    let rendered = handover::render(updates.iter(), 0, |id| turn::name(daemon, id))
        .ok_or_else(|| RpcError::new(format!("the archives hold no conversation of {of}")))?;
    let last = updates
        .iter()
        .rev()
        .find_map(|update| update["agent"].as_str());
    let agent = create.agent.clone().or_else(|| {
        last.filter(|agent| {
            let spec = daemon.registry.get(agent);
            spec.is_some_and(|spec| registry::is_available(&spec.command[0]))
        })
        .map(str::to_owned)
    });
    let saved = Saved {
        agent,
        preferences: root.main().state().saved.preferences.clone(),
        ..Saved::default()
    };
    let conversation = root.create(create.name.as_deref(), saved)?;
    if let Some(origin) = origin {
        isolate_new(daemon, root, &conversation, origin).await?;
    }
    let handover = rendered.revived(&of).bounded(handover::budget());
    let mut how = handover.estimate();
    how["from"] = session.into();
    how["root"] = json!(from);
    how["archive"] = true.into();
    let text = format!(
        "goes on from {of}, read back from its archive: that conversation goes ahead of the \
         first prompt, ~{} tokens",
        handover.tokens()
    );
    seed(&conversation, how, text, Some(handover.text));
    Ok(conversation)
}

/// `dev/archives`: what every session left in the archives, the latest first.
pub fn archives(daemon: &Daemon) -> Value {
    json!({ "archives": daemon.archives() })
}

/// `dev/archive/read`: the end of what a session left in the archives, as
/// the updates of a replay; `earlier` when older archives were left unread.
pub fn archive(daemon: &Daemon, read: ReadArchive) -> Result<Value, RpcError> {
    let session = read.session.as_deref().unwrap_or(MAIN_SESSION);
    let archived = daemon.archived(&read.root, session, ARCHIVED);
    if archived.updates.is_empty() {
        return Err(RpcError::new(format!(
            "the archives hold no conversation of {session} of {}",
            read.root.display()
        )));
    }
    Ok(json!({
        "root": read.root,
        "session": session,
        "events": archived.updates,
        "earlier": archived.more,
    }))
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
