//! A workspace's conversations as the daemon holds them, keyed by its home:
//! its sessions and where their agents work (its [`Layout`]). The `main`
//! session always exists; the others are made, renamed, closed and deleted by
//! the user. A session the daemon has not used since it started is only
//! listed, from what it saved: its transcript is read, and its agent started,
//! once it is used. The review of the agents' changes is per git tree: see
//! [`crate::tree`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dev_socket::{MAIN_SESSION, invalid_session_name, session_name};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::changes::{Review, Running};
use crate::conversation::{Conversation, describe_saved};
use crate::remote::Remote;
use crate::rules::Rules;
use crate::spend::Spend;
use crate::state::{Outbox, Outgoing, lock, now};
use crate::store::{self, Saved, Store};
use crate::wire::{self, RpcError};

/// Where a workspace's agents work.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub home: PathBuf,
    /// Its git trees, resolved: the agents' edits there go to their change sets.
    pub trees: Vec<PathBuf>,
    /// Where a new session's agent starts.
    pub cwd: PathBuf,
    /// The workspace's name, for a named one.
    pub name: Option<String>,
    /// The trees that are a session's own worktree, with that session's id.
    pub owned: Vec<(PathBuf, String)>,
}

impl Layout {
    /// The layout of a home that is no named workspace: its own one tree.
    pub fn single(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            trees: vec![home.to_path_buf()],
            cwd: home.to_path_buf(),
            name: None,
            owned: Vec::new(),
        }
    }

    /// The id of the session whose own worktree the tree `tree` is, if it is one.
    pub fn owner(&self, tree: &Path) -> Option<&str> {
        self.owned
            .iter()
            .find(|(owned, _)| owned == tree)
            .map(|(_, id)| id.as_str())
    }

    /// Whether the turns of the session `id` record their changes in the tree
    /// `tree`: any tree but another session's own worktree.
    pub fn records(&self, tree: &Path, id: &str) -> bool {
        self.owner(tree).is_none_or(|owner| owner == id)
    }

    /// The directories an agent started in `cwd` is given besides it: the
    /// home, then the trees.
    pub fn additional(&self, cwd: &Path) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in std::iter::once(&self.home).chain(&self.trees) {
            if dir != cwd && !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        dirs
    }

    /// Whether its agents are told about it: it is more than one directory.
    pub fn told(&self) -> bool {
        self.trees.len() > 1 || self.trees.first() != Some(&self.home) || self.cwd != self.home
    }

    /// The tree holding the absolute `path`, the innermost.
    pub fn tree_of(&self, path: &Path) -> Option<&Path> {
        self.trees
            .iter()
            .filter(|tree| path.starts_with(tree))
            .max_by_key(|tree| tree.as_os_str().len())
            .map(PathBuf::as_path)
    }
}

pub struct Root {
    pub path: PathBuf,
    layout: Arc<Mutex<Layout>>,
    /// The root as its conversations are stored for; see [`store::spelling`].
    spelling: PathBuf,
    /// Where its main session is stored, and the others beneath.
    stored: PathBuf,
    changed: Arc<Notify>,
    idle_stop: Option<Duration>,
    rules: Arc<Rules>,
    spend: Arc<Spend>,
    remote: Arc<Remote>,
    main: Arc<Conversation>,
    state: Mutex<RootState>,
    /// The sessions as `dev/sessions/changed` last told them; `None` while
    /// nobody is subscribed. Locked while telling, so lists go out in order.
    told: Mutex<Option<Value>>,
}

struct RootState {
    /// The other sessions, in the order they were made.
    others: Vec<Slot>,
}

enum Slot {
    /// Not used since the daemon started: what it saved is all that is read.
    Stored {
        id: u64,
        dir: PathBuf,
        saved: Box<Saved>,
    },
    Loaded {
        id: u64,
        conversation: Arc<Conversation>,
    },
}

impl Slot {
    fn id(&self) -> u64 {
        match self {
            Slot::Stored { id, .. } | Slot::Loaded { id, .. } => *id,
        }
    }

    fn name(&self) -> String {
        match self {
            Slot::Stored { saved, .. } => saved.name.clone().unwrap_or_default(),
            Slot::Loaded { conversation, .. } => conversation.name(),
        }
    }
}

/// The slot of the session `session` names, by its id or else by its name: a
/// name the user gives is never all digits, so it never reads as another
/// session's id.
fn position(others: &[Slot], session: &str) -> Option<usize> {
    let by_id = others
        .iter()
        .position(|slot| slot.id().to_string() == session);
    by_id.or_else(|| others.iter().position(|slot| slot.name() == session))
}

/// A session's list entry, or the conversation to ask for it.
enum Listed {
    Entry(Value),
    Live(Arc<Conversation>),
}

impl Root {
    pub fn load(
        layout: Layout,
        changed: Arc<Notify>,
        sessions: &Path,
        idle_stop: Option<Duration>,
        rules: Arc<Rules>,
        spend: Arc<Spend>,
        remote: Arc<Remote>,
    ) -> Self {
        let path = layout.home.clone();
        let layout = Arc::new(Mutex::new(layout));
        let spelling = store::spelling(sessions, &path);
        let stored = store::dir(sessions, &spelling);
        let main = Conversation::load(
            path.clone(),
            layout.clone(),
            MAIN_SESSION.to_owned(),
            MAIN_SESSION.to_owned(),
            Store::at(stored.clone(), &spelling),
            changed.clone(),
            idle_stop,
            rules.clone(),
            spend.clone(),
            remote.clone(),
        );
        let others = store::sessions(&stored, &spelling)
            .into_iter()
            .map(|(id, dir, saved)| Slot::Stored {
                id,
                dir,
                saved: Box::new(saved),
            })
            .collect();
        Self {
            path,
            layout,
            spelling,
            stored,
            changed,
            idle_stop,
            rules,
            spend,
            remote,
            main: Arc::new(main),
            state: Mutex::new(RootState { others }),
            told: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, RootState> {
        lock(&self.state)
    }

    pub fn main(&self) -> &Arc<Conversation> {
        &self.main
    }

    /// The session `session` names by its id or its name, `main` when `None`,
    /// loaded if need be.
    pub fn session(&self, session: Option<&str>) -> Result<Arc<Conversation>, RpcError> {
        let session = session.unwrap_or(MAIN_SESSION);
        if session == MAIN_SESSION {
            return Ok(self.main.clone());
        }
        let mut state = self.state();
        let at = position(&state.others, session).ok_or_else(|| self.no_session(session))?;
        Ok(self.loaded(&mut state.others[at]))
    }

    /// The name of the session `id`, without loading it.
    pub fn name_of(&self, id: &str) -> Option<String> {
        if id == MAIN_SESSION {
            return Some(MAIN_SESSION.to_owned());
        }
        let state = self.state();
        let slot = state
            .others
            .iter()
            .find(|slot| slot.id().to_string() == id)?;
        Some(slot.name())
    }

    fn no_session(&self, session: &str) -> RpcError {
        RpcError::new(format!(
            "there is no session {session} in {}",
            self.path.display()
        ))
    }

    fn loaded(&self, slot: &mut Slot) -> Arc<Conversation> {
        if let Slot::Stored { id, dir, saved } = slot {
            let conversation = Arc::new(Conversation::load(
                self.path.clone(),
                self.layout.clone(),
                saved.name.clone().unwrap_or_default(),
                id.to_string(),
                Store::at(dir.clone(), &self.spelling),
                self.changed.clone(),
                self.idle_stop,
                self.rules.clone(),
                self.spend.clone(),
                self.remote.clone(),
            ));
            *slot = Slot::Loaded {
                id: *id,
                conversation,
            };
        }
        match slot {
            Slot::Loaded { conversation, .. } => conversation.clone(),
            Slot::Stored { .. } => unreachable!("loaded above"),
        }
    }

    /// The sessions loaded, `main` first.
    pub fn conversations(&self) -> Vec<Arc<Conversation>> {
        let state = self.state();
        let mut conversations = vec![self.main.clone()];
        for slot in &state.others {
            if let Slot::Loaded { conversation, .. } = slot {
                conversations.push(conversation.clone());
            }
        }
        conversations
    }

    pub fn layout(&self) -> Layout {
        lock(&self.layout).clone()
    }

    /// Takes in where the workspace's agents work now; whether that changed.
    pub fn set_layout(&self, layout: Layout) -> bool {
        let mut held = lock(&self.layout);
        if *held == layout {
            return false;
        }
        *held = layout;
        self.changed.notify_one();
        true
    }

    /// The agent turns running in its sessions that may change the tree
    /// `tree`, in the order of the sessions: what its changes no tool call
    /// accounts for go to. All, but for a session's own worktree, whose
    /// session's alone.
    pub fn running_for(&self, tree: &Path) -> Vec<Running> {
        let layout = self.layout();
        let conversations = self.conversations();
        conversations
            .iter()
            .filter(|conversation| layout.records(tree, &conversation.id()))
            .filter_map(|conversation| conversation.state().running.clone())
            .collect()
    }

    /// Whether an agent turn that may change the tree `tree` is at work
    /// there: in a workspace of several trees, the one its session acted in
    /// last. A turn at work in another tree does not keep this one.
    pub fn at_work_in(&self, tree: &Path) -> bool {
        let layout = self.layout();
        let several = layout.trees.len() > 1;
        let conversations = self.conversations();
        conversations
            .iter()
            .filter(|conversation| layout.records(tree, &conversation.id()))
            .any(|conversation| {
                let state = conversation.state();
                state.running.is_some()
                    && (!several || state.at().is_some_and(|at| at.starts_with(tree)))
            })
    }

    /// Whether a turn runs in one of its sessions.
    pub fn busy(&self) -> bool {
        let conversations = self.conversations();
        conversations.iter().any(|c| c.state().busy())
    }

    /// The connections subscribed to one of its sessions, each once.
    fn subscribers(&self) -> HashMap<u64, Outbox> {
        let conversations = self.conversations();
        conversations
            .iter()
            .flat_map(|conversation| conversation.subscribers())
            .collect()
    }

    /// Whether an editor is subscribed to one of its sessions.
    pub fn watched(&self) -> bool {
        let conversations = self.conversations();
        conversations.iter().any(|c| c.watched())
    }

    /// Sends `message` to the connections subscribed to one of its sessions.
    pub fn notify(&self, message: &Value) {
        let frame = wire::frame(message);
        for outbox in self.subscribers().values() {
            let _ = outbox.send(Outgoing::Frame(frame.clone()));
        }
    }

    /// Answers `id` with the replay of `conversation`, one of its sessions, and
    /// subscribes `conn` to it; `review` is what waits for review in its trees.
    pub fn subscribe(
        &self,
        conversation: &Arc<Conversation>,
        conn: u64,
        outbox: &Outbox,
        id: &Value,
        review: Option<Review>,
    ) {
        let sessions = Value::Array(self.sessions(false));
        conversation.subscribe(conn, outbox, id, review, sessions);
    }

    pub fn disconnect(&self, conn: u64) {
        for conversation in self.conversations() {
            conversation.disconnect(conn);
        }
    }

    /// Ends its sessions, for a root that is gone: what they stored is gone already.
    pub fn forget(&self) {
        for conversation in self.conversations() {
            conversation.forget();
        }
    }

    /// See [`Conversation::shutdown`].
    pub fn shutdown(&self) {
        for conversation in self.conversations() {
            conversation.shutdown();
        }
    }

    /// The list entries of its sessions, `main` first, the subagents with their
    /// tool counts when `tools`: what `dev/session/list` answers.
    pub fn sessions(&self, tools: bool) -> Vec<Value> {
        self.listed(|conversation| conversation.entry(tools))
    }

    /// [`Root::sessions`] with tools, each with its [`Conversation::status`]:
    /// what `dev/session/list` answers.
    pub fn list(&self) -> Vec<Value> {
        self.listed(|conversation| {
            let mut entry = conversation.entry(true);
            conversation.status(&mut entry);
            entry
        })
    }

    fn listed(&self, live: impl Fn(&Conversation) -> Value) -> Vec<Value> {
        let listed: Vec<Listed> = {
            let state = self.state();
            let others = state.others.iter().map(|slot| match slot {
                Slot::Stored { id, saved, .. } => Listed::Entry(stored_entry(*id, saved)),
                Slot::Loaded { conversation, .. } => Listed::Live(conversation.clone()),
            });
            std::iter::once(Listed::Live(self.main.clone()))
                .chain(others)
                .collect()
        };
        listed
            .into_iter()
            .map(|listed| match listed {
                Listed::Entry(entry) => entry,
                Listed::Live(conversation) => live(&conversation),
            })
            .collect()
    }

    fn has_others(&self) -> bool {
        !self.state().others.is_empty()
    }

    /// Its `dev/roots` entry: its main session's summary, what waits for review
    /// in its trees (in all, and per tree as `trees` gives it) and, once it has
    /// other sessions, the list of all; `None` while none of that tells
    /// anything, so a workspace absent has nothing to review in any tree.
    pub fn summary(&self, tools: bool, review: Review, trees: Option<Value>) -> Option<Value> {
        let main = self.main();
        let others = self.has_others();
        if !main.state().active() && review.hunks == 0 && !others {
            return None;
        }
        let mut summary = main.summary(tools);
        self.complete(&mut summary, review);
        if let Some(trees) = trees {
            summary["trees"] = trees;
        }
        if others {
            summary["sessions"] = self.sessions(tools).into();
        }
        Some(summary)
    }

    /// Its `dev/top` entry, but for its agents' CPU and memory: as its
    /// [`Root::summary`], with what each of its sessions does now.
    pub fn top(&self, review: Review) -> Option<Value> {
        let main = self.main();
        let others = self.has_others();
        if !main.state().active() && review.hunks == 0 && !others {
            return None;
        }
        let mut top = main.top();
        self.complete(&mut top, review);
        if others {
            top["sessions"] = self.listed(Conversation::top_entry).into();
        }
        Some(top)
    }

    fn complete(&self, entry: &mut Value, review: Review) {
        entry["root"] = json!(self.path);
        if let Some(name) = lock(&self.layout).name.clone() {
            entry["workspace"] = name.into();
        }
        entry["review"] = review.hunks.into();
        entry["review_files"] = review.files.into();
        if review.additions != 0 || review.deletions != 0 {
            entry["review_additions"] = review.additions.into();
            entry["review_deletions"] = review.deletions.into();
        }
    }

    /// Sends its sessions to the connections subscribed to one of them with
    /// `dev/sessions/changed`, and to `also`, unless they are as last told and
    /// no `event` is to be told. A context with no session but `main` tells
    /// events alone: its editors follow `main` through its updates.
    pub fn tell_sessions(&self, event: Option<Value>) {
        self.tell_sessions_also(event, HashMap::new());
    }

    fn tell_sessions_also(&self, event: Option<Value>, also: HashMap<u64, Outbox>) {
        let mut told = lock(&self.told);
        let mut subscribers = self.subscribers();
        subscribers.extend(also);
        if subscribers.is_empty() || (event.is_none() && !self.has_others()) {
            *told = None;
            return;
        }
        let sessions = Value::Array(self.sessions(false));
        if event.is_none() && told.as_ref() == Some(&sessions) {
            return;
        }
        let mut params = json!({ "root": self.path, "sessions": sessions });
        if let Some(event) = event {
            params["event"] = event;
        }
        let frame = wire::frame(&wire::notification("dev/sessions/changed", params));
        for outbox in subscribers.values() {
            let _ = outbox.send(Outgoing::Frame(frame.clone()));
        }
        *told = Some(sessions);
    }

    /// Makes a session named `name`, else the first tree name free, which
    /// starts with `saved`; stored at once, so a restart lists it.
    pub fn create(
        &self,
        name: Option<&str>,
        mut saved: Saved,
    ) -> Result<Arc<Conversation>, RpcError> {
        let mut state = self.state();
        let taken: Vec<String> = state.others.iter().map(Slot::name).collect();
        let free = |name: &str| name != MAIN_SESSION && !taken.iter().any(|t| t == name);
        let name = match name {
            Some(name) => {
                checked(name)?;
                if !free(name) {
                    return Err(taken_name(name));
                }
                name.to_owned()
            }
            None => session_name(|name| !free(name)),
        };
        let held = state.others.iter().map(Slot::id).max().unwrap_or(0);
        let id = store::next_session_id(&self.stored, held);
        saved.name = Some(name.clone());
        saved.created = Some(now());
        let mut store = Store::at(store::session_dir(&self.stored, id), &self.spelling);
        store.save(0, &saved);
        // So that the root is listed as one with a stored conversation.
        self.main.state().save();
        let conversation = Arc::new(Conversation::load(
            self.path.clone(),
            self.layout.clone(),
            name,
            id.to_string(),
            store,
            self.changed.clone(),
            self.idle_stop,
            self.rules.clone(),
            self.spend.clone(),
            self.remote.clone(),
        ));
        state.others.push(Slot::Loaded {
            id,
            conversation: conversation.clone(),
        });
        self.changed.notify_one();
        Ok(conversation)
    }

    /// Renames the session `session` names to `to`; answers it and its name before.
    pub fn rename(&self, session: &str, to: &str) -> Result<(Arc<Conversation>, String), RpcError> {
        if session == MAIN_SESSION {
            return Err(RpcError::new("the main session cannot be renamed"));
        }
        checked(to)?;
        let mut state = self.state();
        let at = position(&state.others, session).ok_or_else(|| self.no_session(session))?;
        let from = state.others[at].name();
        let taken = |(i, slot): (usize, &Slot)| i != at && slot.name() == to;
        if state.others.iter().enumerate().any(taken) {
            return Err(taken_name(to));
        }
        let conversation = self.loaded(&mut state.others[at]);
        conversation.rename(to);
        Ok((conversation, from))
    }

    /// Deletes the session `session` names and what it stored; refused while
    /// it is at work, unless `force`.
    pub fn delete(&self, session: &str, force: bool) -> Result<(), RpcError> {
        if session == MAIN_SESSION {
            return Err(RpcError::new(
                "the main session cannot be deleted: reset it instead",
            ));
        }
        let conversation = self.session(Some(session))?;
        let subscribers: HashMap<u64, Outbox> = conversation.subscribers().into_iter().collect();
        conversation.stop(true, force)?;
        self.state().others.retain(|slot| match slot {
            Slot::Loaded {
                conversation: held, ..
            } => !Arc::ptr_eq(held, &conversation),
            Slot::Stored { .. } => true,
        });
        self.changed.notify_one();
        let event =
            json!({ "kind": "deleted", "session": conversation.name(), "id": conversation.id() });
        self.tell_sessions_also(Some(event), subscribers);
        Ok(())
    }
}

/// The list entry of the session `id` not used since the daemon started.
fn stored_entry(id: u64, saved: &Saved) -> Value {
    let mut entry = json!({
        "name": saved.name,
        "id": id.to_string(),
        "agent": saved.agent,
        "state": if saved.closed { "closed" } else { "idle" },
        "turns": saved.turns,
        "queued": 0,
        "subagents": [],
    });
    describe_saved(saved, &mut entry);
    entry
}

fn checked(name: &str) -> Result<(), RpcError> {
    match invalid_session_name(name) {
        Some(why) => Err(RpcError::invalid_params(format!("{name:?}: {why}"))),
        None => Ok(()),
    }
}

fn taken_name(name: &str) -> RpcError {
    RpcError::new(format!("a session of this context is named {name} already"))
}
