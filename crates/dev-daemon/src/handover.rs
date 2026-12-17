//! The conversation handed over to an agent that has not seen all of it: the
//! transcript after the `seq` it last saw, ahead of the user's next prompt to
//! that agent. A short one goes rendered as it is. Otherwise the previous agent
//! summarises it by compacting its session (run by the caller), as its summary
//! keeps what it learned from tool output, which the rendering drops; its
//! compaction summary is taken as it is when nothing happened since. Without
//! that summary, the rendering goes within the budget, else the latest stored
//! compaction summary and what follows it, else its most recent part.
//!
//! A session forked from another one without the agent's own fork gets that
//! session's transcript the same way, never by a compaction: the source goes
//! on undisturbed.

use std::collections::HashMap;

use serde_json::{Value, json};

/// The default budget in characters, ~20k tokens: a tenth of a 200k context.
const BUDGET: usize = 80_000;

/// The default size in characters under which a rendering goes as it is,
/// rather than having the previous agent compact a session that holds little.
const AS_IS: usize = 8_000;

/// Characters per token, for an estimate.
const CHARS_PER_TOKEN: usize = 4;

const LEFT_OUT: &str = "[Earlier parts of the conversation were left out.]";

/// How the conversation is handed over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum How {
    AsIs,
    /// A compaction summary of the transcript stands for what came before it.
    SummaryStored,
    /// The previous agent compacts its session for a summary.
    SummaryByCompaction,
    /// The earlier part is left out.
    Cut,
}

impl How {
    pub fn as_str(self) -> &'static str {
        match self {
            How::AsIs => "as_is",
            How::SummaryStored => "summary_stored",
            How::SummaryByCompaction => "summary_by_compaction",
            How::Cut => "cut",
        }
    }
}

pub struct Handover {
    /// The text to put ahead of the prompt.
    pub text: String,
    pub how: How,
}

impl Handover {
    pub fn tokens(&self) -> usize {
        tokens(self.text.chars().count())
    }

    /// Its size and how it is made, as the wire tells it.
    pub fn estimate(&self) -> Value {
        json!({
            "how": self.how.as_str(),
            "chars": self.text.chars().count(),
            "tokens": self.tokens(),
            "cut": self.how == How::Cut,
        })
    }

    /// `prompt` with the handover ahead of it.
    pub fn prefix(&self, prompt: &str) -> String {
        format!("{}\n\n{prompt}", self.text)
    }
}

pub fn tokens(chars: usize) -> usize {
    chars.div_ceil(CHARS_PER_TOKEN)
}

/// The budget in characters: `$DEV_HANDOVER_CHARS`, else [`BUDGET`].
pub fn budget() -> usize {
    std::env::var("DEV_HANDOVER_CHARS")
        .ok()
        .and_then(|chars| chars.parse().ok())
        .unwrap_or(BUDGET)
}

/// The size under which a rendering goes as it is: `$DEV_HANDOVER_AS_IS_CHARS`,
/// else [`AS_IS`].
pub fn as_is_chars() -> usize {
    std::env::var("DEV_HANDOVER_AS_IS_CHARS")
        .ok()
        .and_then(|chars| chars.parse().ok())
        .unwrap_or(AS_IS)
}

/// The estimate of a handover the previous agent's compaction is to make:
/// the budget bounds it; `context` is that agent's context size, which the
/// compaction reads, when known.
pub fn compaction_estimate(budget: usize, context: Option<u64>) -> Value {
    json!({
        "how": How::SummaryByCompaction.as_str(),
        "chars": budget,
        "tokens": tokens(budget),
        "cut": false,
        "context": context,
    })
}

struct Line {
    seq: u64,
    text: String,
    summary: bool,
}

/// The transcript after a `seq`, one line per prompt, reply, tool call,
/// compaction summary, error and switch.
pub struct Rendered {
    lines: Vec<Line>,
    /// The handover is to an agent that saw the transcript up to some point.
    delta: bool,
    /// The handover is to a session forked from this one.
    fork: Option<String>,
    /// The handover is to a session that takes over this one, of the peer named.
    taken: Option<String>,
    /// The handover is to a session of another host this one is moved to.
    moved: bool,
    /// The handover is to a session that goes on from this one, read back
    /// from the archives.
    revived: bool,
}

/// Renders the main agent's `log` entries after `seq`, for an agent that saw
/// the conversation up to it (`seq` 0: none of it); `None` when they hold
/// nothing but switches. Thoughts, tool output and subagents' work are left
/// out. Agents are named by `name`.
pub fn render<'a>(
    log: impl Iterator<Item = &'a Value>,
    seq: u64,
    name: impl Fn(&str) -> String,
) -> Option<Rendered> {
    let entries: Vec<&Value> = log
        .filter(|entry| entry["seq"].as_u64().is_some_and(|s| s > seq))
        .filter(|entry| entry.get("parent").is_none_or(Value::is_null))
        .collect();
    let mut calls: HashMap<&str, (&str, &str)> = HashMap::new();
    for entry in &entries {
        let (Some("tool_call" | "tool_call_update"), Some(id)) =
            (entry["kind"].as_str(), entry["id"].as_str())
        else {
            continue;
        };
        let call = calls.entry(id).or_insert(("", ""));
        if let Some(title) = entry["title"].as_str().filter(|t| !t.is_empty()) {
            call.0 = title;
        }
        if let Some(status) = entry["status"].as_str() {
            call.1 = status;
        }
    }

    let mut lines: Vec<Line> = Vec::new();
    let mut substance = false;
    let mut speaker = "Agent".to_owned();
    for entry in entries {
        let text = |key: &str| entry[key].as_str().filter(|t| !t.trim().is_empty());
        let mut summary = false;
        let line = match entry["kind"].as_str().unwrap_or_default() {
            "turn_started" => {
                if let Some(agent) = text("agent") {
                    speaker = name(agent);
                }
                let mut line = String::new();
                if let Some(stat) = text("diff_stat") {
                    line.push_str(&format!(
                        "User edited the work tree:\n{}\n",
                        stat.trim_end()
                    ));
                }
                if let Some(note) = text("note") {
                    line.push_str(&format!("User: {}", note.trim_end()));
                }
                line
            }
            "steered" => {
                let who = text("from").map_or_else(
                    || "User".to_owned(),
                    |from| format!("Message from the session {from}"),
                );
                text("note")
                    .map(|note| format!("{who}, during the turn: {}", note.trim_end()))
                    .unwrap_or_default()
            }
            "message" => text("text")
                .map(|message| format!("{speaker}: {}", message.trim()))
                .unwrap_or_default(),
            "tool_call" => {
                let id = entry["id"].as_str().unwrap_or_default();
                let (title, status) = calls.get(id).copied().unwrap_or_default();
                match status {
                    "" => format!("{speaker} called a tool: {title}"),
                    status => format!("{speaker} called a tool: {title} ({status})"),
                }
            }
            "compaction_summary" => {
                summary = true;
                text("text")
                    .map(|text| format!("Summary of the conversation before: {}", text.trim()))
                    .unwrap_or_default()
            }
            "error" => text("message")
                .map(|message| format!("Error: {}", message.trim()))
                .unwrap_or_default(),
            "note" if entry.get("switch").is_some() => {
                if let Some(to) = entry["switch"]["to"].as_str() {
                    speaker = name(to);
                }
                let text = format!("({})", text("text").unwrap_or("switched agent"));
                lines.push(Line {
                    seq: entry["seq"].as_u64().unwrap_or_default(),
                    text,
                    summary: false,
                });
                continue;
            }
            _ => continue,
        };
        if !line.is_empty() {
            substance = true;
            lines.push(Line {
                seq: entry["seq"].as_u64().unwrap_or_default(),
                text: line,
                summary,
            });
        }
    }
    substance.then_some(Rendered {
        lines,
        delta: seq > 0,
        fork: None,
        taken: None,
        moved: false,
        revived: false,
    })
}

fn size(lines: &[Line]) -> usize {
    lines.iter().map(|line| line.text.chars().count() + 1).sum()
}

impl Rendered {
    /// It goes to a new session forked from the session `from`.
    pub fn forked(mut self, from: &str) -> Self {
        self.fork = Some(from.to_owned());
        self
    }

    /// It goes to a new session that takes over the session `from` of the
    /// host `peer`, as far as it was mirrored.
    pub fn taken_over(mut self, peer: &str, from: &str) -> Self {
        self.fork = Some(from.to_owned());
        self.taken = Some(peer.to_owned());
        self
    }

    /// It goes to a new session on another host, the session `from` being
    /// moved there.
    pub fn moved(mut self, from: &str) -> Self {
        self.fork = Some(from.to_owned());
        self.moved = true;
        self
    }

    /// It goes to a new session that goes on from the conversation `from`,
    /// read back from the archives.
    pub fn revived(mut self, from: &str) -> Self {
        self.fork = Some(from.to_owned());
        self.revived = true;
        self
    }

    /// Its size in characters.
    pub fn size(&self) -> usize {
        size(&self.lines)
    }

    /// Without a summary by the previous agent: the whole of it within
    /// `budget`, else its latest stored summary and what follows if that
    /// fits, else its most recent part.
    pub fn bounded(&self, budget: usize) -> Handover {
        self.as_is(budget)
            .or_else(|| self.summary_stored(budget))
            .unwrap_or_else(|| self.cut(budget))
    }

    /// The whole of it, if it fits `budget`.
    pub fn as_is(&self, budget: usize) -> Option<Handover> {
        (size(&self.lines) <= budget).then(|| self.compose(None, &self.lines, How::AsIs))
    }

    /// Its latest compaction summary and what follows it, if that fits `budget`.
    pub fn summary_stored(&self, budget: usize) -> Option<Handover> {
        let at = self.lines.iter().rposition(|line| line.summary)?;
        let lines = &self.lines[at..];
        (size(lines) <= budget).then(|| self.compose(None, lines, How::SummaryStored))
    }

    /// The previous agent's `summary` of the conversation as it saw it up to
    /// `seq`, then what came after, the most recent part within `budget`;
    /// `how` tells whether the summary was made for it or stored.
    pub fn with_summary(
        &self,
        summary: &str,
        by: &str,
        seq: u64,
        budget: usize,
        how: How,
    ) -> Handover {
        let summary = format!(
            "Summary of the conversation so far, by {by}:\n{}",
            summary.trim()
        );
        let summary = tail(&summary, budget).to_owned();
        let rest = budget.saturating_sub(summary.chars().count() + 1);
        let after: Vec<&Line> = self.lines.iter().filter(|line| line.seq > seq).collect();
        let (kept, _) = recent(&after, rest);
        let mut text = summary;
        for line in kept {
            text.push('\n');
            text.push_str(line);
        }
        self.compose(Some(text), &[], how)
    }

    /// The most recent part within `budget`, saying the rest was left out.
    pub fn cut(&self, budget: usize) -> Handover {
        let lines: Vec<&Line> = self.lines.iter().collect();
        let (kept, cut) = recent(&lines, budget);
        let mut body = String::new();
        if cut {
            body.push_str(LEFT_OUT);
        }
        for line in kept {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line);
        }
        self.compose(Some(body), &[], if cut { How::Cut } else { How::AsIs })
    }

    fn compose(&self, body: Option<String>, lines: &[Line], how: How) -> Handover {
        let forked;
        let intro = if let (Some(from), Some(peer)) = (&self.fork, &self.taken) {
            forked = format!(
                "This conversation was taken over from the session \"{from}\" of this user on \
                 the host {peer}, which cannot be reached. Here is that conversation as far as \
                 it was copied to this host, for context: the user's prompts, the agents' \
                 replies and their tool calls, one line each and without their output. What \
                 that session changed in its files on {peer} is not on this host unless it \
                 was pushed: check the state of the files here before building on it. It is \
                 not a request by itself: the user's prompt follows it."
            );
            forked.as_str()
        } else if let (Some(from), true) = (&self.fork, self.moved) {
            forked = format!(
                "This conversation was moved to this host from the session \"{from}\" of this \
                 user on another host, where it stopped. Here is that conversation, for context: \
                 the user's prompts, the agents' replies and their tool calls, one line each and \
                 without their output. What that session changed in its files there is not on \
                 this host unless it was pushed and fetched here: check the state of the files \
                 here before building on it. It is not a request by itself: the user's prompt \
                 follows it."
            );
            forked.as_str()
        } else if let (Some(from), true) = (&self.fork, self.revived) {
            forked = format!(
                "This conversation goes on from an earlier one of this user, {from}, which \
                 ended and was read back from its archive. Here is that conversation, for \
                 context: the user's prompts, the agents' replies and their tool calls, one \
                 line each and without their output. The files, branches and directories it \
                 names may have changed or be gone since: check their state before building on \
                 it. It is not a request by itself: the user's prompt follows it."
            );
            forked.as_str()
        } else if let Some(from) = &self.fork {
            forked = format!(
                "This conversation was forked from the session \"{from}\" of this workspace, \
                 which goes on separately. Here is that conversation up to the fork, for \
                 context: the user's prompts, the agents' replies and their tool calls, one line \
                 each and without their output. It is not a request by itself: the user's \
                 prompt follows it."
            );
            forked.as_str()
        } else if self.delta {
            "Since your last turn here, the user went on in this workspace with another coding \
             agent. Here is what happened meanwhile, for context: the user's prompts, the agents' \
             replies and their tool calls, one line each and without their output. It is not a \
             request by itself: the user's prompt follows it."
        } else {
            "Before this prompt, the user worked in this workspace with another coding agent. \
             Here is that conversation, for context: the user's prompts, the agents' replies and \
             their tool calls, one line each and without their output. It is not a request by \
             itself: the user's prompt follows it."
        };
        let body = body.unwrap_or_else(|| {
            lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });
        Handover {
            text: format!("<conversation_so_far>\n{intro}\n\n{body}\n</conversation_so_far>"),
            how,
        }
    }
}

/// The most recent of `lines` within `budget` characters, in order, the oldest
/// cut to its end if alone it does not fit; and whether any was left out.
fn recent<'a>(lines: &[&'a Line], budget: usize) -> (Vec<&'a str>, bool) {
    let mut kept: Vec<&str> = Vec::new();
    let mut size = 0;
    let mut cut = false;
    for line in lines.iter().rev() {
        let length = line.text.chars().count() + 1;
        if size + length > budget {
            cut = true;
            if kept.is_empty() {
                kept.push(tail(&line.text, budget));
            }
            break;
        }
        size += length;
        kept.push(&line.text);
    }
    kept.reverse();
    (kept, cut)
}

/// The last `chars` characters of `line`.
fn tail(line: &str, chars: usize) -> &str {
    let skip = line.chars().count().saturating_sub(chars);
    line.char_indices()
        .nth(skip)
        .map_or("", |(i, _)| &line[i..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> Vec<Value> {
        vec![
            json!({ "seq": 1, "kind": "turn_started", "agent": "claude", "note": "fix it" }),
            json!({ "seq": 2, "kind": "thought", "text": "hmm" }),
            json!({ "seq": 3, "kind": "tool_call", "id": "a", "title": "Read x", "status": "pending" }),
            json!({ "seq": 4, "kind": "tool_call_update", "id": "a", "status": "completed" }),
            json!({ "seq": 5, "kind": "tool_call", "id": "b", "title": "ls", "parent": "a" }),
            json!({ "seq": 6, "kind": "message", "text": "done" }),
            json!({ "seq": 7, "kind": "turn_ended", "stop_reason": "end_turn" }),
            json!({ "seq": 8, "kind": "note", "text": "switched from Claude Code to pi",
                    "switch": { "from": "claude", "to": "pi" } }),
        ]
    }

    fn name(id: &str) -> String {
        match id {
            "claude" => "Claude Code".into(),
            other => other.into(),
        }
    }

    fn body(handover: &Handover) -> Vec<&str> {
        handover.text.lines().skip(3).collect()
    }

    #[test]
    fn renders_prompts_replies_and_calls_in_order() {
        let handover = render(log().iter(), 0, name)
            .unwrap()
            .as_is(BUDGET)
            .unwrap();
        assert_eq!(
            body(&handover),
            [
                "User: fix it",
                "Claude Code called a tool: Read x (completed)",
                "Claude Code: done",
                "(switched from Claude Code to pi)",
                "</conversation_so_far>",
            ]
        );
        assert_eq!(handover.how, How::AsIs);
    }

    #[test]
    fn switches_alone_are_nothing_to_hand_over() {
        assert!(render(log().iter(), 7, name).is_none());
    }

    #[test]
    fn over_the_budget_a_stored_summary_stands_for_what_came_before() {
        let mut log = log();
        log.insert(
            6,
            json!({ "seq": 6, "kind": "compaction_summary", "text": "Fixed x." }),
        );
        log[5]["seq"] = 5.into();
        let rendered = render(log.iter(), 0, name).unwrap();
        assert!(rendered.as_is(80).is_none());
        let handover = rendered.summary_stored(80).unwrap();
        assert_eq!(handover.how, How::SummaryStored);
        assert_eq!(
            body(&handover)[0],
            "Summary of the conversation before: Fixed x."
        );
        assert!(!handover.text.contains("fix it"));
    }

    #[test]
    fn a_compaction_summary_comes_with_what_followed() {
        let rendered = render(log().iter(), 0, name).unwrap();
        let handover = rendered.with_summary(
            "All of it.",
            "Claude Code",
            7,
            BUDGET,
            How::SummaryByCompaction,
        );
        assert_eq!(
            body(&handover),
            [
                "Summary of the conversation so far, by Claude Code:",
                "All of it.",
                "(switched from Claude Code to pi)",
                "</conversation_so_far>",
            ]
        );
    }

    #[test]
    fn a_cut_keeps_the_most_recent_part_within_the_budget() {
        let handover = render(log().iter(), 0, name).unwrap().cut(60);
        assert_eq!(handover.how, How::Cut);
        assert!(handover.text.contains(LEFT_OUT));
        assert!(!handover.text.contains("fix it"));
        assert!(handover.text.contains("(switched from Claude Code to pi)"));
    }
}
