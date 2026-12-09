//! Outbound notifications (Discord webhook, Telegram Bot API, or generic JSON webhook)
//! for permission prompts, held cross-session messages, and unattended turn completions.
//!
//! Sent with `curl`, so that `dev-daemon` needs no TLS client of its own.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct NotifyConfig {
    #[serde(default)]
    pub discord_webhook: Option<String>,
    #[serde(default)]
    pub telegram_bot_token: Option<String>,
    #[serde(default)]
    pub telegram_chat_id: Option<String>,
    #[serde(default)]
    pub webhook_url: Option<String>,
    /// Minimum turn duration (seconds) to notify on normal completion when unattended.
    #[serde(default = "default_min_turn_secs")]
    pub min_turn_secs: u64,
    /// Grace delay (seconds) before notifying on a permission prompt while a local editor is open.
    #[serde(default = "default_permission_grace_secs")]
    pub permission_grace_secs: u64,
    /// Notify on turn completion even when a local editor is subscribed.
    #[serde(default)]
    pub always_notify: bool,
}

fn default_min_turn_secs() -> u64 {
    20
}

fn default_permission_grace_secs() -> u64 {
    15
}

impl NotifyConfig {
    pub fn has_discord(&self) -> bool {
        self.discord_webhook
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn has_telegram(&self) -> bool {
        self.telegram_bot_token
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .telegram_chat_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn has_webhook(&self) -> bool {
        self.webhook_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn is_enabled(&self) -> bool {
        self.has_discord() || self.has_telegram() || self.has_webhook()
    }

    pub fn summary(&self) -> Value {
        json!({
            "enabled": self.is_enabled(),
            "discord": self.has_discord(),
            "telegram": self.has_telegram(),
            "webhook": self.has_webhook(),
            "min_turn_secs": self.min_turn_secs,
            "permission_grace_secs": self.permission_grace_secs,
            "always_notify": self.always_notify,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Alert {
    pub event: &'static str,
    pub workspace: String,
    pub root: String,
    pub session: String,
    pub agent: Option<String>,
    pub headline: String,
    pub detail: Option<String>,
    pub deep_link: Option<String>,
}

impl Alert {
    pub fn format_text(&self) -> String {
        let icon = match self.event {
            "permission" => "🔒",
            "held" => "⏸",
            "turn_error" => "⚠️",
            "turn_ended" => "✅",
            _ => "📡",
        };
        let who = match &self.agent {
            Some(a) if !a.is_empty() => format!("{} / {} ({a})", self.workspace, self.session),
            _ => format!("{} / {}", self.workspace, self.session),
        };
        let mut msg = format!("{icon} [{who}] {}", self.headline);
        if let Some(detail) = &self.detail
            && !detail.trim().is_empty()
        {
            msg.push('\n');
            msg.push_str(detail.trim());
        }
        if let Some(link) = &self.deep_link {
            msg.push('\n');
            msg.push_str(link);
        }
        msg
    }

    pub fn to_json(&self) -> Value {
        json!({
            "event": self.event,
            "workspace": self.workspace,
            "root": self.root,
            "session": self.session,
            "agent": self.agent,
            "headline": self.headline,
            "detail": self.detail,
            "url": self.deep_link,
            "text": self.format_text(),
        })
    }
}

pub fn workspace_label(root: &Path, workspace_name: Option<&str>) -> String {
    if let Some(name) = workspace_name
        && !name.is_empty()
    {
        return name.to_owned();
    }
    root.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace")
        .to_owned()
}

pub fn deep_link(base_url: Option<&str>, root: &Path, session: &str) -> Option<String> {
    let base = base_url?.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    Some(format!(
        "{base}/#root={}&session={}",
        percent_encode(&root.to_string_lossy()),
        percent_encode(session)
    ))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Sends `alert` to all configured channels, returning per-channel errors if any.
pub async fn send(cfg: &NotifyConfig, alert: &Alert) -> Vec<String> {
    let mut errors = Vec::new();
    let text = alert.format_text();

    if let Some(url) = cfg
        .discord_webhook
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let body = json!({ "content": truncate_chars(&text, 1950) });
        if let Err(e) = post_json(url, &body).await {
            tracing::warn!("discord notification failed: {e}");
            errors.push(format!("discord: {e}"));
        }
    }

    if let (Some(token), Some(chat_id)) = (
        cfg.telegram_bot_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        cfg.telegram_chat_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        let url = format!("https://api.telegram.org/bot{token}/sendMessage");
        let body = json!({
            "chat_id": chat_id,
            "text": truncate_chars(&text, 4000),
            "disable_web_page_preview": true,
        });
        if let Err(e) = post_json(&url, &body).await {
            tracing::warn!("telegram notification failed: {e}");
            errors.push(format!("telegram: {e}"));
        }
    }

    if let Some(url) = cfg
        .webhook_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let body = alert.to_json();
        if let Err(e) = post_json(url, &body).await {
            tracing::warn!("webhook notification failed: {e}");
            errors.push(format!("webhook: {e}"));
        }
    }

    errors
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// POSTs through `curl`, which reads its whole command from stdin: a webhook
/// URL or a bot token on its command line would show in `ps`.
async fn post_json(url: &str, payload: &Value) -> Result<(), String> {
    let body = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    let config = format!(
        "url = {}\nheader = \"Content-Type: application/json\"\ndata-binary = {}\n",
        curl_quoted(url),
        curl_quoted(&body),
    );
    let mut child = Command::new("curl")
        .args(["-fsS", "--max-time", "10", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run curl: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config.as_bytes()).await;
    }
    let output = tokio::time::timeout(Duration::from_secs(12), child.wait_with_output())
        .await
        .map_err(|_| "curl timed out".to_owned())?
        .map_err(|e| e.to_string())?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(stderr.trim().to_owned());
    }
    Ok(())
}

/// `value` as a quoted parameter of a curl config file.
fn curl_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
