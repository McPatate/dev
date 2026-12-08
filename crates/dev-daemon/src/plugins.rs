//! Plugins: tools that install themselves natively into a harness (hippo's
//! `hippo connect <harness>`), declared in dev's config file. The daemon runs
//! a plugin's `list` command to learn, per harness, whether it is connected,
//! offers to connect it when it is not, runs its `connect` command when the
//! user accepts, and restarts the agents of that harness so they load it.
//! It never runs a plugin's `statusline` command: it tells editors about it.
//!
//! What the user answered is kept in `plugins.json` in the state dir: the
//! offers declined, and the plugins already said to be unsupported by a
//! harness.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::conversation::Conversation;
use crate::session;
use crate::state::{Outbox, Outgoing, lock};
use crate::store;
use crate::wire::{self, RpcError};

const KEPT: &str = "plugins.json";

/// How long `list` may run: it is meant to be fast.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `connect` may run.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// The placeholder of a command's arguments the plugin's name of the harness
/// replaces.
const HARNESS: &str = "{harness}";

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    plugins: BTreeMap<String, Declared>,
}

/// A command as the config gives it: a line split by
/// [`dev_socket::split_command`], or its arguments.
#[derive(Deserialize)]
#[serde(untagged)]
enum Line {
    Text(String),
    Args(Vec<String>),
}

impl Line {
    fn args(self, plugin: &str, what: &str) -> Result<Vec<String>, String> {
        let args = match self {
            Self::Text(line) => dev_socket::split_command(&line)
                .ok_or_else(|| format!("plugin {plugin}: {what} has an unclosed quote"))?,
            Self::Args(args) => args,
        };
        if args.first().is_none_or(String::is_empty) {
            return Err(format!("plugin {plugin}: {what} is empty"));
        }
        Ok(args)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declared {
    list: Line,
    connect: Line,
    statusline: Option<Line>,
    #[serde(default)]
    statusline_env: BTreeMap<String, String>,
    /// How often an editor runs `statusline`, in seconds.
    statusline_interval: Option<f64>,
    /// Set for `list` and `connect`.
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Appended to `connect`'s arguments, by dev's harness id.
    #[serde(default)]
    connect_args: BTreeMap<String, Vec<String>>,
    /// The plugin's name of a harness, by dev's harness id, where they differ.
    #[serde(default)]
    harness_names: BTreeMap<String, String>,
}

#[derive(Clone)]
struct Plugin {
    name: String,
    list: Vec<String>,
    connect: Vec<String>,
    statusline: Option<Vec<String>>,
    statusline_env: BTreeMap<String, String>,
    statusline_interval: Option<f64>,
    env: BTreeMap<String, String>,
    connect_args: BTreeMap<String, Vec<String>>,
    harness_names: BTreeMap<String, String>,
}

impl Plugin {
    fn new(name: String, declared: Declared) -> Result<Self, String> {
        if let Some(interval) = declared.statusline_interval {
            if declared.statusline.is_none() {
                return Err(format!(
                    "plugin {name}: statusline_interval without a statusline"
                ));
            }
            if !(interval.is_finite() && interval > 0.0) {
                return Err(format!(
                    "plugin {name}: statusline_interval must be a number of seconds above 0"
                ));
            }
        }
        Ok(Self {
            list: declared.list.args(&name, "list")?,
            connect: declared.connect.args(&name, "connect")?,
            statusline: declared
                .statusline
                .map(|line| line.args(&name, "statusline"))
                .transpose()?,
            statusline_env: declared.statusline_env,
            statusline_interval: declared.statusline_interval,
            env: declared.env,
            connect_args: declared.connect_args,
            harness_names: declared.harness_names,
            name,
        })
    }

    /// Its name of dev's harness `harness`.
    fn their<'a>(&'a self, harness: &'a str) -> &'a str {
        self.harness_names
            .get(harness)
            .map_or(harness, String::as_str)
    }

    /// The `connect` command for `harness`.
    fn connect_args(&self, harness: &str) -> Vec<String> {
        let their = self.their(harness);
        let mut args: Vec<String> = self
            .connect
            .iter()
            .map(|arg| arg.replace(HARNESS, their))
            .collect();
        args.extend(
            self.connect_args
                .get(harness)
                .into_iter()
                .flatten()
                .cloned(),
        );
        args
    }

    fn entry(&self) -> Value {
        let statusline = self.statusline.as_ref().map(|command| {
            let mut statusline = json!({ "command": command, "env": self.statusline_env });
            if let Some(interval) = self.statusline_interval {
                statusline["interval"] = if interval.fract() == 0.0 && interval < 1e15 {
                    (interval as u64).into()
                } else {
                    interval.into()
                };
            }
            statusline
        });
        json!({
            "name": self.name,
            "list": self.list,
            "connect": self.connect,
            "connect_args": self.connect_args,
            "harness_names": self.harness_names,
            "statusline": statusline,
        })
    }
}

/// The config file's plugins, or why it cannot be read; none when it does not exist.
fn read_config(path: &Path) -> (Vec<Plugin>, Option<String>) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), None),
        Err(error) => {
            return (
                Vec::new(),
                Some(format!("cannot read {}: {error}", path.display())),
            );
        }
    };
    let parsed: ConfigFile = match toml_edit::de::from_str(&text) {
        Ok(parsed) => parsed,
        Err(error) => {
            return (Vec::new(), Some(format!("{}: {error}", path.display())));
        }
    };
    let mut plugins = Vec::new();
    for (name, declared) in parsed.plugins {
        match Plugin::new(name, declared) {
            Ok(plugin) => plugins.push(plugin),
            Err(error) => return (Vec::new(), Some(format!("{}: {error}", path.display()))),
        }
    }
    // Listed as the file declares them, which the map above does not keep.
    let order: Vec<String> = text
        .parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|document| {
            let plugins = document.get("plugins")?.as_table_like()?;
            Some(plugins.iter().map(|(name, _)| name.to_owned()).collect())
        })
        .unwrap_or_default();
    plugins.sort_by_key(|plugin| order.iter().position(|name| *name == plugin.name));
    (plugins, None)
}

/// What a plugin's `list` told.
#[derive(Clone)]
enum Listed {
    /// Whether it is connected, by the plugin's name of each harness it supports.
    Known(HashMap<String, bool>),
    /// Why nothing is known.
    Unknown(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Connected,
    NotConnected,
    Unsupported,
    Unknown,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::NotConnected => "not_connected",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

fn state(plugin: &Plugin, listed: Option<&Listed>, harness: &str) -> State {
    match listed {
        Some(Listed::Known(harnesses)) => match harnesses.get(plugin.their(harness)) {
            Some(true) => State::Connected,
            Some(false) => State::NotConnected,
            None => State::Unsupported,
        },
        Some(Listed::Unknown(_)) | None => State::Unknown,
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Pair {
    plugin: String,
    harness: String,
}

impl Pair {
    fn new(plugin: &str, harness: &str) -> Self {
        Self {
            plugin: plugin.to_owned(),
            harness: harness.to_owned(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    declined: Vec<Pair>,
    #[serde(default)]
    told_unsupported: Vec<Pair>,
}

struct Inner {
    plugins: Vec<Plugin>,
    /// Why the config file cannot be used.
    error: Option<String>,
    /// What each plugin's `list` told, by plugin, since the last change;
    /// `None` until listed again.
    listed: Option<HashMap<String, Listed>>,
    /// Bumped by each change that makes `listed` stale.
    generation: u64,
    /// The offers sent since the daemon started or the last refresh.
    offered: HashSet<Pair>,
    /// Bumped by each connect that succeeds.
    connects: u64,
    /// `(connects, pair)` of each connect that succeeded.
    connected: Vec<(u64, Pair)>,
    kept: Kept,
}

pub struct Plugins {
    config: Option<PathBuf>,
    kept_file: PathBuf,
    /// Dev's harness ids, as the registry lists them.
    harnesses: Vec<String>,
    list_timeout: Duration,
    connect_timeout: Duration,
    inner: Mutex<Inner>,
    /// Held while the plugins' `list` commands run, so one run serves all.
    checking: tokio::sync::Mutex<()>,
    /// The connections that asked for `dev/plugins`, told of its changes.
    listeners: Mutex<HashMap<u64, Outbox>>,
}

impl Plugins {
    /// The plugins of the config file at `config` (`None` when it has no
    /// path), for the harnesses `harnesses`, with what is kept in `state`,
    /// the daemon's state dir. `$DEV_PLUGIN_TIMEOUT_MS` replaces both
    /// commands' timeouts.
    pub fn load(config: Option<PathBuf>, state: &Path, harnesses: Vec<String>) -> Self {
        let kept_file = state.join(KEPT);
        let kept = match std::fs::read(&kept_file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!("cannot read {}: {error}", kept_file.display());
                Kept::default()
            }),
            Err(_) => Kept::default(),
        };
        let timeout = std::env::var("DEV_PLUGIN_TIMEOUT_MS")
            .ok()
            .and_then(|ms| ms.trim().parse().ok())
            .map(Duration::from_millis);
        let plugins = Self {
            config,
            kept_file,
            harnesses,
            list_timeout: timeout.unwrap_or(LIST_TIMEOUT),
            connect_timeout: timeout.unwrap_or(CONNECT_TIMEOUT),
            inner: Mutex::new(Inner {
                plugins: Vec::new(),
                error: None,
                listed: None,
                generation: 0,
                offered: HashSet::new(),
                connects: 0,
                connected: Vec::new(),
                kept,
            }),
            checking: tokio::sync::Mutex::new(()),
            listeners: Mutex::default(),
        };
        plugins.reload();
        plugins
    }

    /// Reads the config file again; what was listed and offered is forgotten.
    fn reload(&self) {
        let (plugins, error) = match &self.config {
            Some(path) => read_config(path),
            None => (Vec::new(), Some("dev's config file has no path".into())),
        };
        if let Some(error) = &error {
            tracing::warn!("plugins: {error}");
        }
        let mut inner = lock(&self.inner);
        inner.plugins = plugins;
        inner.error = error;
        inner.listed = None;
        inner.generation += 1;
        inner.offered.clear();
    }

    fn keep(&self, kept: &Kept) {
        let bytes = serde_json::to_vec_pretty(kept).expect("plugins serialize");
        if let Err(error) = store::write_private(&self.kept_file, &bytes) {
            tracing::warn!("cannot keep {}: {error}", self.kept_file.display());
        }
    }

    /// What each plugin's `list` told, run unless known since the last change.
    async fn listed(&self) -> HashMap<String, Listed> {
        let _checking = self.checking.lock().await;
        let (plugins, generation) = {
            let inner = lock(&self.inner);
            if let Some(listed) = &inner.listed {
                return listed.clone();
            }
            (inner.plugins.clone(), inner.generation)
        };
        let runs = plugins.iter().map(|plugin| async {
            let listed = list(plugin, self.list_timeout).await;
            if let Listed::Unknown(why) = &listed {
                tracing::info!(plugin = plugin.name, "plugin state unknown: {why}");
            }
            (plugin.name.clone(), listed)
        });
        let listed: HashMap<String, Listed> =
            futures::future::join_all(runs).await.into_iter().collect();
        {
            let mut inner = lock(&self.inner);
            if inner.generation == generation {
                inner.listed = Some(listed.clone());
            }
        }
        self.broadcast();
        listed
    }

    /// Makes the next check run the `list` commands again.
    fn stale(&self) {
        let mut inner = lock(&self.inner);
        inner.listed = None;
        inner.generation += 1;
    }

    /// An agent of `harness` is starting for `conversation`: checks the
    /// plugins in the background, offering to connect each one that is not
    /// and saying once ever which are unsupported.
    pub fn agent_started(self: &Arc<Self>, harness: &str, conversation: &Arc<Conversation>) {
        if lock(&self.inner).plugins.is_empty() {
            return;
        }
        let plugins = self.clone();
        let harness = harness.to_owned();
        let conversation = conversation.clone();
        tokio::spawn(async move { plugins.check(&harness, &conversation).await });
    }

    async fn check(&self, harness: &str, conversation: &Arc<Conversation>) {
        let listed = self.listed().await;
        let subscribers = conversation.subscribers();
        let mut offers = Vec::new();
        let mut unsupported = Vec::new();
        {
            let mut inner = lock(&self.inner);
            let inner = &mut *inner;
            for plugin in &inner.plugins {
                let pair = Pair::new(&plugin.name, harness);
                match state(plugin, listed.get(&plugin.name), harness) {
                    State::NotConnected
                        if !subscribers.is_empty()
                            && !inner.kept.declined.contains(&pair)
                            && inner.offered.insert(pair.clone()) =>
                    {
                        offers.push(pair);
                    }
                    State::Unsupported if !inner.kept.told_unsupported.contains(&pair) => {
                        inner.kept.told_unsupported.push(pair.clone());
                        unsupported.push(pair);
                    }
                    _ => {}
                }
            }
            if !unsupported.is_empty() {
                self.keep(&inner.kept);
            }
        }
        for pair in &unsupported {
            let text = format!("{} unsupported for {}", pair.plugin, pair.harness);
            conversation.push(json!({ "kind": "note", "text": text }));
        }
        if !offers.is_empty() {
            let session = conversation.name();
            for pair in offers {
                let params = json!({
                    "root": conversation.path,
                    "session": session,
                    "plugin": pair.plugin,
                    "harness": pair.harness,
                });
                let frame = wire::frame(&wire::notification("dev/plugin/offer", params));
                for (_, outbox) in &subscribers {
                    let _ = outbox.send(Outgoing::Frame(frame.clone()));
                }
            }
            self.broadcast();
        } else if !unsupported.is_empty() {
            self.broadcast();
        }
    }

    /// The `dev/plugins` result; with `refresh`, the config file is read and
    /// the `list` commands run again first. Else, with no `list` result kept,
    /// it answers at once, every state `unknown` and `checking: true`, the
    /// commands running in the background, and `dev/plugins/changed` tells
    /// what they said. `conn` hears of changes from then on.
    pub async fn list(self: &Arc<Self>, conn: u64, outbox: &Outbox, refresh: bool) -> Value {
        lock(&self.listeners).insert(conn, outbox.clone());
        if refresh {
            self.reload();
            self.listed().await;
        } else if lock(&self.inner).listed.is_none() {
            let plugins = self.clone();
            tokio::spawn(async move { plugins.listed().await });
        }
        self.snapshot()
    }

    fn snapshot(&self) -> Value {
        let inner = lock(&self.inner);
        let checking = inner.listed.is_none() && !inner.plugins.is_empty();
        let plugins: Vec<Value> = inner
            .plugins
            .iter()
            .map(|plugin| {
                let listed = inner.listed.as_ref().and_then(|l| l.get(&plugin.name));
                let harnesses: Vec<Value> = self
                    .harnesses
                    .iter()
                    .map(|harness| {
                        let pair = Pair::new(&plugin.name, harness);
                        let state = state(plugin, listed, harness);
                        let declined = inner.kept.declined.contains(&pair);
                        json!({
                            "harness": harness,
                            "plugin_harness": plugin.their(harness),
                            "state": state.name(),
                            "declined": declined,
                            "offer": state == State::NotConnected && !declined,
                            "unsupported_shown": inner.kept.told_unsupported.contains(&pair),
                        })
                    })
                    .collect();
                let mut entry = plugin.entry();
                entry["error"] = match listed {
                    Some(Listed::Unknown(why)) => why.as_str().into(),
                    _ => Value::Null,
                };
                entry["harnesses"] = harnesses.into();
                entry
            })
            .collect();
        json!({
            "config": self.config,
            "error": inner.error,
            "plugins": plugins,
            "checking": checking,
        })
    }

    fn broadcast(&self) {
        let mut listeners = lock(&self.listeners);
        if listeners.is_empty() {
            return;
        }
        let frame = wire::frame(&wire::notification("dev/plugins/changed", self.snapshot()));
        listeners.retain(|_, outbox| outbox.send(Outgoing::Frame(frame.clone())).is_ok());
    }

    pub fn disconnect(&self, conn: u64) {
        lock(&self.listeners).remove(&conn);
    }

    fn plugin(&self, plugin: &str, harness: &str) -> Result<Plugin, RpcError> {
        if !self.harnesses.iter().any(|h| h == harness) {
            return Err(RpcError::new(format!("dev has no harness {harness}")));
        }
        lock(&self.inner)
            .plugins
            .iter()
            .find(|p| p.name == plugin)
            .cloned()
            .ok_or_else(|| RpcError::new(format!("no plugin {plugin} is declared")))
    }

    /// `dev/plugin/connect`: runs `plugin`'s `connect` for `harness`, then
    /// its `list`. A connect that succeeds makes the agents of `harness`
    /// restart before their next prompt. A pair `list` says is connected
    /// already is left alone (`already: true`), unless `force`.
    pub async fn connect(
        &self,
        plugin: &str,
        harness: &str,
        confirm: bool,
        force: bool,
    ) -> Result<Value, RpcError> {
        let found = self.plugin(plugin, harness)?;
        if !confirm {
            return Err(RpcError::new(format!(
                "connecting {plugin} edits {harness}'s config files: ask the user, then send confirm: true"
            )));
        }
        if !force {
            let listed = self.listed().await;
            if state(&found, listed.get(plugin), harness) == State::Connected {
                return Ok(json!({
                    "plugin": plugin,
                    "harness": harness,
                    "ok": true,
                    "state": State::Connected.name(),
                    "restart": false,
                    "already": true,
                }));
            }
        }
        let command = found.connect_args(harness);
        let (ok, outcome) = match run(&command, &found.env, self.connect_timeout).await {
            Ok(output) => connected(&output),
            Err(error) => (false, json!({ "ok": false, "error": error })),
        };
        if ok {
            let pair = Pair::new(plugin, harness);
            let mut inner = lock(&self.inner);
            inner.connects += 1;
            let connects = inner.connects;
            inner.connected.push((connects, pair.clone()));
            let before = inner.kept.declined.len();
            inner.kept.declined.retain(|p| *p != pair);
            if inner.kept.declined.len() != before {
                self.keep(&inner.kept);
            }
        } else {
            tracing::info!(plugin, harness, "plugin connect failed: {outcome}");
        }
        self.stale();
        let listed = self.listed().await;
        let state = state(&found, listed.get(plugin), harness);
        Ok(json!({
            "plugin": plugin,
            "harness": harness,
            "ok": ok,
            "outcome": outcome,
            "state": state.name(),
            "restart": ok,
        }))
    }

    /// `dev/plugin/decline`: no more offers of `plugin` for `harness` until
    /// forgotten; nothing for a pair known to be connected.
    pub fn decline(&self, plugin: &str, harness: &str) -> Result<Value, RpcError> {
        let found = self.plugin(plugin, harness)?;
        let pair = Pair::new(plugin, harness);
        {
            let mut inner = lock(&self.inner);
            let listed = inner.listed.as_ref().and_then(|l| l.get(plugin));
            if state(&found, listed, harness) == State::Connected {
                return Ok(json!({}));
            }
            if !inner.kept.declined.contains(&pair) {
                inner.kept.declined.push(pair);
                self.keep(&inner.kept);
            }
        }
        self.broadcast();
        Ok(json!({}))
    }

    /// `dev/plugin/forget`: forgets that `plugin` was declined or said to be
    /// unsupported for `harness`, so the next agent start asks or says it again.
    pub fn forget(&self, plugin: &str, harness: &str) -> Result<Value, RpcError> {
        self.plugin(plugin, harness)?;
        let pair = Pair::new(plugin, harness);
        {
            let mut inner = lock(&self.inner);
            inner.offered.remove(&pair);
            inner.kept.declined.retain(|p| *p != pair);
            inner.kept.told_unsupported.retain(|p| *p != pair);
            self.keep(&inner.kept);
        }
        self.broadcast();
        Ok(json!({}))
    }

    /// A mark of the connects so far, for an agent of a harness to be compared
    /// with [`Plugins::connected_since`].
    pub fn connects(&self) -> u64 {
        lock(&self.inner).connects
    }

    /// The plugins connected to `harness` since the mark `since`: an agent
    /// started then restarts to load them.
    pub fn connected_since(&self, harness: &str, since: u64) -> Vec<String> {
        let inner = lock(&self.inner);
        let mut plugins: Vec<String> = inner
            .connected
            .iter()
            .filter(|(at, pair)| *at > since && pair.harness == harness)
            .map(|(_, pair)| pair.plugin.clone())
            .collect();
        plugins.dedup();
        plugins
    }
}

struct Output {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs `command` with no shell and nothing on its stdin, in its own process
/// group, killed with that group after `timeout`.
async fn run(
    command: &[String],
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> Result<Output, String> {
    let child = Command::new(&command[0])
        .args(&command[1..])
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("cannot run {}: {error}", command[0]))?;
    let pid = child.id();
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(Output {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
        Ok(Err(error)) => Err(format!("{} failed: {error}", command.join(" "))),
        Err(_) => {
            if let Some(pid) = pid {
                session::kill_group(pid);
            }
            Err(format!(
                "{} did not answer within {} ms",
                command.join(" "),
                timeout.as_millis()
            ))
        }
    }
}

/// The JSON object of a plugin's output: all of it, else its last line.
fn json_of(stdout: &str) -> Option<serde_json::Map<String, Value>> {
    let parse = |text: &str| match serde_json::from_str(text.trim()) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    };
    parse(stdout).or_else(|| parse(stdout.lines().rfind(|l| !l.trim().is_empty())?))
}

/// The first line of `text` that says something, cut to a line's length.
fn first_line(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    line.trim().chars().take(200).collect()
}

fn failed(output: &Output) -> String {
    let code = output
        .code
        .map_or_else(|| "killed by a signal".to_owned(), |c| format!("exit {c}"));
    let said = first_line(&output.stderr);
    let said = if said.is_empty() {
        first_line(&output.stdout)
    } else {
        said
    };
    if said.is_empty() {
        code
    } else {
        format!("{code}: {said}")
    }
}

async fn list(plugin: &Plugin, timeout: Duration) -> Listed {
    let output = match run(&plugin.list, &plugin.env, timeout).await {
        Ok(output) => output,
        Err(error) => return Listed::Unknown(error),
    };
    if output.code != Some(0) {
        return Listed::Unknown(failed(&output));
    }
    let Some(object) = json_of(&output.stdout) else {
        return Listed::Unknown("its output is no JSON object".into());
    };
    if object.get("ok") != Some(&Value::Bool(true)) {
        let error = object.get("error").and_then(Value::as_str);
        return Listed::Unknown(error.unwrap_or("it did not answer ok").to_owned());
    }
    let Some(harnesses) = object.get("harnesses").and_then(Value::as_array) else {
        return Listed::Unknown("its output has no harnesses".into());
    };
    let harnesses = harnesses
        .iter()
        .filter_map(|entry| {
            let name = entry.get("harness")?.as_str()?;
            let connected = entry.get("connected").and_then(Value::as_bool);
            Some((name.to_owned(), connected.unwrap_or(false)))
        })
        .collect();
    Listed::Known(harnesses)
}

/// Whether a `connect` run succeeded, and what it said: its JSON object, or
/// one made of why it failed.
fn connected(output: &Output) -> (bool, Value) {
    let object = json_of(&output.stdout);
    let ok = output.code == Some(0)
        && object
            .as_ref()
            .is_some_and(|o| o.get("ok") == Some(&Value::Bool(true)));
    match object {
        Some(mut object) => {
            if !ok && !object.contains_key("error") {
                object.insert("error".into(), failed(output).into());
            }
            (ok, Value::Object(object))
        }
        None => (false, json!({ "ok": false, "error": failed(output) })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(code: i32, stdout: &str) -> Output {
        Output {
            code: Some(code),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[test]
    fn the_config_declares_plugins() {
        let dir = std::env::temp_dir().join(format!("dev-plugins-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            r#"
[plugins.zed]
list = "zed list"
connect = "zed connect"

[plugins.hippo]
list = "hippo --agent connect --list"
connect = ["hippo", "--agent", "connect", "{harness}"]
statusline = "hippo statusline"
statusline_env = { HIPPO_PIXEL = "1" }
statusline_interval = 3
connect_args = { claude = ["--no-statusline"] }
harness_names = { agy = "antigravity" }
"#,
        )
        .unwrap();
        let (plugins, error) = read_config(&path);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(plugins[0].name, "zed", "as declared, not sorted");
        let hippo = &plugins[1];
        assert_eq!(hippo.list, ["hippo", "--agent", "connect", "--list"]);
        assert_eq!(
            hippo.connect_args("claude"),
            ["hippo", "--agent", "connect", "claude", "--no-statusline"]
        );
        assert_eq!(hippo.connect_args("agy")[3], "antigravity");
        assert_eq!(hippo.entry()["statusline"]["env"]["HIPPO_PIXEL"], "1");
        assert_eq!(hippo.entry()["statusline"]["interval"], 3);
        assert!(plugins[0].entry()["statusline"].is_null());

        let interval = |line: &str| {
            std::fs::write(
                &path,
                format!("[plugins.x]\nlist = \"a\"\nconnect = \"b\"\n{line}\n"),
            )
            .unwrap();
            read_config(&path)
        };
        let (plugins, error) = interval("statusline = \"s\"\nstatusline_interval = 0.5");
        assert!(error.is_none(), "{error:?}");
        assert_eq!(plugins[0].entry()["statusline"]["interval"], 0.5);
        assert!(
            interval("statusline_interval = 2")
                .1
                .unwrap()
                .contains("without a statusline")
        );
        assert!(
            interval("statusline = \"s\"\nstatusline_interval = 0")
                .1
                .unwrap()
                .contains("above 0")
        );

        std::fs::write(&path, "[plugins.x]\nlist = \"a\"\nconect = \"b\"\n").unwrap();
        let (plugins, error) = read_config(&path);
        assert!(plugins.is_empty() && error.unwrap().contains("conect"));
        std::fs::write(&path, "[plugins.x]\nlist = \"\"\nconnect = \"b\"\n").unwrap();
        assert!(read_config(&path).1.unwrap().contains("list is empty"));
        let (plugins, error) = read_config(&dir.join("missing.toml"));
        assert!(plugins.is_empty() && error.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_outputs_tell_states() {
        let known = |text: &str| json_of(text).is_some();
        assert!(known("{\"ok\":true}\n"));
        assert!(known("warming up\n{\"ok\":true}\n"));
        assert!(!known("usage: hippo"));
        let (ok, outcome) = connected(&output(0, r#"{"ok":true,"changed":["a"]}"#));
        assert!(ok && outcome["changed"][0] == "a");
        let (ok, outcome) = connected(&output(1, r#"{"ok":false,"error":"no","hint":"h"}"#));
        assert!(!ok && outcome["hint"] == "h" && outcome["error"] == "no");
        let (ok, outcome) = connected(&output(2, "usage"));
        assert!(!ok && outcome["error"] == "exit 2: usage");
    }
}
