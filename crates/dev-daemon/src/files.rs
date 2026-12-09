//! The files of a root, read and written through the daemon: how an editor on
//! another host opens the files of a workspace here (see [`crate::peers`]).
//! A file is named by its path under the root.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::changes;
use crate::snapshot::{self, Repo};
use crate::state::Daemon;
use crate::wire::RpcError;

/// Past this size a file is not sent whole to an editor.
const LARGE: u64 = 4 << 20;

/// The most files [`list`] names.
const LISTED: usize = 20_000;

#[derive(Deserialize)]
pub struct Read {
    path: String,
}

#[derive(Deserialize)]
pub struct Write {
    path: String,
    text: String,
}

/// The file `path` names under `root`.
fn under(root: &Path, path: &str) -> Result<PathBuf, RpcError> {
    let relative = Path::new(path);
    let inside = relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    if path.is_empty() || !inside {
        return Err(RpcError::invalid_params(
            "path must be a file under the root",
        ));
    }
    Ok(root.join(relative))
}

/// `dev/file/read`: the text of a file, null when there is no such file.
pub async fn read(root: &Path, params: Read) -> Result<Value, RpcError> {
    let path = under(root, &params.path)?;
    let size = match std::fs::metadata(&path) {
        Ok(found) if found.is_dir() => {
            return Err(RpcError::new(format!("{} is a directory", params.path)));
        }
        Ok(found) => found.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({ "text": null }));
        }
        Err(error) => return Err(RpcError::new(format!("{}: {error}", params.path))),
    };
    if size > LARGE {
        return Err(RpcError::new(format!(
            "{} is too large to open",
            params.path
        )));
    }
    let bytes =
        std::fs::read(&path).map_err(|error| RpcError::new(format!("{}: {error}", params.path)))?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(json!({ "text": text })),
        Err(_) => Err(RpcError::new(format!("{} is not text", params.path))),
    }
}

/// `dev/file/write`: writes a file, its folders made when missing. During a
/// turn the write is the user's, split off the agent's work as `dev/saved`
/// does for a file written by the editor itself.
pub async fn write(daemon: &Daemon, root: &Path, params: Write) -> Result<Value, RpcError> {
    let path = under(root, &params.path)?;
    let failed = |error: std::io::Error| RpcError::new(format!("{}: {error}", params.path));
    let before = std::fs::read(&path).ok();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    std::fs::write(&path, &params.text).map_err(failed)?;
    let running = daemon.running_in(root);
    if !running.is_empty()
        && let Ok(repo) = Repo::open(root).await
    {
        let before = before.and_then(|bytes| String::from_utf8(bytes).ok());
        let tree = daemon.tree(root);
        changes::saved(&tree, &repo, running, &path, before.as_deref()).await?;
    }
    Ok(json!({}))
}

/// `dev/file/list`: the files of the root, by path: those git tracks or does
/// not ignore, and outside a git tree every file but the hidden ones.
pub async fn list(root: &Path) -> Result<Value, RpcError> {
    let listed = snapshot::command(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .await;
    let mut files: Vec<String> = match listed {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => {
            let root = root.to_path_buf();
            tokio::task::spawn_blocking(move || {
                let mut files = Vec::new();
                walk(&root, Path::new(""), &mut files);
                files
            })
            .await
            .unwrap_or_default()
        }
    };
    let truncated = files.len() > LISTED;
    files.truncate(LISTED);
    files.sort_unstable();
    Ok(json!({ "files": files, "truncated": truncated }))
}

fn walk(root: &Path, dir: &Path, files: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        if files.len() > LISTED {
            return;
        }
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = dir.join(&name);
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => walk(root, &path, files),
            Ok(kind) if kind.is_file() => {
                if let Some(path) = path.to_str() {
                    files.push(path.to_owned());
                }
            }
            _ => {}
        }
    }
}
