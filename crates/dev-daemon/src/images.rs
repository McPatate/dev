use std::io::Read;
use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema::{
    ContentBlock, EmbeddedResourceResource, ImageContent, SessionUpdate, ToolCallContent,
    ToolCallStatus,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{conversation::Conversation, store};
use dev_socket::valid_image_id;

fn mime(bytes: &[u8]) -> Result<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok("image/png")
    } else if bytes.starts_with(&[255, 216, 255]) {
        Ok("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Ok("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Ok("image/webp")
    } else {
        anyhow::bail!("Unsupported image format")
    }
}

fn image_data(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::Image(image) => Some(&image.data),
        ContentBlock::Resource(resource) => match &resource.resource {
            EmbeddedResourceResource::BlobResourceContents(blob)
                if blob.mime_type.as_deref()?.starts_with("image/") =>
            {
                Some(&blob.blob)
            }
            _ => None,
        },
        _ => None,
    }
}

const LIMIT: usize = 12 << 20;

// Only explicit tool results can reference local files. Never resolve a path
// from assistant prose, a tool title or a browser-supplied filename.
fn local_image(update: &SessionUpdate) -> Option<&Path> {
    let output = match update {
        SessionUpdate::ToolCall(call) if call.status == ToolCallStatus::Completed => {
            if call.name.as_deref() == Some("view_image") {
                let path = Path::new(call.raw_input.as_ref()?["path"].as_str()?);
                return call
                    .locations
                    .iter()
                    .any(|l| l.path == path)
                    .then_some(path);
            }
            call.raw_output.as_ref()?
        }
        SessionUpdate::ToolCallUpdate(u) if u.fields.status == Some(ToolCallStatus::Completed) => {
            u.fields.raw_output.as_ref()?
        }
        _ => return None,
    };
    output.get("revisedPrompt")?;
    Some(Path::new(output["savedPath"].as_str()?))
}

fn read_local(path: &Path, dirs: &[PathBuf]) -> Result<Vec<u8>> {
    let path = path.canonicalize()?;
    ensure!(
        dirs.iter()
            .any(|d| d.canonicalize().is_ok_and(|base| path.starts_with(base)))
    );
    let meta = path.metadata()?;
    ensure!(meta.is_file() && meta.len() <= LIMIT as u64);
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

// Keep binary data out of the replay log and the WebSocket update stream.
pub async fn capture(root: &Conversation, update: &SessionUpdate, cwd: &Path) {
    let content = match update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            if let Some(data) = image_data(&chunk.content) {
                encoded(root, data).await;
            }
            return;
        }
        SessionUpdate::ToolCall(call) => call.content.as_slice(),
        SessionUpdate::ToolCallUpdate(update) => {
            update.fields.content.as_deref().unwrap_or_default()
        }
        _ => return,
    };
    let mut found = false;
    for part in content {
        if let ToolCallContent::Content(item) = part
            && let Some(data) = image_data(&item.content)
        {
            found = true;
            encoded(root, data).await;
        }
    }
    if !found && let Some(path) = local_image(update) {
        let path = cwd.join(path);
        let mut dirs = root.layout().trees;
        dirs.extend([
            root.path.clone(),
            cwd.to_owned(),
            std::env::temp_dir(),
            PathBuf::from("/tmp"),
        ]);
        if let Some(home) = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|d| d.join(".codex")))
        {
            dirs.push(home.join("generated_images"));
        }
        save(root, move || read_local(&path, &dirs)).await;
    }
}

async fn encoded(root: &Conversation, data: &str) {
    if data.len() > LIMIT * 4 / 3 {
        root.push(json!({"kind":"note","text":"Image exceeds 12 MiB"}));
        return;
    }
    let data = data.to_owned();
    save(root, move || Ok(STANDARD.decode(data)?)).await;
}

async fn save(root: &Conversation, read: impl FnOnce() -> Result<Vec<u8>> + Send + 'static) {
    let dir = root.archive.join("artifacts");
    let result =
        tokio::task::spawn_blocking(move || -> Result<String> { store_image(&dir, &read()?) })
            .await;
    match result {
        Ok(Ok(id)) => root.push(json!({"kind":"image","image":id})),
        _ => root.push(json!({"kind":"note","text":"Could not display this image"})),
    }
}

/// Attach supplied bytes to an earlier Markdown image. The label is never a file to open.
pub async fn publish(root: &Conversation, params: &Value) -> Result<Value> {
    let seq = params["message_seq"]
        .as_u64()
        .context("missing message sequence")?;
    let label = params["label"].as_str().context("missing image label")?;
    ensure!(
        label.starts_with('/') && label.len() <= 4096,
        "invalid image label"
    );
    let data = params["data"].as_str().context("missing image")?;
    ensure!(data.len() <= LIMIT * 4 / 3, "Image exceeds 12 MiB");
    let dir = root.archive.join("artifacts");
    let data = data.to_owned();
    let id =
        tokio::task::spawn_blocking(move || store_image(&dir, &STANDARD.decode(data)?)).await??;
    root.push(json!({"kind":"image_link","image":id,"label":label,"message_seq":seq}));
    Ok(json!({"id":id}))
}

fn store_image(dir: &Path, bytes: &[u8]) -> Result<String> {
    ensure!(bytes.len() <= LIMIT);
    mime(bytes)?;
    let id = dev_socket::ws::new_token()?;
    store::write_private(&dir.join(&id), bytes)?;
    Ok(id)
}

pub async fn transfer(root: &Conversation, params: &Value, upload: bool) -> Result<Value> {
    let dir = root.archive.join("images");
    if upload {
        let data = params["data"].as_str().context("missing image")?;
        ensure!(data.len() <= 4 * 1024 * 1024, "Image exceeds 3 MiB");
        let data = data.to_owned();
        tokio::task::spawn_blocking(move || {
            let id = store_image(&dir, &STANDARD.decode(data)?)?;
            Ok(json!({ "id": id }))
        })
        .await?
    } else {
        let id = params["id"]
            .as_str()
            .filter(|s| valid_image_id(s))
            .context("invalid image id")?;
        let path = if params["artifact"] == true {
            root.archive.join("artifacts").join(id)
        } else {
            dir.join(id)
        };
        tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(path)?;
            Ok(json!({ "mime": mime(&bytes)?, "data": STANDARD.encode(bytes) }))
        })
        .await?
    }
}

// Only expand references from this user's note, never handovers or messages from other sessions.
pub async fn blocks(
    root: &Conversation,
    mut prompt: String,
    note: &str,
) -> Result<Vec<ContentBlock>> {
    if !note.contains("[dev-image:") {
        return Ok(vec![ContentBlock::from(prompt)]);
    }
    let ids: Vec<_> = note
        .lines()
        .filter_map(|line| {
            line.strip_prefix("[dev-image:")?
                .strip_suffix(']')
                .filter(|s| valid_image_id(s))
                .map(str::to_owned)
        })
        .collect();
    if ids.is_empty() {
        return Ok(vec![ContentBlock::from(prompt)]);
    }
    ensure!(ids.len() <= 8, "At most eight images per turn");
    let dir = root.archive.join("images");
    let native = root.state().session.as_ref().is_some_and(|s| s.images);
    tokio::task::spawn_blocking(move || {
        let mut blocks = Vec::new();
        for id in ids {
            let path = dir.join(&id);
            let bytes = std::fs::read(&path).context("Attachment no longer available")?;
            let label = if native {
                blocks.push(ContentBlock::Image(ImageContent::new(
                    STANDARD.encode(&bytes),
                    mime(&bytes)?,
                )));
                "[Attached image]".to_owned()
            } else {
                format!("[Attached image file: {}]", path.display())
            };
            prompt = prompt.replace(&format!("[dev-image:{id}]"), &label);
        }
        blocks.insert(0, ContentBlock::from(prompt));
        Ok(blocks)
    })
    .await?
}
