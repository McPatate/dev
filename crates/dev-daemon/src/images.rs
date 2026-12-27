use std::path::PathBuf;

use agent_client_protocol::v1::schema::{ContentBlock, ImageContent};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{conversation::Conversation, state::Daemon, store};

fn directory(daemon: &Daemon, root: &Conversation) -> PathBuf {
    store::dir(daemon.sessions_dir(), &root.path)
        .join("images")
        .join(root.id())
}

fn valid(id: &str) -> bool {
    id.len() == 43
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn mime(bytes: &[u8]) -> Result<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok("image/png")
    } else if bytes.starts_with(&[255, 216, 255]) {
        Ok("image/jpeg")
    } else {
        anyhow::bail!("Expected a PNG or JPEG")
    }
}

pub async fn transfer(
    daemon: &Daemon,
    root: &Conversation,
    params: &Value,
    upload: bool,
) -> Result<Value> {
    let dir = directory(daemon, root);
    if upload {
        let data = params["data"].as_str().context("missing image")?;
        ensure!(data.len() <= 4 * 1024 * 1024, "Image exceeds 3 MiB");
        let data = data.to_owned();
        tokio::task::spawn_blocking(move || {
            let bytes = STANDARD.decode(data)?;
            mime(&bytes)?;
            let id = dev_socket::ws::new_token()?;
            store::write_private(&dir.join(&id), &bytes)?;
            Ok(json!({ "id": id }))
        })
        .await?
    } else {
        let id = params["id"]
            .as_str()
            .filter(|s| valid(s))
            .context("invalid image id")?;
        let path = dir.join(id);
        tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(path)?;
            Ok(json!({ "mime": mime(&bytes)?, "data": STANDARD.encode(bytes) }))
        })
        .await?
    }
}

// Only expand references from this user's note, never handovers or messages from other sessions.
pub async fn blocks(
    daemon: &Daemon,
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
                .filter(|s| valid(s))
                .map(str::to_owned)
        })
        .collect();
    if ids.is_empty() {
        return Ok(vec![ContentBlock::from(prompt)]);
    }
    ensure!(ids.len() <= 8, "At most eight images per turn");
    let dir = directory(daemon, root);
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
