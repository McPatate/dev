use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_client_protocol::v1::schema::CancelNotification;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::changes;
use crate::contexts::{self, comments, poll, review as pr};
use crate::conversation::Conversation;
use crate::files;
use crate::messages;
use crate::mirror;
use crate::peers;
use crate::session;
use crate::sessions;
use crate::shell;
use crate::snapshot::Repo;
use crate::state::{Daemon, Outbox, Outgoing, Root};
use crate::store;
use crate::tree::Tree;
use crate::turn;
use crate::version;
use crate::wire::{self, RpcError};
use crate::workspaces::{self, bases, trees};

static CONNECTIONS: AtomicU64 = AtomicU64::new(0);

pub fn next_conn_id() -> u64 {
    CONNECTIONS.fetch_add(1, Ordering::Relaxed)
}

/// Accepts connections until `dev/shutdown`.
pub async fn serve(daemon: Arc<Daemon>, listener: UnixListener) {
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let conn = next_conn_id();
                    tokio::spawn(connection(daemon.clone(), stream, conn));
                }
                Err(error) => tracing::warn!("accept failed: {error}"),
            },
            () = daemon.shutdown.notified() => return,
        }
    }
}

async fn connection(daemon: Arc<Daemon>, stream: UnixStream, conn: u64) {
    let (reader, mut writer) = stream.into_split();
    let (outbox, mut queue) = mpsc::unbounded_channel::<Outgoing>();
    tokio::spawn(async move {
        while let Some(item) = queue.recv().await {
            match item {
                Outgoing::Message(message) => {
                    if wire::write_message(&mut writer, &message).await.is_err() {
                        break;
                    }
                }
                Outgoing::Frame(frame) => {
                    if writer.write_all(&frame).await.is_err() {
                        break;
                    }
                }
                Outgoing::Flush(done) => {
                    let _ = done.send(());
                }
            }
        }
    });

    let mut reader = BufReader::new(reader);
    loop {
        let message = match wire::read_message(&mut reader).await {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(conn, "dropping connection: {error}");
                break;
            }
        };
        spawn_request(daemon.clone(), outbox.clone(), conn, message);
    }
    daemon.disconnect(conn);
}

pub fn spawn_request(daemon: Arc<Daemon>, outbox: Outbox, conn: u64, message: Value) {
    let (Some(id), Some(method)) = (message.get("id"), message.get("method")) else {
        return;
    };
    let id = id.clone();
    let method = method.as_str().unwrap_or_default().to_owned();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    tokio::spawn(request(daemon, outbox, conn, id, method, params));
}

#[derive(Deserialize)]
struct RootParams {
    root: String,
}

#[derive(Deserialize)]
struct SessionParams {
    /// The session of the root's workspace: `main` when absent.
    session: Option<String>,
}

#[derive(Deserialize)]
struct PermissionReply {
    id: Value,
    option_id: Option<String>,
    answer: Option<agent_client_protocol::v1::schema::CreateElicitationResponse>,
}

#[derive(Deserialize)]
struct RuleId {
    id: u64,
}

#[derive(Deserialize)]
struct Confirm {
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
struct PluginHarness {
    plugin: String,
    harness: String,
    #[serde(default)]
    confirm: bool,
    /// Connects again a pair already connected.
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Unqueue {
    Group { ids: Vec<u64> },
    Single { id: Value },
}

#[derive(Deserialize)]
struct ReviewFile {
    path: String,
    /// Takes a new snapshot of the work tree first.
    #[serde(default)]
    fresh: bool,
}

#[derive(Deserialize)]
struct Approve {
    files: Option<Vec<changes::Approved>>,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
struct PrApprove {
    files: Option<Vec<changes::Approved>>,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
struct Remove {
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
struct Threads {
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize)]
struct Reply {
    thread: String,
    body: String,
}

#[derive(Deserialize)]
struct SendComment {
    id: String,
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
struct EditComment {
    id: String,
    body: Option<String>,
}

#[derive(Deserialize)]
struct Body {
    body: String,
}

#[derive(Deserialize)]
struct Submit {
    event: comments::Event,
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
struct Ready {
    ready: bool,
    #[serde(default)]
    confirm: bool,
    /// The PR, when it is not the one of the root's context or branch.
    number: Option<u64>,
    repo: Option<String>,
}

#[derive(Deserialize)]
struct Resolve {
    thread: String,
    resolved: bool,
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
struct Switch {
    agent: String,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
struct SetConfig {
    id: String,
    value: String,
}

#[derive(Deserialize)]
struct Saved {
    path: PathBuf,
    before: Option<String>,
}

fn numeric_id(id: &Value) -> Option<u64> {
    match id {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn parse<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    let params = if params.is_null() {
        json!({})
    } else {
        params.clone()
    };
    serde_json::from_value(params).map_err(RpcError::invalid_params)
}

/// The `root` of the params, resolved: one directory is one root, however the
/// editor spelled it.
fn root_path(params: &Value) -> Result<PathBuf, RpcError> {
    let RootParams { root } = parse(params)?;
    let path = Path::new(&root);
    if !path.is_absolute() {
        return Err(RpcError::invalid_params("root must be an absolute path"));
    }
    Ok(store::resolve(&path.components().collect::<PathBuf>()))
}

/// The workspace whose home or tree the `root` of the params is, or which it
/// names: its conversations are keyed by its home.
fn workspace(daemon: &Daemon, params: &Value) -> Result<Arc<Root>, RpcError> {
    let RootParams { root } = parse(params)?;
    if !Path::new(&root).is_absolute()
        && let Some(named) = daemon.workspaces.find(&root)
    {
        return Ok(daemon.root(&named.home));
    }
    Ok(daemon.root(&daemon.home(&root_path(params)?)))
}

/// The workspace of the params and the session they name, `main` by default.
fn conversation(
    daemon: &Daemon,
    params: &Value,
) -> Result<(Arc<Root>, Arc<Conversation>), RpcError> {
    let root = workspace(daemon, params)?;
    let SessionParams { session } = parse(params)?;
    let conversation = root.session(session.as_deref())?;
    Ok((root, conversation))
}

/// The agent a client says its next prompt goes to (`agent`), for a session
/// that has none yet, when the daemon knows it.
fn wanted_agent<'a>(daemon: &Daemon, params: &'a Value) -> Option<&'a str> {
    params["agent"]
        .as_str()
        .filter(|agent| daemon.registry.get(agent).is_some())
}

/// The git tree the `root` of the params names, for the change sets and
/// their review, with its work tree.
async fn tree(daemon: &Daemon, params: &Value) -> Result<(Arc<Tree>, Repo), RpcError> {
    let tree = daemon.tree(&daemon.tree_path(&root_path(params)?));
    // Its workspace is listed by `dev/roots` with what waits for review.
    daemon.root(&daemon.home(&tree.path));
    let repo = Repo::open(&tree.path)
        .await
        .map_err(|error| RpcError::new(format!("change sets are unavailable: {error:#}")))?;
    Ok((tree, repo))
}

/// The path of a per-PR request: a tree's, or a review checkout's.
fn pr_path(daemon: &Daemon, params: &Value) -> Result<PathBuf, RpcError> {
    Ok(daemon.tree_path(&root_path(params)?))
}

#[derive(Deserialize)]
struct WorkspaceParams {
    workspace: String,
}

/// The home of the named workspace the `workspace` of the params names, or
/// of the workspace without a name whose home it is.
fn home(daemon: &Daemon, params: &Value) -> Result<PathBuf, RpcError> {
    let WorkspaceParams { workspace } = parse(params)?;
    if let Some(found) = daemon.workspaces.find(&workspace) {
        return Ok(found.home);
    }
    Err(RpcError::new(format!(
        "there is no named workspace {workspace}"
    )))
}

/// [`pr_path`] for a request that reaches GitHub: refused, before any `gh`
/// run, for a tree whose remote is not on GitHub.
async fn github_pr_path(daemon: &Daemon, params: &Value) -> Result<PathBuf, RpcError> {
    let path = pr_path(daemon, params)?;
    workspaces::link::github_side(&path).await?;
    Ok(path)
}

/// Has GitHub's ticks of the PR's `files` follow what was just marked viewed
/// or not here, without the request waiting for it.
fn tick_soon(root: PathBuf, repo: Repo, files: Option<Vec<String>>) {
    tokio::spawn(async move {
        if let Err(error) = pr::sync(&root, &repo, files, false).await {
            tracing::debug!("GitHub's viewed files were not updated: {}", error.message);
        }
    });
}

async fn pr_repo(root: &Path) -> Result<Repo, RpcError> {
    Repo::open(root)
        .await
        .map_err(|error| RpcError::new(format!("the PR review is unavailable: {error:#}")))
}

/// Cancels what `conversation` is at: its turn, the sends that wait, its
/// permissions.
fn cancel(conversation: &Arc<Conversation>) -> Result<(), RpcError> {
    conversation.unqueue_all();
    conversation.cancel_handover.notify_waiters();
    let conn = conversation
        .state()
        .session
        .as_ref()
        .and_then(|s| s.conn.clone());
    if let Some((cx, session_id)) = conn {
        cx.send_notification(CancelNotification::new(session_id))
            .map_err(|e| RpcError::new(e.to_string()))?;
    }
    conversation.cancel_permissions();
    Ok(())
}

async fn request(
    daemon: Arc<Daemon>,
    outbox: Outbox,
    conn: u64,
    id: Value,
    method: String,
    params: Value,
) {
    tracing::debug!(conn, method, "request");
    crate::remote::note_input(&daemon, &method);
    let mut params = params;
    if let Some(host) = peers::route(&mut params) {
        daemon
            .peers
            .forward(conn, &outbox, host, id, &method, params);
        return;
    }
    let result = handle(&daemon, &outbox, conn, &id, &method, &params).await;
    let message = match result {
        Ok(None) => return,
        Ok(Some(result)) => wire::response(&id, result),
        Err(error) => {
            tracing::info!(conn, method, "error: {}", error.message);
            wire::error_response(&id, &error)
        }
    };
    let restart = method == "dev/restart" && message.get("error").is_none();
    if restart {
        version::ask_restart();
    }
    let _ = outbox.send(Outgoing::Message(message));
    if method == "dev/shutdown" || restart {
        let (done, flushed) = oneshot::channel();
        let _ = outbox.send(Outgoing::Flush(done));
        let _ = flushed.await;
        daemon.shutdown.notify_one();
    }
}

// Keep the command and vault independent of the browser.
async fn hippo_status() -> Result<Value, RpcError> {
    for args in [&["status", "--json"][..], &["statusline"][..]] {
        let output = tokio::process::Command::new("hippo")
            .args(args)
            .env("NO_COLOR", "1")
            .env_remove("HIPPO_PIXEL")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(std::time::Duration::from_secs(3), output).await {
            Ok(Ok(out)) if out.status.success() => {
                if args[0] == "statusline" {
                    return Ok(json!({ "line": String::from_utf8_lossy(&out.stdout).trim() }));
                }
                if let Ok(data) = serde_json::from_slice::<Value>(&out.stdout)
                    && (data.is_null() || data["version"] == 1)
                {
                    return Ok(json!({"status":data}));
                }
            }
            Ok(Ok(_)) => continue, // Older Hippo lacks --json.
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({ "line": null }));
            }
            _ => break,
        }
    }
    Err(RpcError::new("Hippo status unavailable"))
}

/// Returns `Ok(None)` when the handler already queued its own response.
async fn handle(
    daemon: &Arc<Daemon>,
    outbox: &Outbox,
    conn: u64,
    id: &Value,
    method: &str,
    params: &Value,
) -> Result<Option<Value>, RpcError> {
    let result = match method {
        "dev/interaction" => Value::Null,
        "dev/agents" => daemon.registry.to_json(),
        "dev/roots" => daemon.summary(),
        "dev/hippo/status" => hippo_status().await?,
        "dev/top" => daemon.top().await,
        "dev/watch" => {
            daemon.watch(conn, outbox, id);
            return Ok(None);
        }
        "dev/subscribe" => {
            let (root, conversation) = conversation(daemon, params)?;
            let layout = root.layout();
            let mut counted = false;
            for path in &layout.trees {
                let tree = daemon.tree(path);
                changes::count(&tree).await;
                counted |= tree.review().is_some();
            }
            let review = counted.then(|| daemon.review_of(&layout));
            conversation
                .state()
                .seed_config(wanted_agent(daemon, params), daemon.registry.default_id());
            root.subscribe(&conversation, conn, outbox, id, review);
            daemon.github.subscribed();
            return Ok(None);
        }
        "dev/image/publish" => {
            if daemon.remote.is_remote_conn(conn) {
                return Err(RpcError::new("publish images from the local socket"));
            }
            let (_, root) = conversation(daemon, params)?;
            crate::images::publish(&root, params).await?
        }
        "dev/image/put" | "dev/image/get" => {
            let (_, root) = conversation(daemon, params)?;
            crate::images::transfer(&root, params, method == "dev/image/put").await?
        }
        "dev/send" => {
            let (root, conversation) = conversation(daemon, params)?;
            let send = parse(params)?;
            sessions::reopen(&root, &conversation);
            conversation.subscribe_quietly(conn, outbox);
            turn::send(daemon, &root, &conversation, send).await?
        }
        "dev/seen" => {
            conversation(daemon, params)?.1.seen();
            json!({})
        }
        "dev/cancel" => {
            cancel(&conversation(daemon, params)?.1)?;
            json!({})
        }
        "dev/reset" => {
            conversation(daemon, params)?.1.reset();
            json!({})
        }
        "dev/switch" => {
            let (_, root) = conversation(daemon, params)?;
            let Switch { agent, dry_run } = parse(params)?;
            root.switch(&daemon.registry, &agent, dry_run)?
        }
        "dev/setConfig" => {
            let (_, root) = conversation(daemon, params)?;
            let SetConfig { id, value } = parse(params)?;
            root.state()
                .seed_config(wanted_agent(daemon, params), daemon.registry.default_id());
            session::set_config(daemon, &root, id, value).await?;
            json!({})
        }
        "dev/unqueue" => {
            let (_, root) = conversation(daemon, params)?;
            let ids = match parse(params)? {
                Unqueue::Single { id } => vec![
                    numeric_id(&id)
                        .ok_or_else(|| RpcError::invalid_params("id must be a queued send id"))?,
                ],
                Unqueue::Group { ids } => ids,
            };
            if !root.unqueue(&ids) {
                return Err(RpcError::new("no such queued send"));
            }
            json!({})
        }
        "dev/permissionReply" => {
            let (_, root) = conversation(daemon, params)?;
            let reply: PermissionReply = parse(params)?;
            let permission = numeric_id(&reply.id)
                .ok_or_else(|| RpcError::invalid_params("id must be a permission id"))?;
            if !root.answer_permission(permission, reply.option_id, reply.answer) {
                return Err(RpcError::new("no such pending permission"));
            }
            json!({})
        }
        "dev/session/list" => sessions::list(&*workspace(daemon, params)?),
        "dev/session/create" => {
            let root = workspace(daemon, params)?;
            sessions::create(daemon, &root, parse(params)?).await?
        }
        "dev/archives" => sessions::archives(daemon),
        "dev/archive/read" => sessions::archive(daemon, parse(params)?)?,
        "dev/session/handover" => {
            let (root, conversation) = conversation(daemon, params)?;
            sessions::handover(daemon, &root, &conversation)?
        }
        "dev/session/receive" => {
            sessions::receive(daemon, &workspace(daemon, params)?, parse(params)?)?
        }
        "dev/session/moved" => {
            let (root, conversation) = conversation(daemon, params)?;
            sessions::moved(&root, &conversation, parse(params)?)?
        }
        "dev/session/rename" => sessions::rename(&*workspace(daemon, params)?, parse(params)?)?,
        "dev/session/close" => sessions::close(&*workspace(daemon, params)?, parse(params)?)?,
        "dev/session/open" => sessions::open(&*workspace(daemon, params)?, parse(params)?)?,
        "dev/session/delete" => {
            let root = workspace(daemon, params)?;
            sessions::delete(daemon, &root, parse(params)?).await?
        }
        "dev/session/isolate" => {
            let root = workspace(daemon, params)?;
            sessions::isolate(daemon, &root, parse(params)?).await?
        }
        "dev/session/land" => {
            let root = workspace(daemon, params)?;
            sessions::land(daemon, &root, parse(params)?).await?
        }
        "dev/session/tell" => messages::tell(daemon, parse(params)?).await?,
        "dev/session/messages" => messages::messages(&*workspace(daemon, params)?, parse(params)?)?,
        "dev/session/release" => {
            let root = workspace(daemon, params)?;
            messages::release(daemon, &root, parse(params)?).await?
        }
        "dev/session/drop" => messages::drop(&*workspace(daemon, params)?, parse(params)?)?,
        "dev/session/takeDraft" => {
            messages::take_draft(&*workspace(daemon, params)?, parse(params)?)?
        }
        "dev/sessions/all" => messages::all(daemon),
        "dev/rules" => {
            let root = workspace(daemon, params)?;
            json!({ "root": root.path, "rules": daemon.rules.of(&root.path) })
        }
        "dev/rules/remove" => {
            let root = workspace(daemon, params)?;
            let RuleId { id } = parse(params)?;
            if !daemon.rules.remove(&root.path, id) {
                return Err(RpcError::new(format!("this workspace has no rule {id}")));
            }
            json!({})
        }
        "dev/rules/clear" => {
            let root = workspace(daemon, params)?;
            let Confirm { confirm } = parse(params)?;
            if !confirm {
                return Err(RpcError::new(
                    "clearing the rules makes the agents ask again: ask the user, then send confirm: true",
                ));
            }
            json!({ "removed": daemon.rules.clear(&root.path) })
        }
        "dev/review" => {
            let (tree, repo) = tree(daemon, params).await?;
            let idle = daemon.running_in(&tree.path).is_empty();
            changes::review(&tree, &repo, idle).await?
        }
        "dev/reviewFile" => {
            let (tree, repo) = tree(daemon, params).await?;
            let ReviewFile { path, fresh } = parse(params)?;
            let running = daemon.running_in(&tree.path);
            changes::review_file(daemon, &tree, &repo, running, &path, fresh).await?
        }
        "dev/approve" => {
            let (tree, repo) = tree(daemon, params).await?;
            let Approve { files, all } = parse(params)?;
            changes::approve(&tree, &repo, files, all).await?
        }
        "dev/unapprove" => {
            let (tree, repo) = tree(daemon, params).await?;
            changes::unapprove(&tree, &repo, parse(params)?).await?
        }
        "dev/saved" => {
            let (tree, repo) = tree(daemon, params).await?;
            let Saved { path, before } = parse(params)?;
            let running = daemon.running_in(&tree.path);
            changes::saved(&tree, &repo, running, &path, before.as_deref()).await?;
            json!({})
        }
        "dev/file/read" => files::read(&pr_path(daemon, params)?, parse(params)?).await?,
        "dev/file/write" => files::write(daemon, &pr_path(daemon, params)?, parse(params)?).await?,
        "dev/file/list" => files::list(&pr_path(daemon, params)?).await?,
        "dev/lsp/start" => {
            daemon
                .lsp
                .start(conn, outbox, &pr_path(daemon, params)?, parse(params)?)?
        }
        "dev/lsp/send" => daemon.lsp.send(conn, parse(params)?)?,
        "dev/lsp/stop" => daemon.lsp.stop(conn, &parse(params)?),
        "dev/workspaces" => workspaces::list(daemon).await?,
        "dev/workspace/create" => workspaces::create(daemon, outbox, parse(params)?).await?,
        "dev/workspace/satellite" => workspaces::satellite(daemon, parse(params)?)?,
        "dev/workspace/rename" => workspaces::rename(daemon, parse(params)?).await?,
        "dev/workspace/delete" => workspaces::delete(daemon, parse(params)?).await?,
        "dev/workspace/addTree" => {
            let home = home(daemon, params)?;
            if let Some(path) = params.get("path") {
                let path = path
                    .as_str()
                    .ok_or_else(|| RpcError::invalid_params("path must be a string"))?;
                return Ok(Some(trees::link_path(daemon, &home, path).await?));
            }
            let mut target = params.clone();
            let mut from = None;
            if let Some(fields) = target.as_object_mut() {
                fields.remove("workspace");
                from = fields.remove("from").filter(|from| !from.is_null());
            }
            let from = from.as_ref().map(parse).transpose()?;
            trees::add(daemon, outbox, &home, parse(&target)?, from).await?
        }
        "dev/tree/head" => trees::head(parse(params)?).await?,
        "dev/tree/follow" => bases::follow(daemon, parse(params)?)?,
        "dev/tree/rebase" => bases::rebase(daemon, parse(params)?).await?,
        // `agent`: the ssh agent the daemon's git reaches its remotes with, which an editor
        // opened over ssh has none of.
        "dev/host" => {
            json!({ "id": daemon.peers.id, "agent": std::env::var("SSH_AUTH_SOCK").ok() })
        }
        "dev/version" => version::report(),
        "dev/shell/open" => shell::open(outbox, &parse(params)?)?,
        "dev/shell/input" => shell::input(parse(params)?)?,
        "dev/shell/close" => shell::close(params["workspace"].as_str().unwrap_or_default()),
        "dev/workspace/removeTree" => trees::remove(daemon, parse(params)?).await?,
        "dev/workspace/refresh" => trees::refresh(daemon, &home(daemon, params)?).await?,
        "dev/pr/checkout" => trees::checkout(daemon, outbox, parse(params)?).await?,
        "dev/pr/release" => {
            let released = trees::release(daemon, parse(params)?).await?;
            poll::contexts_changed(daemon);
            released
        }
        "dev/prs" => {
            let Threads { refresh } = parse(params)?;
            poll::prs(daemon, conn, outbox, refresh).await?
        }
        "dev/contexts" => contexts::contexts(daemon).await?,
        "dev/context/open" => contexts::open(daemon, outbox, parse(params)?).await?,
        "dev/context/remove" => {
            let Remove { force } = parse(params)?;
            contexts::remove(daemon, &root_path(params)?, force).await?
        }
        "dev/context/sweep" => contexts::sweep(daemon).await?,
        "dev/context/createPr" => {
            contexts::create_pr(daemon, &root_path(params)?, parse(params)?).await?
        }
        "dev/pr/review" => {
            let root = pr_path(daemon, params)?;
            pr::review(&root, &pr_repo(&root).await?).await?
        }
        "dev/pr/baseFile" => {
            let root = pr_path(daemon, params)?;
            let ReviewFile { path, .. } = parse(params)?;
            pr::base_file(&pr_repo(&root).await?, &path).await?
        }
        "dev/pr/reviewFile" => {
            let root = pr_path(daemon, params)?;
            let ReviewFile { path, fresh } = parse(params)?;
            pr::review_file(&root, &pr_repo(&root).await?, &path, fresh).await?
        }
        "dev/pr/approve" => {
            let root = pr_path(daemon, params)?;
            let PrApprove { files, all } = parse(params)?;
            let paths = files.as_ref().map(|files| {
                files
                    .iter()
                    .map(|file| file.path().to_owned())
                    .collect::<Vec<String>>()
            });
            let repo = pr_repo(&root).await?;
            let approved = pr::approve(&repo, files, all).await?;
            tick_soon(root, repo, paths);
            approved
        }
        "dev/pr/unapprove" => {
            let root = pr_path(daemon, params)?;
            let repo = pr_repo(&root).await?;
            let unapprove: changes::Unapprove = parse(params)?;
            let paths = unapprove.files()?.into_iter().map(str::to_owned).collect();
            let unapproved = pr::unapprove(&repo, unapprove).await?;
            tick_soon(root, repo, Some(paths));
            unapproved
        }
        "dev/pr/viewed" => {
            let root = github_pr_path(daemon, params).await?;
            pr::sync(&root, &pr_repo(&root).await?, None, true).await?
        }
        "dev/pr/threads" => {
            let Threads { refresh } = parse(params)?;
            comments::threads(&github_pr_path(daemon, params).await?, refresh).await?
        }
        "dev/pr/pending" => comments::pending(&daemon.stored(&pr_path(daemon, params)?))?,
        "dev/pr/comment" => {
            let root = github_pr_path(daemon, params).await?;
            comments::comment(&root, &daemon.stored(&root), parse(params)?).await?
        }
        "dev/pr/reply" => {
            let root = github_pr_path(daemon, params).await?;
            let Reply { thread, body } = parse(params)?;
            comments::reply(&root, &daemon.stored(&root), thread, body).await?
        }
        "dev/pr/edit" => {
            let EditComment { id, body } = parse(params)?;
            let body = body.ok_or_else(|| RpcError::invalid_params("body is missing"))?;
            comments::edit(&daemon.stored(&pr_path(daemon, params)?), &id, body)?
        }
        "dev/pr/discard" => {
            let EditComment { id, .. } = parse(params)?;
            comments::discard(&daemon.stored(&pr_path(daemon, params)?), &id)?
        }
        "dev/pr/body" => {
            let Body { body } = parse(params)?;
            comments::body(&daemon.stored(&pr_path(daemon, params)?), body)?
        }
        "dev/pr/submit" => {
            let root = github_pr_path(daemon, params).await?;
            let Submit { event, confirm } = parse(params)?;
            comments::submit(&root, &daemon.stored(&root), event, confirm).await?
        }
        "dev/pr/send" => {
            let root = github_pr_path(daemon, params).await?;
            let SendComment { id, confirm } = parse(params)?;
            comments::send(&root, &daemon.stored(&root), &id, confirm).await?
        }
        "dev/pr/ready" => {
            let Ready {
                ready,
                confirm,
                number,
                repo,
            } = parse(params)?;
            let root = github_pr_path(daemon, params).await?;
            contexts::ready(daemon, &root, (number, repo), ready, confirm).await?
        }
        "dev/pr/checks" => {
            contexts::checks::checks(&github_pr_path(daemon, params).await?, parse(params)?).await?
        }
        "dev/pr/merge" => {
            let root = github_pr_path(daemon, params).await?;
            let merged = contexts::checks::merge(&root, parse(params)?).await?;
            // What the merge leaves behind is tidied up at once.
            poll::merged(daemon, &root, params["repo"].as_str()).await;
            poll::learn(daemon).await;
            poll::contexts_changed(daemon);
            merged
        }
        // A link an editor here cannot open: one over ssh has no screen. Told to what
        // follows this daemon from the address `from` the user's ssh session comes
        // from, which opens it there; `opened` is how many were told.
        "dev/open" => {
            let url = params["url"].as_str().unwrap_or_default();
            if !mirror::link(url) {
                return Err(RpcError::invalid_params("give an http or https url"));
            }
            let from = params["from"].as_str().and_then(|from| from.parse().ok());
            let there = daemon.remote.conns_from(from);
            let opened = daemon.tell_watchers_among(&there, "dev/open", json!({ "url": url }));
            json!({ "opened": opened })
        }
        "dev/pr/resign" => {
            let root = github_pr_path(daemon, params).await?;
            let done = contexts::resign::resign(daemon, &root, parse(params)?).await?;
            poll::contexts_changed(daemon);
            done
        }
        "dev/stack/restack" => {
            let root = github_pr_path(daemon, params).await?;
            let done = contexts::resign::restack(daemon, &root, parse(params)?).await?;
            poll::learn(daemon).await;
            poll::contexts_changed(daemon);
            done
        }
        "dev/pr/stack" => {
            contexts::checks::stack(&github_pr_path(daemon, params).await?, parse(params)?).await?
        }
        "dev/pr/describe" => {
            contexts::checks::describe(&github_pr_path(daemon, params).await?, parse(params)?)
                .await?
        }
        "dev/pr/close" => {
            let root = github_pr_path(daemon, params).await?;
            let closed = contexts::checks::close(&root, parse(params)?).await?;
            poll::learn(daemon).await;
            poll::contexts_changed(daemon);
            closed
        }
        "dev/pr/say" => {
            contexts::checks::say(&github_pr_path(daemon, params).await?, parse(params)?).await?
        }
        "dev/pr/rerequest" => {
            contexts::checks::rerequest(&github_pr_path(daemon, params).await?, parse(params)?)
                .await?
        }
        "dev/pr/rerun" => {
            contexts::checks::rerun(&github_pr_path(daemon, params).await?, parse(params)?).await?
        }
        "dev/pr/sync" => {
            contexts::checks::sync(
                daemon,
                &github_pr_path(daemon, params).await?,
                parse(params)?,
            )
            .await?
        }
        "dev/pr/approveRuns" => {
            contexts::checks::approve_runs(&github_pr_path(daemon, params).await?, parse(params)?)
                .await?
        }
        "dev/pr/checkLog" => {
            contexts::checks::log(&github_pr_path(daemon, params).await?, parse(params)?).await?
        }
        "dev/pr/resolve" => {
            let Resolve {
                thread,
                resolved,
                confirm,
            } = parse(params)?;
            let root = github_pr_path(daemon, params).await?;
            comments::resolve(&root, &thread, resolved, confirm).await?
        }
        "dev/plugins" => {
            let Threads { refresh } = parse(params)?;
            daemon.plugins.list(conn, outbox, refresh).await
        }
        "dev/plugin/connect" => {
            let PluginHarness {
                plugin,
                harness,
                confirm,
                force,
            } = parse(params)?;
            daemon
                .plugins
                .connect(&plugin, &harness, confirm, force)
                .await?
        }
        "dev/plugin/decline" => {
            let PluginHarness {
                plugin, harness, ..
            } = parse(params)?;
            daemon.plugins.decline(&plugin, &harness)?
        }
        "dev/plugin/forget" => {
            let PluginHarness {
                plugin, harness, ..
            } = parse(params)?;
            daemon.plugins.forget(&plugin, &harness)?
        }
        "dev/mirror/sessions" => mirror::sessions(daemon),
        "dev/mirror/kept" => mirror::kept(daemon),
        "dev/mirror/tail" => mirror::tail(daemon, parse(params)?).await?,
        "dev/mirror/supersede" => {
            let root = workspace(daemon, params)?;
            let (conversation, by, seq) = mirror::fenced(&root, &parse(params)?)?;
            // The main session stays open: only what it is at is cancelled.
            if !sessions::superseded(&root, &conversation, &by, seq) {
                cancel(&conversation)?;
            }
            json!({})
        }
        "dev/peers" => daemon.peers.list(),
        "dev/peers/reload" => daemon.peers.reload(daemon),
        "dev/remote/status" => {
            let include_secret = !daemon.remote.is_remote_conn(conn);
            daemon.remote.status(include_secret)
        }
        "dev/remote/reload" => daemon.remote.reload(daemon).await?,
        "dev/remote/rotateToken" => {
            if daemon.remote.is_remote_conn(conn) {
                return Err(RpcError::new(
                    "token rotation is only permitted from the local host",
                ));
            }
            daemon.remote.rotate_token()?
        }
        "dev/remote/testNotify" => daemon.remote.test_notify().await?,
        "dev/shutdown" => json!({}),
        // Refused while agents are at work, which it would stop, unless `force`.
        "dev/restart" => {
            let busy: Vec<String> = daemon
                .roots()
                .iter()
                .filter(|root| root.busy())
                .map(|root| root.path.display().to_string())
                .collect();
            if !busy.is_empty() && params["force"] != Value::Bool(true) {
                return Err(RpcError::new(format!(
                    "agents are at work in {}: a restart stops them (force it to restart anyway)",
                    busy.join(", ")
                )));
            }
            json!({})
        }
        _ => return Err(RpcError::method_not_found(method)),
    };
    Ok(Some(result))
}
