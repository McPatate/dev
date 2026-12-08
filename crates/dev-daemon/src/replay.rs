//! The events of a root retained for replay, in `seq` order. The main agent's
//! events and its subagents' are capped apart, so a long subagent run cannot
//! push the conversation out; and each tool call of a subagent is kept as one
//! entry, its `tool_call` with the fields of its later updates folded in.

use std::collections::{HashMap, VecDeque};

use serde::Serialize;
use serde_json::Value;

/// The most events of the main agent retained.
const MAIN_LIMIT: usize = 2000;

/// The most entries of subagents retained: tool calls once folded, and chunk runs.
const SUBAGENT_LIMIT: usize = 5000;

#[derive(Default, Serialize)]
#[serde(transparent)]
pub struct Log {
    entries: VecDeque<Value>,
    #[serde(skip)]
    main: usize,
    /// The `seq` of the retained entry of each subagent tool call, by call id.
    #[serde(skip)]
    calls: HashMap<String, u64>,
}

/// What [`Log::retain`] did with an update.
pub enum Kept {
    /// It is the last entry.
    Pushed,
    /// A chunk, appended to the last entry, which took its `seq`.
    Merged,
    /// An update of a subagent tool call folded into the call's entry, which it
    /// changed: given back, as it is not an entry of its own.
    Folded(Value),
    /// Folded, changing nothing.
    Repeated,
}

/// Whether `update` is a subagent's.
fn of_subagent(update: &Value) -> bool {
    update.get("parent").is_some_and(Value::is_string)
}

fn streamed(update: &Value) -> bool {
    matches!(
        update["kind"].as_str(),
        Some("message" | "thought" | "compaction_summary")
    )
}

/// The id of the subagent tool call `update` is about, if it is about one.
fn subagent_call(update: &Value) -> Option<&str> {
    if !of_subagent(update)
        || !matches!(
            update["kind"].as_str(),
            Some("tool_call" | "tool_call_update")
        )
    {
        return None;
    }
    update["id"].as_str()
}

impl Log {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.entries.iter()
    }

    pub fn back(&self) -> Option<&Value> {
        self.entries.back()
    }

    /// The entry before the last one.
    pub fn before_last(&self) -> Option<&Value> {
        let index = self.entries.len().checked_sub(2)?;
        self.entries.get(index)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Keeps `update`, which carries its `seq` and is newer than every entry.
    /// A `message`, `thought` or `compaction_summary` chunk is appended to the
    /// last entry when that entry has the same kind, `parent` and `id`. Call
    /// [`Log::trim`] after.
    pub fn retain(&mut self, update: Value) -> Kept {
        if streamed(&update)
            && let Some(last) = self.entries.back_mut()
            && last["kind"] == update["kind"]
            && last.get("parent") == update.get("parent")
            && last.get("id") == update.get("id")
            && let (Some(Value::String(retained)), Some(text)) =
                (last.get_mut("text"), update["text"].as_str())
        {
            retained.push_str(text);
            last["seq"] = update["seq"].clone();
            return Kept::Merged;
        }
        if let Some(id) = subagent_call(&update) {
            let seq = self.calls.get(id).copied();
            if let Some(entry) = seq.and_then(|seq| self.entry_mut(seq)) {
                return fold(entry, update);
            }
            if let Some(seq) = update["seq"].as_u64() {
                self.calls.insert(id.to_owned(), seq);
            }
        }
        if !of_subagent(&update) {
            self.main += 1;
        }
        self.entries.push_back(update);
        Kept::Pushed
    }

    /// Drops the oldest entries over the caps. The main agent's go from the
    /// front, with the subagents' entries before the oldest one left: their
    /// calls are gone. The subagents' go oldest first.
    pub fn trim(&mut self) {
        while self.main > MAIN_LIMIT {
            while self.pop_front().is_some_and(|main| !main) {}
            while self.entries.front().is_some_and(of_subagent) {
                self.pop_front();
            }
        }
        while self.entries.len() - self.main > SUBAGENT_LIMIT {
            let Some(index) = self.entries.iter().position(of_subagent) else {
                break;
            };
            if let Some(entry) = self.entries.remove(index) {
                self.forget(&entry);
            }
        }
    }

    /// Pops the first entry; whether it was the main agent's.
    fn pop_front(&mut self) -> Option<bool> {
        let entry = self.entries.pop_front()?;
        self.forget(&entry);
        Some(!of_subagent(&entry))
    }

    fn forget(&mut self, entry: &Value) {
        if !of_subagent(entry) {
            self.main -= 1;
        } else if let Some(id) = subagent_call(entry)
            && self.calls.get(id) == entry["seq"].as_u64().as_ref()
        {
            self.calls.remove(id);
        }
    }

    fn entry_mut(&mut self, seq: u64) -> Option<&mut Value> {
        let index = self
            .entries
            .binary_search_by_key(&Some(seq), |entry| entry["seq"].as_u64())
            .ok()?;
        self.entries.get_mut(index)
    }
}

/// Folds `update` into `entry`, the entry of the same subagent tool call: its
/// fields replace the entry's, but for `seq` and `parent`, and a `tool_call`
/// makes the entry one. The call stays its first subagent's: Claude Code's
/// adapter has been seen to name another one on a single update.
fn fold(entry: &mut Value, update: Value) -> Kept {
    let (Some(fields), Value::Object(update_fields)) = (entry.as_object_mut(), &update) else {
        return Kept::Repeated;
    };
    let mut changed = false;
    for (key, value) in update_fields {
        let skipped = key == "seq" || key == "parent" || (key == "kind" && value != "tool_call");
        if !skipped && fields.get(key) != Some(value) {
            fields.insert(key.clone(), value.clone());
            changed = true;
        }
    }
    if changed {
        Kept::Folded(update)
    } else {
        Kept::Repeated
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn retain(log: &mut Log, seq: &mut u64, mut update: Value) -> Kept {
        *seq += 1;
        update["seq"] = (*seq).into();
        let kept = log.retain(update);
        log.trim();
        kept
    }

    fn sub_call(id: &str) -> Value {
        json!({ "kind": "tool_call", "id": id, "parent": "task", "status": "in_progress", "title": "Read" })
    }

    fn sub_update(id: &str, status: &str) -> Value {
        json!({ "kind": "tool_call_update", "id": id, "parent": "task", "status": status, "tool_name": "Read" })
    }

    #[test]
    fn a_subagent_call_is_one_entry_with_its_last_state() {
        let mut log = Log::default();
        let mut seq = 0;
        retain(
            &mut log,
            &mut seq,
            json!({ "kind": "tool_call", "id": "task", "tool_name": "Agent" }),
        );
        retain(&mut log, &mut seq, sub_call("a"));
        retain(
            &mut log,
            &mut seq,
            json!({ "kind": "message", "text": "hi" }),
        );
        assert!(matches!(
            retain(&mut log, &mut seq, sub_update("a", "in_progress")),
            Kept::Folded(_)
        ));
        assert!(matches!(
            retain(&mut log, &mut seq, sub_update("a", "in_progress")),
            Kept::Repeated
        ));
        assert!(matches!(
            retain(&mut log, &mut seq, sub_update("a", "completed")),
            Kept::Folded(_)
        ));
        // The call stays its first subagent's.
        let mut stray = sub_update("a", "completed");
        stray["parent"] = "other".into();
        assert!(matches!(retain(&mut log, &mut seq, stray), Kept::Repeated));
        // The main agent's text goes on in the same entry.
        assert!(matches!(
            retain(
                &mut log,
                &mut seq,
                json!({ "kind": "message", "text": " there" })
            ),
            Kept::Merged
        ));
        // An update first seen is an entry, which its call then completes.
        retain(&mut log, &mut seq, sub_update("b", "in_progress"));
        retain(&mut log, &mut seq, sub_call("b"));
        let entries: Vec<&Value> = log.iter().collect();
        assert_eq!(entries.len(), 4, "{entries:?}");
        assert_eq!(
            *entries[1],
            json!({
                "kind": "tool_call", "id": "a", "parent": "task", "status": "completed",
                "title": "Read", "tool_name": "Read", "seq": 2,
            })
        );
        assert_eq!(entries[2]["text"], "hi there");
        assert_eq!(entries[3]["kind"], "tool_call");
        assert_eq!(entries[3]["status"], "in_progress");
        assert_eq!(entries[3]["seq"], 9);
    }

    #[test]
    fn subagents_do_not_push_the_conversation_out() {
        let mut log = Log::default();
        let mut seq = 0;
        retain(&mut log, &mut seq, json!({ "kind": "turn_started" }));
        for n in 0..SUBAGENT_LIMIT + 10 {
            let id = format!("s{n}");
            retain(&mut log, &mut seq, sub_call(&id));
            retain(&mut log, &mut seq, sub_update(&id, "completed"));
        }
        assert_eq!(log.len(), 1 + SUBAGENT_LIMIT);
        assert_eq!(log.iter().next().unwrap()["kind"], "turn_started");
        assert_eq!(log.iter().nth(1).unwrap()["id"], "s10");
        assert!(log.iter().skip(1).all(|e| e["status"] == "completed"));
        // A call dropped is no longer folded into: its late update is an entry.
        assert!(matches!(
            retain(&mut log, &mut seq, sub_update("s0", "failed")),
            Kept::Pushed
        ));
        assert!(matches!(
            retain(&mut log, &mut seq, sub_update("s11", "failed")),
            Kept::Folded(_)
        ));
        assert_eq!(log.len(), 1 + SUBAGENT_LIMIT);

        // The main agent's cap takes the subagent entries before its oldest event with it.
        for n in 0..MAIN_LIMIT {
            retain(
                &mut log,
                &mut seq,
                json!({ "kind": "tool_call", "id": format!("m{n}") }),
            );
        }
        assert_eq!(log.len(), MAIN_LIMIT);
        assert_eq!(log.iter().next().unwrap()["id"], "m0");
        assert!(log.calls.is_empty());
        assert_eq!((log.main, log.len()), (MAIN_LIMIT, MAIN_LIMIT));
    }
}
