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
use crate::session;
use crate::sessions;
use crate::snapshot::Repo;
use crate::state::{Daemon, Outbox, Outgoing, Root};
use crate::store;
use crate::turn;
use crate::wire::{self, RpcError};

/// Accepts connections until `dev/shutdown`.
pub async fn serve(daemon: Arc<Daemon>, listener: UnixListener) {
    static CONNECTIONS: AtomicU64 = AtomicU64::new(0);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let conn = CONNECTIONS.fetch_add(1, Ordering::Relaxed);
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
        let (Some(id), Some(method)) = (message.get("id"), message.get("method")) else {
            continue;
        };
        let id = id.clone();
        let method = method.as_str().unwrap_or_default().to_owned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        tokio::spawn(request(
            daemon.clone(),
            outbox.clone(),
            conn,
            id,
            method,
            params,
        ));
    }
    daemon.disconnect(conn);
}

#[derive(Deserialize)]
struct RootParams {
    root: String,
}

#[derive(Deserialize)]
struct SessionParams {
    /// The session of the root's context: `main` when absent.
    session: Option<String>,
}

#[derive(Deserialize)]
struct PermissionReply {
    id: Value,
    option_id: Option<String>,
}

#[derive(Deserialize)]
struct Unqueue {
    id: Value,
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

/// The root of the params and the session they name, `main` by default.
fn conversation(
    daemon: &Daemon,
    params: &Value,
) -> Result<(Arc<Root>, Arc<Conversation>), RpcError> {
    let root = daemon.root(&root_path(params)?);
    let SessionParams { session } = parse(params)?;
    let conversation = root.session(session.as_deref())?;
    Ok((root, conversation))
}

/// The root's git work tree, for the change sets and their review which need one.
async fn repo(root: &Root) -> Result<Repo, RpcError> {
    Repo::open(&root.path)
        .await
        .map_err(|error| RpcError::new(format!("change sets are unavailable: {error:#}")))
}

async fn pr_repo(root: &Path) -> Result<Repo, RpcError> {
    Repo::open(root)
        .await
        .map_err(|error| RpcError::new(format!("the PR review is unavailable: {error:#}")))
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
    let result = handle(&daemon, &outbox, conn, &id, &method, &params).await;
    let message = match result {
        Ok(None) => return,
        Ok(Some(result)) => wire::response(&id, result),
        Err(error) => {
            tracing::info!(conn, method, "error: {}", error.message);
            wire::error_response(&id, &error)
        }
    };
    let _ = outbox.send(Outgoing::Message(message));
    if method == "dev/shutdown" {
        let (done, flushed) = oneshot::channel();
        let _ = outbox.send(Outgoing::Flush(done));
        let _ = flushed.await;
        daemon.shutdown.notify_one();
    }
}

/// Returns `Ok(None)` when the handler already queued its own response.
async fn handle(
    daemon: &Daemon,
    outbox: &Outbox,
    conn: u64,
    id: &Value,
    method: &str,
    params: &Value,
) -> Result<Option<Value>, RpcError> {
    let result = match method {
        "dev/agents" => daemon.registry.to_json(),
        "dev/roots" => daemon.summary(),
        "dev/top" => daemon.top().await,
        "dev/watch" => {
            daemon.watch(conn, outbox, id);
            return Ok(None);
        }
        "dev/subscribe" => {
            let (root, conversation) = conversation(daemon, params)?;
            changes::count(&root).await;
            root.subscribe(&conversation, conn, outbox, id);
            daemon.github.subscribed();
            return Ok(None);
        }
        "dev/send" => {
            let (root, conversation) = conversation(daemon, params)?;
            let send = parse(params)?;
            sessions::reopen(&root, &conversation);
            conversation.subscribe_quietly(conn, outbox);
            turn::send(daemon, &root, &conversation, send).await?
        }
        "dev/cancel" => {
            let (_, root) = conversation(daemon, params)?;
            root.unqueue_all();
            root.cancel_handover.notify_waiters();
            let conn = root.state().session.as_ref().and_then(|s| s.conn.clone());
            if let Some((cx, session_id)) = conn {
                cx.send_notification(CancelNotification::new(session_id))
                    .map_err(|e| RpcError::new(e.to_string()))?;
            }
            root.cancel_permissions();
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
            session::set_config(daemon, &root, id, value).await?;
            json!({})
        }
        "dev/unqueue" => {
            let (_, root) = conversation(daemon, params)?;
            let Unqueue { id } = parse(params)?;
            let id = numeric_id(&id)
                .ok_or_else(|| RpcError::invalid_params("id must be a queued send id"))?;
            if !root.unqueue(id) {
                return Err(RpcError::new("no such queued send"));
            }
            json!({})
        }
        "dev/permissionReply" => {
            let (_, root) = conversation(daemon, params)?;
            let reply: PermissionReply = parse(params)?;
            let permission = numeric_id(&reply.id)
                .ok_or_else(|| RpcError::invalid_params("id must be a permission id"))?;
            if !root.answer_permission(permission, reply.option_id) {
                return Err(RpcError::new("no such pending permission"));
            }
            json!({})
        }
        "dev/session/list" => sessions::list(&daemon.root(&root_path(params)?)),
        "dev/session/create" => {
            let root = daemon.root(&root_path(params)?);
            sessions::create(daemon, &root, parse(params)?).await?
        }
        "dev/session/rename" => {
            sessions::rename(&daemon.root(&root_path(params)?), parse(params)?)?
        }
        "dev/session/close" => sessions::close(&daemon.root(&root_path(params)?), parse(params)?)?,
        "dev/session/open" => sessions::open(&daemon.root(&root_path(params)?), parse(params)?)?,
        "dev/session/delete" => {
            let root = daemon.root(&root_path(params)?);
            sessions::delete(daemon, &root, parse(params)?)?
        }
        "dev/review" => {
            let root = daemon.root(&root_path(params)?);
            changes::review(&root, &repo(&root).await?).await?
        }
        "dev/reviewFile" => {
            let root = daemon.root(&root_path(params)?);
            let ReviewFile { path, fresh } = parse(params)?;
            changes::review_file(daemon, &root, &repo(&root).await?, &path, fresh).await?
        }
        "dev/approve" => {
            let root = daemon.root(&root_path(params)?);
            let Approve { files, all } = parse(params)?;
            changes::approve(&root, &repo(&root).await?, files, all).await?
        }
        "dev/saved" => {
            let root = daemon.root(&root_path(params)?);
            let Saved { path, before } = parse(params)?;
            changes::saved(&root, &repo(&root).await?, &path, before.as_deref()).await?;
            json!({})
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
            let root = root_path(params)?;
            pr::review(&root, &pr_repo(&root).await?).await?
        }
        "dev/pr/reviewFile" => {
            let root = root_path(params)?;
            let ReviewFile { path, fresh } = parse(params)?;
            pr::review_file(&root, &pr_repo(&root).await?, &path, fresh).await?
        }
        "dev/pr/approve" => {
            let root = root_path(params)?;
            let PrApprove { files, all } = parse(params)?;
            pr::approve(&pr_repo(&root).await?, files, all).await?
        }
        "dev/pr/threads" => {
            let Threads { refresh } = parse(params)?;
            comments::threads(&root_path(params)?, refresh).await?
        }
        "dev/pr/pending" => comments::pending(&daemon.stored(&root_path(params)?))?,
        "dev/pr/comment" => {
            let root = root_path(params)?;
            comments::comment(&root, &daemon.stored(&root), parse(params)?).await?
        }
        "dev/pr/reply" => {
            let root = root_path(params)?;
            let Reply { thread, body } = parse(params)?;
            comments::reply(&root, &daemon.stored(&root), thread, body).await?
        }
        "dev/pr/edit" => {
            let EditComment { id, body } = parse(params)?;
            let body = body.ok_or_else(|| RpcError::invalid_params("body is missing"))?;
            comments::edit(&daemon.stored(&root_path(params)?), &id, body)?
        }
        "dev/pr/discard" => {
            let EditComment { id, .. } = parse(params)?;
            comments::discard(&daemon.stored(&root_path(params)?), &id)?
        }
        "dev/pr/body" => {
            let Body { body } = parse(params)?;
            comments::body(&daemon.stored(&root_path(params)?), body)?
        }
        "dev/pr/submit" => {
            let root = root_path(params)?;
            let Submit { event, confirm } = parse(params)?;
            comments::submit(&root, &daemon.stored(&root), event, confirm).await?
        }
        "dev/pr/resolve" => {
            let Resolve {
                thread,
                resolved,
                confirm,
            } = parse(params)?;
            comments::resolve(&root_path(params)?, &thread, resolved, confirm).await?
        }
        "dev/shutdown" => json!({}),
        _ => return Err(RpcError::method_not_found(method)),
    };
    Ok(Some(result))
}
