use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use dev_socket::subagent_name;
use serde_json::{Value, json};

mod common;

use common::*;

#[test]
fn daemon_end_to_end() {
    let mut fixture = Fixture::new("daemon");
    let (dir, repo, socket) = (
        fixture.dir.clone(),
        fixture.repo.clone(),
        fixture.socket.clone(),
    );
    let mut client = Client::connect(&socket);
    let root = repo.to_str().unwrap();

    let agents = client.call("dev/agents", json!({}));
    assert_eq!(agents["default"], "custom");
    let ids: Vec<&str> = agents["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "claude", "opencode", "gemini", "copilot", "codex", "pi", "agy", "custom"
        ]
    );
    let custom = &agents["agents"][7];
    assert_eq!(custom["available"], true);

    // Turn 1: sketch mode sends the uncommitted edit.
    let (response, notifications) =
        client.turn(json!({ "root": root, "note": "be brief", "diagnostics": "main.rs:2: E0001" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    let first = updates(&notifications);
    assert_eq!(first[0]["kind"], "turn_started");
    assert_eq!(first[0]["mode"], "sketch");
    assert_eq!(first[0]["note"], "be brief");
    assert!(first[0]["diff_stat"].as_str().unwrap().contains("main.rs"));
    let prompt = echoed_prompt(&first);
    assert!(
        prompt.starts_with("The user edited the working tree"),
        "{prompt}"
    );
    assert!(prompt.contains("+    // dev: print hello"), "{prompt}");
    assert!(prompt.contains("<diagnostics>\nmain.rs:2: E0001\n</diagnostics>"));
    assert!(prompt.contains("<note>\nbe brief\n</note>"));
    let kinds: Vec<&str> = first.iter().map(|u| u["kind"].as_str().unwrap()).collect();
    for kind in [
        "thought",
        "message",
        "plan",
        "tool_call",
        "tool_call_update",
        "turn_ended",
    ] {
        assert!(kinds.contains(&kind), "missing {kind} in {kinds:?}");
    }
    assert_eq!(kinds.last(), Some(&"turn_ended"));
    let tool_call = first.iter().find(|u| u["kind"] == "tool_call").unwrap();
    assert_eq!(tool_call["id"], "call-1");
    assert_eq!(tool_call["tool_kind"], "edit");
    assert_eq!(tool_call["status"], "pending");
    assert_eq!(
        tool_call["locations"][0]["path"],
        repo.join("agent_output.txt").to_str().unwrap()
    );
    assert_eq!(tool_call["locations"][0]["line"], 1);
    let completed = first
        .iter()
        .find(|u| u["kind"] == "tool_call_update")
        .unwrap();
    assert_eq!(completed["status"], "completed");
    assert!(
        first
            .iter()
            .any(|u| u["kind"] == "message" && u["text"] == "\nPERMISSION:allow")
    );
    assert!(repo.join("agent_output.txt").exists());
    let seqs: Vec<u64> = notifications
        .iter()
        .filter(|n| n["method"] == "dev/update")
        .map(|n| n["params"]["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));

    // Nothing changed since the turn: sketch mode refuses.
    let id = client.send("dev/send", json!({ "root": root }));
    let refused = client.wait(id);
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nothing to send"),
        "{refused}"
    );

    // Turn 2: only the user's new edit, not the agent's file nor the first edit.
    std::fs::write(repo.join("lib.rs"), "// dev: add a helper\n").unwrap();
    let (response, notifications) = client.turn(json!({ "root": root }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let prompt = echoed_prompt(&updates(&notifications));
    assert!(prompt.contains("+// dev: add a helper"), "{prompt}");
    assert!(!prompt.contains("agent_output.txt"), "{prompt}");
    assert!(!prompt.contains("print hello"), "{prompt}");
    assert!(!prompt.contains("<note>"));

    // A different agent on the same root is refused: it takes a switch.
    let id = client.send(
        "dev/send",
        json!({ "root": root, "agent": "opencode", "raw": true, "note": "x" }),
    );
    assert!(
        client.wait(id)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("dev/switch")
    );

    // Replay from a second connection.
    let mut second = Client::connect(&socket);
    let subscribed = second.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(
        subscribed["session"],
        json!({
            "agent": "custom", "state": "idle", "turns": 2, "subagents": [], "review": 2, "review_files": 2,
            "usage": { "used": 2000, "size": 200_000, "cost": { "amount": 0.5, "currency": "USD" } },
        })
    );
    assert_eq!(subscribed["permissions"], json!([]));
    let events = subscribed["events"].as_array().unwrap();
    assert_eq!(
        events.iter().filter(|e| e["kind"] == "turn_ended").count(),
        2
    );
    assert_eq!(events[0]["kind"], "turn_started");

    // Raw mode, observed live by the subscriber.
    let (response, _) = client.turn(json!({ "root": root, "raw": true, "note": "just say hi" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let mut live = Vec::new();
    while !live.iter().any(|u: &Value| u["kind"] == "turn_ended") {
        let message = second.read();
        if message["method"] == "dev/update" {
            live.push(message["params"]["update"].clone());
        }
    }
    assert_eq!(
        live[0],
        json!({ "kind": "turn_started", "mode": "raw", "note": "just say hi", "agent": "custom", "turn": 3 })
    );
    assert_eq!(echoed_prompt(&live), "just say hi");

    // Reset forgets everything but what waits for review.
    assert_eq!(client.call("dev/reset", json!({ "root": root })), json!({}));
    let subscribed = second.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(
        subscribed["session"],
        json!({ "review": 2, "review_files": 2 })
    );
    assert_eq!(subscribed["events"], json!([]));

    assert_eq!(client.call("dev/shutdown", json!({})), json!({}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while fixture.daemon.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "daemon did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!socket.exists());
    assert!(dir.join("daemon.log").exists());
}

fn error_message(response: &Value) -> &str {
    response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error: {response}"))
}

#[test]
fn sends_queue_behind_a_running_turn() {
    let fixture = Fixture::new("queue");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let permission = client.permission();
    let second = client.send("dev/send", json!({ "root": root, "note": "second" }));
    let queued = client.find(|m| m["params"]["update"]["kind"] == "queued")["params"].clone();
    let (seq, queued) = (queued["seq"].clone(), queued["update"].clone());
    let id = queued["id"].clone();
    assert!(id.is_u64(), "{queued}");
    assert_eq!(
        queued,
        json!({ "kind": "queued", "id": id, "mode": "sketch", "note": "second" })
    );

    let mut watcher = fixture.client();
    let subscribed = watcher.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(subscribed["session"]["state"], "working");
    assert!(subscribed["events"].as_array().unwrap().contains(&json!({
        "kind": "queued", "id": id, "mode": "sketch", "note": "second", "seq": seq,
    })));

    client.allow(&permission);
    let response = client.response(first);
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    let started = client.update(|u| u["kind"] == "turn_started" && u["note"] == "second");
    assert_eq!(started["queue_id"], id);
    assert_eq!(started["mode"], "sketch");
    // The first turn's baseline already holds the main.rs edit: the diff was taken at start.
    assert!(started.get("diff_stat").is_none(), "{started}");
    let permission = client.permission();
    client.allow(&permission);
    let response = client.response(second);
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");

    let first_started = client.position(|m| m["params"]["update"]["note"] == "first");
    assert!(
        client.seen[first_started]["params"]["update"]
            .get("queue_id")
            .is_none()
    );
    let first_ended = client.position(|m| m["params"]["update"]["kind"] == "turn_ended");
    let second_started = client.position(|m| m["params"]["update"]["queue_id"] == id);
    let first_response = client.position(|m| m["id"] == first);
    let second_response = client.position(|m| m["id"] == second);
    assert!(first_ended < second_started);
    assert!(first_response < second_response);
    assert_eq!(client.started_notes(), [json!("first"), json!("second")]);
    let prompt = echoed_prompt(&updates(&client.seen[second_started..]));
    assert_eq!(prompt, "second");

    let live: Vec<u64> = client
        .seen
        .iter()
        .filter(|m| m["method"] == "dev/update" && m["params"]["update"]["kind"] == "message")
        .map(|m| m["params"]["seq"].as_u64().unwrap())
        .collect();
    let subscribed = fixture
        .client()
        .call("dev/subscribe", json!({ "root": root }));
    assert_eq!(subscribed["session"]["state"], "idle");
    let events = subscribed["events"].as_array().unwrap();
    for pair in events.windows(2) {
        let merged = ["message", "thought"].map(Value::from);
        assert!(
            !(pair[0]["kind"] == pair[1]["kind"] && merged.contains(&pair[0]["kind"])),
            "unmerged chunks {pair:?}"
        );
    }
    let messages: Vec<&Value> = events.iter().filter(|e| e["kind"] == "message").collect();
    assert_eq!(messages[0]["text"], "ECHO:first\nworking on it");
    let retained: Vec<u64> = messages
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert!(retained.iter().all(|seq| live.contains(seq)));
    let chunk_after = |seq: u64| live.iter().any(|&s| s == seq + 1);
    assert!(
        !chunk_after(retained[0]),
        "merged entry must carry its last chunk's seq: {retained:?} {live:?}"
    );
}

#[test]
fn raw_sends_steer_a_running_turn() {
    let fixture = Fixture::new("steer");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "first" }),
    );
    let permission = client.permission();
    // Without `steer`, it waits for the turn's end.
    let after = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "after it" }),
    );
    let waiting = client.update(|u| u["kind"] == "queued");
    assert_eq!(waiting["note"], "after it");
    // Either response may come first.
    let unqueue = client.send("dev/unqueue", json!({ "root": root, "id": waiting["id"] }));
    assert_eq!(client.response(unqueue)["result"], json!({}));
    assert!(client.response(after)["error"].is_object());
    let steer = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "also this" }),
    );
    assert_eq!(client.response(steer)["result"], json!({ "steered": true }));
    let steered = client.update(|u| u["kind"] == "steered");
    assert_eq!(steered["note"], "also this");
    client.update(|u| u["kind"] == "message" && u["text"] == "\nSTEERED:also this");
    let steered_at = client.position(|m| m["params"]["update"]["kind"] == "steered");
    let echoed_at = client.position(|m| m["params"]["update"]["text"] == "\nSTEERED:also this");
    assert!(steered_at < echoed_at);

    let command = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "/usage" }),
    );
    let queued = client.update(|u| u["kind"] == "queued" && u["note"] == "/usage");
    // Either response may come first.
    let unqueue = client.send("dev/unqueue", json!({ "root": root, "id": queued["id"] }));
    assert_eq!(client.response(unqueue)["result"], json!({}));
    assert!(client.response(command)["error"].is_object());

    // The agent says no turn runs: the prompt falls back to the queue.
    let idle = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "[idle] later" }),
    );
    let queued = client.update(|u| u["kind"] == "queued" && u["note"] == "[idle] later");
    assert_eq!(queued["mode"], "raw");
    // What waits in the queue does not keep a raw send from steering.
    let past = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "past it" }),
    );
    assert_eq!(client.response(past)["result"], json!({ "steered": true }));
    client.update(|u| u["kind"] == "steered" && u["note"] == "past it");

    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    let ended = client.position(|m| m["params"]["update"]["kind"] == "turn_ended");
    assert!(echoed_at < ended);
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(idle)["result"]["stop_reason"], "end_turn");
    assert_eq!(
        client.started_notes(),
        [json!("first"), json!("[idle] later")]
    );

    let subscribed = fixture
        .client()
        .call("dev/subscribe", json!({ "root": root }));
    let events = subscribed["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "steered" && e["note"] == "also this")
    );
}

#[test]
fn nothing_is_steered_into_a_slash_command() {
    let fixture = Fixture::with_agent("steercommand", " --slow-compact");
    let root = fixture.root();
    let mut client = fixture.client();

    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "/compact" }),
    );
    client.update(|u| u["kind"] == "turn_started");
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "after it" }),
    );
    let queued = client.update(|u| u["kind"] == "queued" && u["note"] == "after it");
    assert_eq!(queued["mode"], "raw");
    assert!(updates(&client.seen).iter().all(|u| u["kind"] != "steered"));
}

#[test]
fn raw_sends_queue_when_the_agent_cannot_steer() {
    let fixture = Fixture::without_steering("nosteer");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let permission = client.permission();
    let second = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "second" }),
    );
    let queued = client.update(|u| u["kind"] == "queued");
    assert_eq!(queued["note"], "second");
    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    let started = client.update(|u| u["kind"] == "turn_started" && u["note"] == "second");
    assert_eq!(started["queue_id"], queued["id"]);
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(second)["result"]["stop_reason"], "end_turn");
    assert!(updates(&client.seen).iter().all(|u| u["kind"] != "steered"));
}

#[test]
fn the_prompts_that_wait_behind_each_other_go_as_one() {
    let fixture = Fixture::new("merge");
    let root = fixture.root();
    let mut client = fixture.client();
    let raw =
        |note: &str, id: &str| json!({ "root": root, "raw": true, "note": note, "client_id": id });

    let first = client.send("dev/send", raw("first", "c-1"));
    let permission = client.permission();
    let second = client.send("dev/send", raw("second", "c-2"));
    let waits = client.update(|u| u["kind"] == "queued" && u["note"] == "second")["id"].clone();
    let third = client.send("dev/send", raw("third", "c-3"));
    let along = client.update(|u| u["kind"] == "queued" && u["note"] == "third")["id"].clone();
    // The edits of the work tree are a prompt of their own.
    let fourth = client.send("dev/send", json!({ "root": root, "note": "fourth" }));
    let apart = client.update(|u| u["kind"] == "queued" && u["note"] == "fourth")["id"].clone();

    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    let started = client.update(|u| u["kind"] == "turn_started" && u["queue_id"] == waits);
    assert_eq!(started["note"], "second\n\nthird");
    assert_eq!(started["client_id"], "c-2");
    assert_eq!(
        started["merged"],
        json!([{ "queue_id": along, "client_id": "c-3" }])
    );
    assert_eq!(client.response(third)["result"], json!({ "merged": true }));
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(second)["result"]["stop_reason"], "end_turn");
    let at = client.position(|m| m["params"]["update"]["queue_id"] == waits);
    assert_eq!(
        echoed_prompt(&updates(&client.seen[at..])),
        "second\n\nthird"
    );
    let started = client.update(|u| u["kind"] == "turn_started" && u["queue_id"] == apart);
    assert!(started.get("merged").is_none(), "{started}");
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(fourth)["result"]["stop_reason"], "end_turn");
    assert!(
        updates(&client.seen)
            .iter()
            .all(|u| u["kind"] != "unqueued")
    );
}

#[test]
fn unqueue_removes_a_waiting_send() {
    let fixture = Fixture::without_steering("unqueue");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let permission = client.permission();
    let second = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "second" }),
    );
    let removed = client.update(|u| u["kind"] == "queued")["id"].clone();
    let third = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "third" }),
    );
    let kept = client.update(|u| u["kind"] == "queued" && u["note"] == "third")["id"].clone();
    assert_ne!(removed, kept);

    let unqueue = client.send("dev/unqueue", json!({ "root": root, "id": removed }));
    assert_eq!(client.response(unqueue)["result"], json!({}));
    assert_eq!(
        error_message(&client.response(second)),
        "removed from the queue"
    );
    assert_eq!(
        client.update(|u| u["kind"] == "unqueued"),
        json!({ "kind": "unqueued", "id": removed })
    );
    let again = client.send("dev/unqueue", json!({ "root": root, "id": removed }));
    assert_eq!(
        error_message(&client.response(again)),
        "no such queued send"
    );

    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    let started = client.update(|u| u["kind"] == "turn_started" && u["note"] == "third");
    assert_eq!(started["queue_id"], kept);
    let late = client.send("dev/unqueue", json!({ "root": root, "id": kept }));
    assert_eq!(error_message(&client.response(late)), "no such queued send");
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(third)["result"]["stop_reason"], "end_turn");
    assert_eq!(client.started_notes(), [json!("first"), json!("third")]);
}

#[test]
fn unqueue_claims_a_group_or_nothing_before_the_turn_ends() {
    let fixture = Fixture::without_steering("unqueue-group");
    let root = fixture.root();
    let mut client = fixture.client();
    let raw = |note| json!({"root": root, "raw": true, "note": note});
    let first = client.send("dev/send", raw("first"));
    let permission = client.permission();
    let mut pending = Vec::new();
    for note in ["a", "b", "/help"] {
        let request = client.send("dev/send", raw(note));
        let id = client.update(|u| u["kind"] == "queued" && u["note"] == note)["id"].clone();
        pending.push((request, id));
    }
    let (a, b, cmd) = (&pending[0].1, &pending[1].1, &pending[2].1);
    for ids in [json!([]), json!([a, a]), json!([b, a]), json!([a, b, cmd])] {
        let res = client.call_raw("dev/unqueue", json!({"root":root,"ids":ids}));
        assert_eq!(error_message(&res), "no such queued send");
    }
    let group = client.send("dev/unqueue", json!({"root":root,"ids":[a,b]}));
    assert_eq!(client.response(group)["result"], json!({}));
    let command = client.send("dev/unqueue", json!({"root":root,"id":cmd}));
    assert_eq!(client.response(command)["result"], json!({}));
    for (request, _) in pending {
        assert_eq!(
            error_message(&client.response(request)),
            "removed from the queue"
        );
    }
    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    assert_eq!(client.started_notes(), [json!("first")]);
}

#[test]
fn reset_drops_waiting_sends() {
    let fixture = Fixture::without_steering("reset");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    client.permission();
    let second = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "second" }),
    );
    let id = client.update(|u| u["kind"] == "queued")["id"].clone();

    let reset = client.send("dev/reset", json!({ "root": root }));
    assert_eq!(client.response(reset)["result"], json!({}));
    assert_eq!(
        error_message(&client.response(second)),
        "the session was reset"
    );
    assert_eq!(
        client.update(|u| u["kind"] == "unqueued"),
        json!({ "kind": "unqueued", "id": id })
    );
    client.response(first);

    let third = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "third" }),
    );
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(third)["result"]["stop_reason"], "end_turn");
    assert_eq!(client.started_notes(), [json!("first"), json!("third")]);
    let started = client.update(|u| u["kind"] == "turn_started" && u["note"] == "third");
    assert!(started.get("queue_id").is_none(), "{started}");
}

#[test]
fn roots_lists_active_roots() {
    let fixture = Fixture::without_steering("roots");
    let root = fixture.root();
    let mut client = fixture.client();
    let mut watcher = fixture.client();
    assert_eq!(watcher.call("dev/roots", json!({})), json!({ "roots": [] }));

    let placeholder = fixture.dir.join("placeholder");
    watcher.call("dev/subscribe", json!({ "root": placeholder }));
    assert_eq!(watcher.call("dev/roots", json!({})), json!({ "roots": [] }));

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let permission = client.permission();
    let second = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "second" }),
    );
    client.update(|u| u["kind"] == "queued");
    // When the permission that waits was asked, and when the turn before ended, are times.
    let timeless = |mut roots: Value| {
        for root in roots["roots"].as_array_mut().unwrap() {
            for key in ["asked", "ended"] {
                root.as_object_mut().unwrap().remove(key);
            }
        }
        roots
    };
    assert_eq!(
        timeless(watcher.call("dev/roots", json!({}))),
        json!({ "roots": [
            {
                "root": root, "agent": "custom", "state": "working", "turns": 0, "queued": 1,
                "subagents": [], "review": 0, "review_files": 0, "tree": root,
            },
        ] })
    );

    client.allow(&permission);
    client.response(first);
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(second)["result"]["stop_reason"], "end_turn");
    let idle = json!({ "roots": [
        {
            "root": root, "agent": "custom", "state": "idle", "turns": 2, "queued": 0,
            "subagents": [], "review": 1, "review_files": 1, "tree": root,
            "review_additions": 1, "review_deletions": 0,
            // Nobody said the user saw its last turn.
            "unread": true,
        },
    ] });
    assert_eq!(timeless(watcher.call("dev/roots", json!({}))), idle);

    let mut late = fixture.client();
    assert_eq!(timeless(late.call("dev/watch", json!({}))), idle);
    let third = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "third" }),
    );
    let working = loop {
        let message = late.read();
        if message["method"] == "dev/roots" {
            break message["params"]["roots"][0].clone();
        }
    };
    assert_eq!(working["state"], "working");
    let permission = client.permission();
    client.allow(&permission);
    client.response(third);
    loop {
        let message = late.read();
        if message["method"] == "dev/roots" && message["params"]["roots"][0]["turns"] == 3 {
            assert_eq!(message["params"]["roots"][0]["state"], "idle");
            break;
        }
    }
}

#[test]
fn turn_survives_its_client_disconnecting() {
    let fixture = Fixture::new("disconnect");
    let root = fixture.root();

    let mut client = fixture.client();
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    client.permission();
    drop(client);

    let mut client = fixture.client();
    let subscribed = client.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(subscribed["session"]["state"], "working", "{subscribed}");
    let permissions = subscribed["permissions"].as_array().unwrap();
    assert_eq!(permissions.len(), 1, "{subscribed}");
    client.allow(&permissions[0]);
    let ended = client.update(|u| u["kind"] == "turn_ended");
    assert_eq!(ended["stop_reason"], "end_turn");

    let (response, _) = client.turn(json!({ "root": root, "raw": true, "note": "again" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    assert_eq!(
        std::fs::read_to_string(fixture.repo.join("agent_output.txt")).unwrap(),
        "written by the agent on turn 2\n"
    );
    let subscribed = client.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(subscribed["session"]["turns"], 2);
    assert_eq!(subscribed["session"]["state"], "idle");
}

/// The fake agent's thought: the session it runs in and how it got it.
fn thought(updates: &[Value]) -> String {
    updates
        .iter()
        .find(|u| u["kind"] == "thought")
        .and_then(|u| u["text"].as_str())
        .expect("no thought")
        .to_owned()
}

fn subscribe(fixture: &Fixture) -> Value {
    fixture
        .client()
        .call("dev/subscribe", json!({ "root": fixture.root() }))
}

fn max_seq(events: &Value) -> u64 {
    events
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .max()
        .unwrap()
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn conversation_survives_a_restart() {
    let mut fixture = Fixture::with_agent("survive", " --resume");
    let root = fixture.root().to_owned();
    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "first" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let session = thought(&updates(&notifications));
    assert!(session.ends_with(" (new)"), "{session}");
    let session = session.trim_end_matches(" (new)").to_owned();
    let before = subscribe(&fixture);

    let sessions = fixture.dir.join("sessions");
    let stored: Vec<PathBuf> = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(stored.len(), 1);
    assert_eq!(mode(&sessions), 0o700);
    assert_eq!(mode(&stored[0]), 0o700);
    assert_eq!(mode(&stored[0].join("meta.json")), 0o600);
    assert_eq!(mode(&stored[0].join("transcript.jsonl")), 0o600);

    fixture.restart(false);
    let after = subscribe(&fixture);
    assert_eq!(
        after["session"],
        json!({
            "agent": "custom", "state": "idle", "turns": 1, "subagents": [],
            "usage": before["session"]["usage"], "review": 1, "review_files": 1
        })
    );
    assert_eq!(after["events"], before["events"]);
    assert_eq!(
        fixture.client().call("dev/roots", json!({}))["roots"][0]["turns"],
        1
    );

    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "second" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    assert_eq!(
        thought(&updates(&notifications)),
        format!("{session} (resumed)")
    );
    assert!(updates(&notifications).iter().all(|u| u["kind"] != "error"));
    let first_seq = notifications
        .iter()
        .find_map(|n| n["params"]["seq"].as_u64())
        .unwrap();
    assert_eq!(first_seq, max_seq(&after["events"]) + 1);
    assert_eq!(subscribe(&fixture)["session"]["turns"], 2);

    fixture.client().call("dev/reset", json!({ "root": root }));
    assert!(!stored[0].join("transcript.jsonl").exists());
    fixture.restart(false);
    let reset = subscribe(&fixture);
    assert_eq!(reset["session"], json!({ "review": 1, "review_files": 1 }));
    assert_eq!(reset["events"], json!([]));
    let (_, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "third" }));
    let updates = updates(&notifications);
    assert!(thought(&updates).ends_with(" (new)"));
    assert!(updates.iter().all(|u| u["kind"] != "error"));
}

/// A daemon stopped during a turn, with a send waiting behind it.
fn stopped_mid_turn(tag: &str, kill: bool) {
    let mut fixture = Fixture::with_agent(tag, " --no-steering --resume");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    client.permission();
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "waiting" }),
    );
    client.update(|u| u["kind"] == "queued");
    fixture.restart(kill);

    let subscribed = subscribe(&fixture);
    assert_eq!(subscribed["session"]["state"], "idle", "{subscribed}");
    assert_eq!(subscribed["permissions"], json!([]));
    let events = subscribed["events"].as_array().unwrap();
    assert!(events.iter().all(|e| e["kind"] != "queued"), "{subscribed}");
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds[0], "turn_started");
    assert_eq!(kinds[kinds.len() - 2..], ["error", "turn_ended"]);
    assert_eq!(
        events[events.len() - 2]["message"],
        "dev-daemon stopped during this turn, which did not finish"
    );
    assert_eq!(events[events.len() - 1]["stop_reason"], "error");

    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "again" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    assert!(thought(&updates(&notifications)).ends_with(" (resumed)"));
    assert_eq!(
        notifications[0]["params"]["seq"],
        max_seq(&subscribed["events"]) + 1
    );
}

#[test]
fn a_killed_daemon_closes_its_turn_and_drops_waiting_sends() {
    stopped_mid_turn("killed", true);
}

#[test]
fn a_daemon_shut_down_mid_turn_closes_it() {
    stopped_mid_turn("shutdown", false);
}

#[test]
fn loaded_history_is_not_shown_twice() {
    let mut fixture = Fixture::with_agent("load", " --load");
    let root = fixture.root().to_owned();
    fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "first" }));
    fixture.restart(false);

    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "second" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let live = updates(&notifications);
    assert!(thought(&live).ends_with(" (loaded)"), "{live:?}");
    let replayed = |u: &Value| u["text"].as_str().is_some_and(|t| t.contains("REPLAYED"));
    assert!(!live.iter().any(replayed), "{live:?}");
    let events = subscribe(&fixture)["events"].clone();
    assert!(!events.as_array().unwrap().iter().any(replayed), "{events}");
    assert_eq!(
        events
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "turn_started")
            .count(),
        2
    );
}

#[test]
fn a_session_that_cannot_resume_is_replaced_with_a_notice() {
    let mut fixture = Fixture::with_agent("noresume", " --resume --fail-restore");
    let root = fixture.root().to_owned();
    let (_, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "first" }));
    let first = thought(&updates(&notifications));
    fixture.restart(false);

    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "second" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let live = updates(&notifications);
    let second = thought(&live);
    assert!(second.ends_with(" (new)"), "{second}");
    assert_ne!(first, second);
    let notice = live[0]["message"].as_str().unwrap();
    assert_eq!(live[0]["kind"], "error");
    assert!(notice.contains("could not resume"), "{notice}");
    assert!(notice.contains("no such session"), "{notice}");
    assert_eq!(live[1]["kind"], "turn_started");
    let events = subscribe(&fixture)["events"].clone();
    assert_eq!(events[0]["note"], "first");

    // The new session is the one stored: no notice after another restart.
    fixture.restart(false);
    let (_, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "third" }));
    let live = updates(&notifications);
    assert_eq!(live.iter().filter(|u| u["kind"] == "error").count(), 1);
}

#[test]
fn an_agent_failing_to_start_is_reported_readably() {
    let fixture = Fixture::with_agent("failstart", " --fail-start");
    let root = fixture.root().to_owned();
    let (response, _) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "hi" }));
    let message = error_message(&response);
    assert_eq!(
        message.lines().next(),
        Some("agent connection failed: Authentication required"),
        "{message}"
    );
    assert!(!message.contains('{'), "no JSON: {message}");
}

#[test]
fn a_conversation_whose_agent_is_gone_goes_on_with_the_default_one() {
    let mut fixture = Fixture::with_agent("gone", " --resume");
    let root = fixture.root().to_owned();
    let (response, _) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "first" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    fixture.client().call("dev/shutdown", json!({}));
    fixture.daemon.0.wait().unwrap();

    // `$DEV_AGENT_CMD` is unset and Claude Code is the only agent installed.
    let bin = fixture.dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(fake_agent(), bin.join("claude-agent-acp")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_dev-daemon"));
    command
        .env("DEV_SOCKET", &fixture.socket)
        .env("DEV_DATA_DIR", fixture.dir.join("data"))
        .env("DEV_CONFIG", fixture.socket.with_file_name("config.toml"))
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env_remove("DEV_AGENT_CMD")
        .env_remove("DEV_IDLE_STOP_SECS")
        .stdin(Stdio::null());
    fixture.daemon = Daemon(command.spawn().unwrap());

    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "second" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    let live = updates(&notifications);
    assert_eq!(
        (&live[0]["kind"], &live[0]["text"]),
        (
            &json!("note"),
            &json!("custom is no longer available: a new conversation starts with Claude Code")
        )
    );
    assert!(
        live.iter().all(|u| u["kind"] != "error"),
        "the old session id was not offered to the new agent: {live:#?}"
    );
    assert_eq!(subscribe(&fixture)["session"]["agent"], "claude");

    let (_, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "third" }));
    let notes = updates(&notifications);
    assert!(
        notes.iter().all(|u| u["kind"] != "note"),
        "one note: {notes:#?}"
    );
}

/// The `dev/review` result's files as `"<status> <path> <hunks>"`, with what was
/// skipped, and its hunk count.
fn review(client: &mut Client, root: &str) -> (Vec<String>, u64) {
    let result = client.call("dev/review", json!({ "root": root }));
    let files = result["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let mut file = format!(
                "{} {} {}",
                f["status"].as_str().unwrap(),
                f["path"].as_str().unwrap(),
                f["hunks"]
            );
            if let Some(skipped) = f["skipped"].as_str() {
                file.push_str(&format!(" {skipped}"));
            }
            file
        })
        .collect();
    (files, result["hunks"].as_u64().unwrap())
}

fn review_file(client: &mut Client, root: &str, path: &str) -> Value {
    client.call("dev/reviewFile", json!({ "root": root, "path": path }))
}

/// `dev/approve` with `params` besides the root; returns the hunks left.
fn approve(client: &mut Client, root: &str, mut params: Value) -> u64 {
    params["root"] = root.into();
    client.call("dev/approve", params)["hunks"]
        .as_u64()
        .unwrap()
}

/// The `dev/reviewFile` lines as `(start, count, origin)`.
fn attributed(file: &Value) -> Vec<(u64, u64, Value)> {
    file["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            let origin = file["origins"][l["origin"].as_u64().unwrap() as usize].clone();
            (
                l["start"].as_u64().unwrap(),
                l["count"].as_u64().unwrap(),
                origin,
            )
        })
        .collect()
}

/// The origin of what the agent changed in turn `turn` without a tool call.
fn by_agent(turn: u64) -> Value {
    json!({ "author": "agent", "agent": "Custom ($DEV_AGENT_CMD)", "turn": turn })
}

/// The origin of the edit of tool call `tool` of the main agent in turn `turn`.
fn by_tool(turn: u64, tool: &str) -> Value {
    let mut origin = by_agent(turn);
    origin["tool"] = tool.into();
    origin
}

/// The origin of the edit of tool call `tool` of the subagent of turn `turn`, as
/// the fake agent runs it.
fn by_subagent(turn: u64, tool: &str) -> Value {
    let mut origin = by_tool(turn, tool);
    let id = format!("task-{turn}");
    origin["subagent"] =
        json!({ "id": id, "name": subagent_name(&id), "task": "Explore the code" });
    origin
}

fn by_user() -> Value {
    json!({ "author": "user" })
}

fn to_strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// What the daemon must never change in the user's repo.
fn untouched(repo: &Path) -> Vec<String> {
    [
        &["rev-parse", "HEAD"][..],
        &["symbolic-ref", "HEAD"],
        &["ls-files", "--stage"],
        &["for-each-ref", "refs/heads", "refs/stash"],
    ]
    .iter()
    .map(|args| git_out(repo, args))
    .collect()
}

#[test]
fn review_shows_the_net_diff_with_who_made_it() {
    let fixture = Fixture::new("review");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let before = untouched(&repo);
    let mut client = fixture.client();

    // The first review starts the chain: the work tree as it is waits for nothing.
    assert_eq!(review(&mut client, &root), (vec![], 0));
    let note = format!(
        "{}\nmore\n[write lib.rs] a\\nb\\nc\\n\n[write tmp.txt] scratch\\n",
        "é".repeat(100)
    );
    let (response, notifications) = client.turn(json!({ "root": root, "raw": true, "note": note }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let started = updates(&notifications)
        .into_iter()
        .find(|u| u["kind"] == "turn_started")
        .unwrap();
    assert_eq!(started["turn"], 1);

    std::fs::write(repo.join("main.rs"), "fn main() {\n    hello();\n}\n").unwrap();
    let note = "second\n[write lib.rs] a\\nB\\nc\\nd\\n\n[remove tmp.txt]";
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": note }));
    let started = updates(&notifications)
        .into_iter()
        .find(|u| u["kind"] == "turn_started")
        .unwrap();
    assert_eq!(started["turn"], 2);

    // tmp.txt, made in one turn and removed in the next, is not there.
    assert_eq!(
        review(&mut client, &root),
        (
            to_strings(&["A agent_output.txt 1", "A lib.rs 1", "M main.rs 1"]),
            3
        )
    );
    let lib = review_file(&mut client, &root, "lib.rs");
    assert_eq!(
        (&lib["before"], &lib["after"]),
        (&json!(null), &json!("a\nB\nc\nd\n"))
    );
    assert_eq!(
        attributed(&lib),
        [
            (1, 1, by_agent(1)),
            (2, 1, by_agent(2)),
            (3, 1, by_agent(1)),
            (4, 1, by_agent(2)),
        ]
    );
    assert_eq!(lib["origins"].as_array().unwrap().len(), 2, "{lib}");
    let main = review_file(&mut client, &root, "main.rs");
    assert_eq!(main["before"], "fn main() {\n    // dev: print hello\n}\n");
    assert_eq!(main["after"], "fn main() {\n    hello();\n}\n");
    assert_eq!(attributed(&main), [(2, 1, by_user())]);

    // Idle, the user's edits are recorded when reviewed; lines from before the
    // chain have no origin.
    std::fs::write(repo.join("lib.rs"), "user\nB\nc\nd\n").unwrap();
    std::fs::write(
        repo.join("main.rs"),
        "fn main() {\n    hello();\n}\n// end\n",
    )
    .unwrap();
    review(&mut client, &root);
    let lib = review_file(&mut client, &root, "lib.rs");
    assert_eq!(
        attributed(&lib),
        [
            (1, 1, by_user()),
            (2, 1, by_agent(2)),
            (3, 1, by_agent(1)),
            (4, 1, by_agent(2)),
        ]
    );
    // Oldest to newest on the chain, whatever the order of the lines.
    assert_eq!(lib["origins"], json!([by_agent(1), by_agent(2), by_user()]));
    let main = review_file(&mut client, &root, "main.rs");
    assert_eq!(attributed(&main), [(2, 1, by_user()), (4, 1, by_user())]);

    let id = client.send("dev/reviewFile", json!({ "root": root, "path": "../x" }));
    assert!(error_message(&client.wait(id)).contains("relative"));
    let missing = review_file(&mut client, &root, "nowhere.txt");
    assert_eq!(
        missing,
        json!({ "before": null, "after": null, "origins": [], "lines": [] })
    );

    assert_eq!(untouched(&repo), before);
    assert_eq!(git_out(&repo, &["stash", "list"]), "");
    assert!(!fixture.dir.join("hook-ran").exists());
    for name in ["refs/dev/changes", "refs/dev/reviewed"] {
        assert_eq!(
            git_out(&repo, &["log", "-1", "--format=%an <%ae> %cn %G?", name]),
            "dev <dev@localhost> dev N\n"
        );
    }
}

#[test]
fn what_the_remote_default_branch_has_is_not_left_to_review() {
    let fixture = Fixture::new("merged-upstream");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    std::fs::write(repo.join("merged.txt"), "old\n").unwrap();
    std::fs::write(repo.join("mine.txt"), "old\n").unwrap();
    let mut client = fixture.client();
    assert_eq!(review(&mut client, &root), (vec![], 0));

    // What a pull brings: the file as the remote's default branch has it.
    std::fs::write(repo.join("merged.txt"), "merged\n").unwrap();
    std::fs::write(repo.join("mine.txt"), "new\n").unwrap();
    let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
    let commit = ["-c", "commit.gpgsign=false", "commit", "-qm", "merged"];
    git_out(&repo, &["add", "merged.txt"]);
    git_out(&repo, &[&identity[..], &commit[..]].concat());
    git_out(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    assert_eq!(
        review(&mut client, &root),
        (to_strings(&["M mine.txt 1"]), 1)
    );
    let listed = &client.call("dev/roots", json!({}))["roots"][0];
    assert_eq!(listed["review_files"], json!(1));

    // Nor is what the branch it tracks has, as after a pull made with any tool.
    git_out(&repo, &["add", "mine.txt"]);
    git_out(
        &repo,
        &[
            &identity[..],
            &["-c", "commit.gpgsign=false", "commit", "-qm", "pulled"],
        ]
        .concat(),
    );
    git_out(&repo, &["update-ref", "refs/remotes/origin/work", "HEAD"]);
    let branch = git_out(&repo, &["branch", "--show-current"]);
    let key = |field: &str| format!("branch.{}.{field}", branch.trim());
    git_out(&repo, &["config", "remote.origin.url", "/nowhere"]);
    git_out(
        &repo,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    git_out(&repo, &["config", &key("remote"), "origin"]);
    git_out(&repo, &["config", &key("merge"), "refs/heads/work"]);
    std::fs::write(repo.join("merged.txt"), "local\n").unwrap();
    assert_eq!(
        review(&mut client, &root),
        (to_strings(&["M merged.txt 1"]), 1)
    );
}

#[test]
fn approvals_leave_what_was_not_approved() {
    let mut fixture = Fixture::new("approve");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let before = untouched(&repo);
    let lines: Vec<String> = (1..=8).map(|n| format!("line {n}\n")).collect();
    std::fs::write(repo.join("notes.txt"), lines.concat()).unwrap();
    std::fs::write(repo.join("gone.txt"), "bye\n").unwrap();
    let mut client = fixture.client();
    assert_eq!(review(&mut client, &root), (vec![], 0));

    let mut edited = lines.clone();
    edited[1] = "line two\n".into();
    edited[6] = "line seven\n".into();
    std::fs::write(repo.join("notes.txt"), edited.concat()).unwrap();
    std::fs::write(repo.join("new.txt"), "new\n").unwrap();
    std::fs::remove_file(repo.join("gone.txt")).unwrap();
    assert_eq!(
        review(&mut client, &root),
        (
            to_strings(&["D gone.txt 1", "A new.txt 1", "M notes.txt 2"]),
            4
        )
    );

    let listed = &client.call("dev/roots", json!({}))["roots"][0];
    assert_eq!(
        (&listed["review"], &listed["review_files"]),
        (&json!(4), &json!(3))
    );

    // The reviewed notes with the first of the two hunks applied.
    let mut partial = lines.clone();
    partial[1] = "line two\n".into();
    let files = json!([{ "path": "notes.txt", "content": partial.concat() }]);
    let approved = client.call("dev/approve", json!({ "root": root, "files": files }));
    assert_eq!(approved, json!({ "hunks": 3, "files": 3 }));
    assert_eq!(
        review(&mut client, &root),
        (
            to_strings(&["D gone.txt 1", "A new.txt 1", "M notes.txt 1"]),
            3
        )
    );
    let notes = review_file(&mut client, &root, "notes.txt");
    assert_eq!(notes["before"], partial.concat());
    assert_eq!(attributed(&notes), [(7, 1, by_user())]);
    let files =
        json!([{ "path": "new.txt", "content": "new\n" }, { "path": "gone.txt", "content": null }]);
    assert_eq!(approve(&mut client, &root, json!({ "files": files })), 1);
    assert_eq!(client.call("dev/roots", json!({}))["roots"][0]["review"], 1);

    fixture.restart(false);
    let mut client = fixture.client();
    assert_eq!(
        review(&mut client, &root),
        (to_strings(&["M notes.txt 1"]), 1)
    );
    for params in [
        json!({ "root": root }),
        json!({ "root": root, "all": true, "files": [] }),
    ] {
        let id = client.send("dev/approve", params);
        assert!(error_message(&client.wait(id)).contains("either"));
    }
    let id = client.send(
        "dev/approve",
        json!({ "root": root, "files": [{ "path": "/etc/x", "content": "" }] }),
    );
    assert!(error_message(&client.wait(id)).contains("relative"));

    std::fs::write(repo.join("later.txt"), "later\n").unwrap();
    assert_eq!(approve(&mut client, &root, json!({ "all": true })), 0);
    assert_eq!(review(&mut client, &root), (vec![], 0));
    assert_eq!(client.call("dev/roots", json!({})), json!({ "roots": [] }));
    assert_eq!(untouched(&repo), before);
    assert!(!fixture.dir.join("hook-ran").exists());
}

#[test]
fn an_approval_is_taken_back_file_by_file_across_a_restart() {
    let mut fixture = Fixture::new("unapprove");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    std::fs::write(repo.join("a.txt"), "a1\n").unwrap();
    std::fs::write(repo.join("b.txt"), "b1\n").unwrap();
    std::fs::write(repo.join("gone.txt"), "bye\n").unwrap();
    let mut client = fixture.client();
    let unapprove = |client: &mut Client, files: Value| {
        client.call("dev/unapprove", json!({ "root": root, "files": files }))
    };
    // No chain yet: nothing was approved.
    assert_eq!(
        unapprove(&mut client, json!(["a.txt"])),
        json!({
            "hunks": 0, "files": 0, "unapproved": [],
            "unchanged": [{ "path": "a.txt", "why": "not_approved" }],
        })
    );
    assert_eq!(review(&mut client, &root), (vec![], 0));

    std::fs::write(repo.join("a.txt"), "a2\n").unwrap();
    std::fs::write(repo.join("b.txt"), "b2\n").unwrap();
    std::fs::write(repo.join("new.txt"), "new\n").unwrap();
    std::fs::remove_file(repo.join("gone.txt")).unwrap();
    assert_eq!(review(&mut client, &root).1, 4);
    assert_eq!(approve(&mut client, &root, json!({ "all": true })), 0);
    std::fs::write(repo.join("a.txt"), "a3\n").unwrap();
    let files = json!([{ "path": "a.txt", "content": "a3\n" }]);
    assert_eq!(approve(&mut client, &root, json!({ "files": files })), 0);

    fixture.restart(false);
    let mut client = fixture.client();
    let files = json!(["a.txt", "new.txt", "gone.txt", "never.txt", "a.txt"]);
    assert_eq!(
        unapprove(&mut client, files),
        json!({
            "hunks": 3, "files": 3, "unapproved": ["a.txt", "new.txt", "gone.txt"],
            "unchanged": [{ "path": "never.txt", "why": "not_approved" }],
        })
    );
    // a.txt goes back to before its last approval only.
    assert_eq!(
        review(&mut client, &root),
        (to_strings(&["M a.txt 1", "D gone.txt 1", "A new.txt 1"]), 3)
    );
    assert_eq!(review_file(&mut client, &root, "a.txt")["before"], "a2\n");
    let listed = &client.call("dev/roots", json!({}))["roots"][0];
    assert_eq!(listed["review"], 3);
    assert_eq!(listed["review_additions"], 2);
    assert_eq!(listed["review_deletions"], 2);
    let again = unapprove(&mut client, json!(["a.txt", "b.txt"]));
    assert_eq!(
        again,
        json!({
            "hunks": 4, "files": 4, "unapproved": ["b.txt"],
            "unchanged": [{ "path": "a.txt", "why": "already_back" }],
        })
    );
    assert_eq!(review_file(&mut client, &root, "b.txt")["before"], "b1\n");
    // Approving again works on from there.
    assert_eq!(approve(&mut client, &root, json!({ "all": true })), 0);
    for (files, why) in [(json!(["../x"]), "relative"), (json!([]), "")] {
        let id = client.send("dev/unapprove", json!({ "root": root, "files": files }));
        let answer = client.wait(id);
        if why.is_empty() {
            assert_eq!(answer["result"]["unapproved"], json!([]), "{answer}");
        } else {
            assert!(error_message(&answer).contains(why), "{answer}");
        }
    }
}

#[test]
fn a_subdirectory_root_reviews_its_own_files() {
    let fixture = Fixture::new("subroot");
    let repo = fixture.repo.clone();
    let sub = repo.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let root = sub.to_str().unwrap().to_owned();
    let top = fixture.root().to_owned();
    let mut client = fixture.client();
    assert_eq!(review(&mut client, &root), (vec![], 0));
    std::fs::write(sub.join("a.txt"), "a\n").unwrap();
    std::fs::write(repo.join("outside.txt"), "o\n").unwrap();
    assert_eq!(review(&mut client, &root), (to_strings(&["A a.txt 1"]), 1));
    let file = review_file(&mut client, &root, "a.txt");
    assert_eq!(attributed(&file), [(1, 1, by_user())]);
    assert_eq!(approve(&mut client, &root, json!({ "all": true })), 0);
    assert_eq!(
        review(&mut client, &top),
        (to_strings(&["A outside.txt 1"]), 1)
    );
    let files = json!([{ "path": "outside.txt", "content": "o\n" }]);
    assert_eq!(approve(&mut client, &top, json!({ "files": files })), 0);
    std::fs::write(sub.join("a.txt"), "a\nb\n").unwrap();
    assert_eq!(
        review(&mut client, &top),
        (to_strings(&["M sub/a.txt 1"]), 1)
    );
}

#[test]
fn the_review_count_follows_turns_saves_and_approvals() {
    let mut fixture = Fixture::new("count");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let mut client = fixture.client();
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));

    // The sketch's edit is the chain's starting point: only the agent's file waits.
    let (response, _) = client.turn(json!({ "root": root }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    assert_eq!(client.call("dev/roots", json!({}))["roots"][0]["review"], 1);
    assert_eq!(client.call("dev/top", json!({}))["roots"][0]["review"], 1);
    assert_eq!(subscribe(&fixture)["session"]["review"], 1);
    watcher.find(|m| m["method"] == "dev/roots" && m["params"]["roots"][0]["review"] == 1);

    let notes = repo.join("notes.txt");
    std::fs::write(&notes, "a\n").unwrap();
    let saved = json!({ "root": root, "path": notes, "before": null });
    assert_eq!(client.call("dev/saved", saved), json!({}));
    assert_eq!(client.call("dev/roots", json!({}))["roots"][0]["review"], 2);
    watcher.find(|m| m["method"] == "dev/roots" && m["params"]["roots"][0]["review"] == 2);

    let files = json!([{ "path": "notes.txt", "content": "a\n" }]);
    assert_eq!(approve(&mut client, &root, json!({ "files": files })), 1);
    assert_eq!(client.call("dev/roots", json!({}))["roots"][0]["review"], 1);

    // A new daemon counts a root as it is subscribed, with no session too.
    fixture.restart(false);
    assert_eq!(subscribe(&fixture)["session"]["review"], 1);
    fixture.client().call("dev/reset", json!({ "root": root }));
    assert_eq!(
        subscribe(&fixture)["session"],
        json!({ "review": 1, "review_files": 1 })
    );
    let mut client = fixture.client();
    assert_eq!(approve(&mut client, &root, json!({ "all": true })), 0);
    assert_eq!(
        subscribe(&fixture)["session"],
        json!({ "review": 0, "review_files": 0 })
    );
}

#[test]
fn saved_mid_turn_separates_the_user_from_the_agent() {
    let fixture = Fixture::with_agent("saved", " --draft");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let mut client = fixture.client();
    review(&mut client, &root);

    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "draft it" }),
    );
    let permission = client.permission();
    let main = repo.join("main.rs");
    let old = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, "fn main() { user(); }\n").unwrap();
    let saved = json!({ "root": root, "path": main, "before": old });
    assert_eq!(client.call("dev/saved", saved), json!({}));
    let notes = repo.join("notes.txt");
    std::fs::write(&notes, "user notes\n").unwrap();
    let saved = json!({ "root": root, "path": notes, "before": null });
    assert_eq!(client.call("dev/saved", saved), json!({}));

    // During the turn, what no segment holds yet is the running turn's.
    let (files, _) = review(&mut client, &root);
    assert_eq!(
        files,
        to_strings(&["A agent_draft.txt 1", "M main.rs 1", "A notes.txt 1"])
    );
    let draft = review_file(&mut client, &root, "agent_draft.txt");
    assert_eq!(attributed(&draft), [(1, 1, by_agent(1))]);
    // A fresh read takes the work tree as it is now, as later reads then do.
    let new = repo.join("agent_new.txt");
    std::fs::write(&new, "new\n").unwrap();
    assert_eq!(
        review_file(&mut client, &root, "agent_new.txt")["after"],
        json!(null)
    );
    let fresh = json!({ "root": root, "path": "agent_new.txt", "fresh": true });
    let file = client.call("dev/reviewFile", fresh);
    assert_eq!(attributed(&file), [(1, 1, by_agent(1))]);
    assert_eq!(review_file(&mut client, &root, "agent_new.txt"), file);
    std::fs::remove_file(&new).unwrap();

    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    assert_eq!(
        review(&mut client, &root).0,
        to_strings(&[
            "A agent_draft.txt 1",
            "A agent_output.txt 1",
            "M main.rs 1",
            "A notes.txt 1"
        ])
    );
    for (path, origin) in [
        ("agent_draft.txt", by_agent(1)),
        ("agent_output.txt", by_tool(1, "call-1")),
        ("main.rs", by_user()),
        ("notes.txt", by_user()),
    ] {
        let file = review_file(&mut client, &root, path);
        assert_eq!(attributed(&file), [(1, 1, origin)], "{path}: {file}");
    }

    // Outside a turn, a save records nothing.
    let tip = git_out(&repo, &["rev-parse", "refs/dev/changes"]);
    std::fs::write(&main, "fn main() {}\n").unwrap();
    let saved = json!({ "root": root, "path": main, "before": "fn main() { user(); }\n" });
    assert_eq!(client.call("dev/saved", saved), json!({}));
    assert_eq!(git_out(&repo, &["rev-parse", "refs/dev/changes"]), tip);
    assert!(!fixture.dir.join("hook-ran").exists());
}

/// The `Dev-Tool` of the chain's segments, oldest first.
fn recorded_tools(repo: &Path) -> Vec<String> {
    let format = "--format=%(trailers:key=Dev-Tool,valueonly,separator=)";
    git_out(repo, &["log", "--reverse", format, "refs/dev/changes"])
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Waits until the chain has a segment for tool call `tool`.
fn wait_recorded(repo: &Path, tool: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !recorded_tools(repo).iter().any(|t| t == tool) {
        assert!(Instant::now() < deadline, "{tool} was not recorded");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn edits_are_attributed_to_the_tool_call_that_made_them() {
    let mut fixture = Fixture::new("edits");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let mut client = fixture.client();
    review(&mut client, &root);

    let note = [
        "[subagent] edit things",
        "[edit shared.txt] main 1\\nbase 2\\n",
        "[edit main_only.txt] main\\n",
        "[subedit sub_only.txt] sub\\n",
        "[ask]",
        "[subedit shared.txt] main 1\\nsub 2\\nuser 3\\n",
        "[write shell.txt] shell\\n",
    ]
    .join("\n");
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": note }),
    );
    let permission = client.permission();
    client.allow(&permission);
    let ask = client.permission();
    assert_eq!(ask["title"], "Go on");
    wait_recorded(&repo, "subedit-1-3");
    assert_eq!(
        recorded_tools(&repo),
        ["edit-1-1", "edit-1-2", "subedit-1-3"]
    );

    // A save of the user while the turn runs stays theirs, a prompt steered into
    // the turn changes nothing of who made what.
    let shared = repo.join("shared.txt");
    std::fs::write(&shared, "main 1\nbase 2\nuser 3\n").unwrap();
    let saved = json!({ "root": root, "path": shared, "before": "main 1\nbase 2\n" });
    assert_eq!(client.call("dev/saved", saved), json!({}));
    let steer = json!({ "root": root, "raw": true, "steer": true, "note": "also look at this" });
    assert_eq!(client.call("dev/send", steer), json!({ "steered": true }));
    client.allow(&ask);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");

    let expected = [
        ("agent_output.txt", vec![(1, 1, by_tool(1, "call-1"))]),
        ("main_only.txt", vec![(1, 1, by_tool(1, "edit-1-2"))]),
        (
            "shared.txt",
            vec![
                (1, 1, by_tool(1, "edit-1-1")),
                (2, 1, by_subagent(1, "subedit-1-4")),
                (3, 1, by_user()),
            ],
        ),
        ("shell.txt", vec![(1, 1, by_agent(1))]),
        ("sub_only.txt", vec![(1, 1, by_subagent(1, "subedit-1-3"))]),
    ];
    let check = |client: &mut Client| {
        assert_eq!(
            review(client, &root),
            (
                to_strings(&[
                    "A agent_output.txt 1",
                    "A main_only.txt 1",
                    "A shared.txt 1",
                    "A shell.txt 1",
                    "A sub_only.txt 1",
                ]),
                5
            )
        );
        for (path, lines) in &expected {
            let file = review_file(client, &root, path);
            assert_eq!(&attributed(&file), lines, "{path}: {file}");
        }
    };
    check(&mut client);
    let shared = review_file(&mut client, &root, "shared.txt");
    assert_eq!(
        shared["origins"],
        json!([
            by_tool(1, "edit-1-1"),
            by_user(),
            by_subagent(1, "subedit-1-4")
        ])
    );

    fixture.restart(false);
    check(&mut fixture.client());
    assert!(!fixture.dir.join("hook-ran").exists());
}

#[test]
fn a_burst_of_edits_is_recorded_in_order() {
    let fixture = Fixture::new("burst");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let mut client = fixture.client();
    review(&mut client, &root);

    let edits: Vec<String> = (1..=50)
        .map(|n| format!("[edit f{n:02}.txt] edit {n}\\n"))
        .collect();
    let note = format!("burst\n{}", edits.join("\n"));
    let (response, _) = client.turn(json!({ "root": root, "raw": true, "note": note }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let mut tools: Vec<String> = (1..=50).map(|n| format!("edit-1-{n}")).collect();
    tools.push("call-1".into());
    assert_eq!(recorded_tools(&repo), tools);
    assert_eq!(
        client.call("dev/roots", json!({}))["roots"][0]["review"],
        51
    );
    assert_eq!(review(&mut client, &root).1, 51);
    for n in [1, 25, 50] {
        let file = review_file(&mut client, &root, &format!("f{n:02}.txt"));
        assert_eq!(
            attributed(&file),
            [(1, 1, by_tool(1, &format!("edit-1-{n}")))]
        );
    }

    let files = json!([{ "path": "f01.txt", "content": "edit 1\n" }]);
    assert_eq!(approve(&mut client, &root, json!({ "files": files })), 50);
    assert_eq!(review(&mut client, &root).1, 50);
    assert_eq!(approve(&mut client, &root, json!({ "all": true })), 0);
}

#[test]
fn review_skips_binary_and_large_contents() {
    let fixture = Fixture::new("blobs");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    review(&mut client, &root);
    std::fs::write(fixture.repo.join("bin.dat"), [0xff, 0xfe, 0, 1]).unwrap();
    std::fs::write(fixture.repo.join("big.txt"), "a".repeat(3 << 20)).unwrap();
    std::fs::write(fixture.repo.join("empty.txt"), "").unwrap();
    let main = std::fs::read_to_string(fixture.repo.join("main.rs")).unwrap();
    std::fs::remove_file(fixture.repo.join("main.rs")).unwrap();
    assert_eq!(
        review(&mut client, &root),
        (
            to_strings(&[
                "A big.txt 1 large",
                "A bin.dat 1 binary",
                "A empty.txt 1",
                "D main.rs 1"
            ]),
            4
        )
    );
    for (path, why) in [("bin.dat", "binary"), ("big.txt", "large")] {
        assert_eq!(
            review_file(&mut client, &root, path),
            json!({ "before": null, "after": null, "origins": [], "lines": [], "skipped": why })
        );
    }
    assert_eq!(
        review_file(&mut client, &root, "main.rs"),
        json!({ "before": main, "after": null, "origins": [], "lines": [] })
    );
    assert_eq!(
        review_file(&mut client, &root, "empty.txt"),
        json!({ "before": null, "after": "", "origins": [], "lines": [] })
    );
}

#[test]
fn review_needs_a_git_work_tree() {
    let fixture = Fixture::new("nogit");
    let plain = fixture.dir.join("plain");
    std::fs::create_dir(&plain).unwrap();
    let root = plain.to_str().unwrap();
    let mut client = fixture.client();
    for (method, params) in [
        ("dev/review", json!({ "root": root })),
        ("dev/reviewFile", json!({ "root": root, "path": "a" })),
        ("dev/approve", json!({ "root": root, "all": true })),
        (
            "dev/saved",
            json!({ "root": root, "path": plain.join("a"), "before": null }),
        ),
    ] {
        let id = client.send(method, params);
        let response = client.wait(id);
        assert!(
            error_message(&response).contains("not inside a git work tree"),
            "{method}: {response}"
        );
    }
    let (response, _) = client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    assert_eq!(client.call("dev/roots", json!({}))["roots"][0]["review"], 0);
}

#[test]
fn usage_is_kept_but_not_logged() {
    let mut fixture = Fixture::new("usage");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    let usage =
        json!({ "used": 1000, "size": 200_000, "cost": { "amount": 0.25, "currency": "USD" } });
    let live: Vec<Value> = updates(&notifications)
        .into_iter()
        .filter(|u| u["kind"] == "usage")
        .collect();
    let mut expected = usage.clone();
    expected["kind"] = "usage".into();
    assert_eq!(live, [expected]);

    let subscribed = subscribe(&fixture);
    assert_eq!(subscribed["session"]["usage"], usage);
    let events = subscribed["events"].as_array().unwrap();
    assert!(events.iter().all(|e| e["kind"] != "usage"), "{subscribed}");

    fixture.restart(false);
    let restarted = subscribe(&fixture);
    assert_eq!(
        restarted["session"]["usage"], usage,
        "kept for a session not running"
    );
    let sessions = fixture.dir.join("sessions");
    for entry in std::fs::read_dir(&sessions).unwrap() {
        let transcript = std::fs::read_to_string(entry.unwrap().path().join("transcript.jsonl"));
        let kinds: Vec<Value> = transcript
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["kind"].clone())
            .collect();
        assert!(!kinds.contains(&json!("usage")), "{kinds:?}");
    }
}

/// The live subagents `dev/roots` lists for the fixture's root, without when
/// each started.
fn listed_subagents(client: &mut Client) -> Value {
    sinceless(client.call("dev/roots", json!({}))["roots"][0]["subagents"].clone())
}

/// `subagents` without their `since`, which each must have.
fn sinceless(mut subagents: Value) -> Value {
    for subagent in subagents.as_array_mut().unwrap() {
        let since = subagent.as_object_mut().unwrap().remove("since");
        assert!(since.and_then(|s| s.as_u64()).is_some(), "{subagents:?}");
    }
    subagents
}

#[test]
fn subagents_are_tagged_and_tracked() {
    let fixture = Fixture::new("subagent");
    let root = fixture.root();
    let mut client = fixture.client();
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));

    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] go" }),
    );
    let permission = client.permission();
    let launch = client.update(|u| u["kind"] == "tool_call" && u["id"] == "task-1");
    assert_eq!(launch["tool_name"], "Agent");
    assert!(launch.get("parent").is_none(), "{launch}");
    let inner = client.update(|u| u["kind"] == "tool_call" && u["id"] == "sub-1-1");
    assert_eq!(inner["tool_name"], "Read");
    assert_eq!(inner["parent"], "task-1");
    let inner_done = client.update(|u| u["kind"] == "tool_call_update" && u["id"] == "sub-1-1");
    assert_eq!(inner_done["parent"], "task-1");
    let text = client.update(|u| u["text"] == "SUB:looking");
    assert_eq!(text["parent"], "task-1");
    let thought = client.update(|u| u["text"] == "sub thinking");
    assert_eq!(thought["parent"], "task-1");
    let main = client.update(|u| u["kind"] == "message" && u["text"] == "ECHO:[subagent] go");
    assert!(main.get("parent").is_none());

    let name = subagent_name("task-1");
    let live = json!([{ "id": "task-1", "name": name, "task": "Explore the code", "tools": 1 }]);
    assert_eq!(listed_subagents(&mut fixture.client()), live);
    assert_eq!(
        sinceless(subscribe(&fixture)["session"]["subagents"].clone()),
        live
    );
    let watched = watcher.find(|m| {
        m["method"] == "dev/roots"
            && m["params"]["roots"][0]["subagents"][0]["task"] == "Explore the code"
    });
    assert_eq!(
        watched["params"]["roots"][0]["subagents"][0]["id"],
        "task-1"
    );

    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    assert_eq!(listed_subagents(&mut fixture.client()), json!([]));
    watcher.find(|m| {
        m["method"] == "dev/roots"
            && m["params"]["roots"][0]["state"] == "idle"
            && m["params"]["roots"][0]["subagents"] == json!([])
    });

    // The main agent's text and the subagent's are kept apart.
    let events = subscribe(&fixture)["events"].clone();
    let texts: Vec<(Value, Value)> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "message")
        .map(|e| (e["text"].clone(), e["parent"].clone()))
        .collect();
    assert_eq!(
        texts,
        [
            (json!("ECHO:[subagent] go\nworking on it"), Value::Null),
            (json!("SUB:looking"), json!("task-1")),
            (json!("\nPERMISSION:allow"), Value::Null),
            (json!("SUB:done"), json!("task-1")),
            (json!("\nsubagent reported"), Value::Null),
        ]
    );
}

/// The replayed events of a subagent: `(kind, id, status)` of each.
fn subagent_events(events: &Value) -> Vec<(String, String, String)> {
    events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e.get("parent").is_some() && e["kind"] != "message" && e["kind"] != "thought")
        .map(|e| {
            let text = |key: &str| e[key].as_str().unwrap_or_default().to_owned();
            (text("kind"), text("id"), text("status"))
        })
        .collect()
}

#[test]
fn a_subagent_call_replays_as_one_tool_call_with_its_last_state() {
    let mut fixture = Fixture::with_agent("subreplay", " --resume");
    let root = fixture.root().to_owned();
    fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "[subagent] go" }));
    let events = subscribe(&fixture)["events"].clone();
    let completed = |id: &str| {
        (
            "tool_call".to_owned(),
            id.to_owned(),
            "completed".to_owned(),
        )
    };
    assert_eq!(
        subagent_events(&events),
        [completed("sub-1-1"), completed("sub-1-2")],
        "{events}"
    );
    let replayed = events.as_array().unwrap();
    let call = replayed.iter().find(|e| e["id"] == "sub-1-1").unwrap();
    assert_eq!(call["tool_name"], "Read", "{call}");
    assert_eq!(call["title"], "Read sub-1-1.rs", "{call}");
    // The main agent's updates stay as they came.
    let main_updates = |events: &[Value]| {
        events
            .iter()
            .filter(|e| e["kind"] == "tool_call_update" && e.get("parent").is_none())
            .count()
    };
    assert!(main_updates(replayed) >= 2, "{events}");

    // A restart rebuilds the same replay, and the transcript then keeps it alone.
    fixture.restart(false);
    let restored = subscribe(&fixture)["events"].clone();
    assert_eq!(restored, events);
    let transcript = std::fs::read_dir(fixture.dir.join("sessions"))
        .unwrap()
        .map(|entry| {
            std::fs::read_to_string(entry.unwrap().path().join("transcript.jsonl")).unwrap()
        })
        .collect::<String>();
    let stored: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(stored, *replayed);
    assert_eq!(subagent_events(&Value::from(stored)).len(), 2);
}

#[test]
fn a_background_subagent_lives_until_its_turn_ends() {
    let fixture = Fixture::new("background");
    let root = fixture.root();
    let mut client = fixture.client();
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[background] go" }),
    );
    let permission = client.permission();
    let launched = client.update(|u| {
        u["kind"] == "tool_call_update" && u["id"] == "task-1" && u["status"] == "completed"
    });
    assert_eq!(launched["tool_name"], "Agent");
    client.update(|u| u["kind"] == "tool_call_update" && u["id"] == "sub-1-1");
    assert_eq!(
        listed_subagents(&mut fixture.client()),
        json!([{
            "id": "task-1",
            "name": subagent_name("task-1"),
            "task": "Explore the code",
            "tools": 1,
        }])
    );
    let top = top(&mut fixture.client());
    assert_eq!(top["subagents"][0]["background"], true, "{top}");
    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    assert_eq!(listed_subagents(&mut fixture.client()), json!([]));
}

#[test]
fn a_command_left_in_the_background_is_told_until_it_exits() {
    let fixture = Fixture::new("shells");
    let root = fixture.root();
    let mut client = fixture.client();
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "go\n[bg 300]" }),
    );
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    let idle = top(&mut fixture.client());
    assert_eq!(idle["state"], "idle", "{idle}");
    let shells = idle["shells"].as_array().unwrap();
    assert_eq!(shells.len(), 1, "{idle}");
    assert_eq!(shells[0]["id"], "300");
    assert_eq!(shells[0]["command"], "sleep 300");
    assert!(shells[0]["since"].is_u64(), "{idle}");

    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "go\n[exit 300]" }),
    );
    let permission = client.permission();
    let after = top(&mut fixture.client());
    assert!(after.get("shells").is_none(), "{after}");
    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
}

#[test]
fn a_subagent_this_daemon_did_not_see_start_is_listed() {
    let fixture = Fixture::new("orphan");
    let root = fixture.root();
    let mut client = fixture.client();
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[orphan] go" }),
    );
    let permission = client.permission();
    assert_eq!(
        listed_subagents(&mut fixture.client()),
        json!([{
            "id": "ghost-1",
            "name": subagent_name("ghost-1"),
            "task": "subagent",
            "tools": 1,
        }])
    );
    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    assert_eq!(listed_subagents(&mut fixture.client()), json!([]));
}

#[test]
fn subagents_do_not_outlive_their_session() {
    let mut fixture = Fixture::with_agent("subreset", " --resume");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] go" }),
    );
    client.permission();
    client.update(|u| u["kind"] == "tool_call" && u["id"] == "sub-1-1");
    let before = listed_subagents(&mut fixture.client());
    assert_eq!(before.as_array().unwrap().len(), 1);
    fixture.restart(true);
    assert_eq!(subscribe(&fixture)["session"]["subagents"], json!([]));
    assert_eq!(listed_subagents(&mut fixture.client()), json!([]));

    let mut client = fixture.client();
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] again" }),
    );
    client.permission();
    client.update(|u| u["kind"] == "tool_call" && u["id"] == "sub-1-1");
    // The new agent process numbers its subagent call as the first did: the
    // same id, so the same name.
    let after = listed_subagents(&mut fixture.client());
    assert_eq!(after[0]["id"], before[0]["id"], "{after}");
    assert_eq!(after[0]["name"], before[0]["name"], "{after}");
    fixture.client().call("dev/reset", json!({ "root": root }));
    let mut watcher = fixture.client();
    watcher.call("dev/subscribe", json!({ "root": root }));
    let roots = watcher.call("dev/roots", json!({}));
    for entry in roots["roots"].as_array().unwrap() {
        assert_eq!(entry["subagents"], json!([]), "{roots}");
    }
}

#[test]
fn cancel_empties_the_queue() {
    let fixture = Fixture::without_steering("cancel");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let permission = client.permission();
    let mut waiting = Vec::new();
    for (note, client_id) in [("second", "c-2"), ("third", "c-3")] {
        let send = client.send(
            "dev/send",
            json!({ "root": root, "raw": true, "note": note, "client_id": client_id }),
        );
        let queued = client.update(|u| u["kind"] == "queued" && u["note"] == note);
        assert_eq!(queued["client_id"], client_id);
        waiting.push((send, queued["id"].clone(), client_id));
    }

    let cancel = client.send("dev/cancel", json!({ "root": root }));
    assert_eq!(client.response(cancel)["result"], json!({}));
    for (send, _, _) in &waiting {
        assert_eq!(
            error_message(&client.response(*send)),
            "removed from the queue"
        );
    }
    let unqueued: Vec<Value> = updates(&client.seen)
        .into_iter()
        .filter(|u| u["kind"] == "unqueued")
        .collect();
    let expected: Vec<Value> = waiting
        .iter()
        .map(|(_, id, client_id)| json!({ "kind": "unqueued", "id": id, "client_id": client_id }))
        .collect();
    assert_eq!(unqueued, expected);
    assert_eq!(listed(&mut fixture.client())["queued"], 0);

    // The fake agent ignores the cancel: its turn ends and nothing starts after it.
    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    assert_eq!(listed(&mut fixture.client())["state"], "idle");
    assert_eq!(client.started_notes(), [json!("first")]);
}

fn listed(client: &mut Client) -> Value {
    client.call("dev/roots", json!({}))["roots"][0].clone()
}

#[test]
fn client_ids_are_echoed() {
    let fixture = Fixture::new("clientid");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "first", "client_id": "c-1" }),
    );
    let permission = client.permission();
    let started = client.update(|u| u["kind"] == "turn_started");
    assert_eq!(started["client_id"], "c-1");
    let steer = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "steer", "client_id": "c-2" }),
    );
    assert_eq!(client.response(steer)["result"], json!({ "steered": true }));
    assert_eq!(
        client.update(|u| u["kind"] == "steered")["client_id"],
        "c-2"
    );

    // Sketch sends queue behind the turn.
    let queued_send = client.send(
        "dev/send",
        json!({ "root": root, "note": "later", "client_id": "c-3" }),
    );
    let queued = client.update(|u| u["kind"] == "queued" && u["note"] == "later");
    assert_eq!(queued["client_id"], "c-3");
    let removed_send = client.send(
        "dev/send",
        json!({ "root": root, "note": "never", "client_id": "c-4" }),
    );
    let removed = client.update(|u| u["kind"] == "queued" && u["note"] == "never")["id"].clone();
    fixture
        .client()
        .call("dev/unqueue", json!({ "root": root, "id": removed }));
    assert_eq!(
        client.update(|u| u["kind"] == "unqueued"),
        json!({ "kind": "unqueued", "id": removed, "client_id": "c-4" })
    );
    assert!(client.response(removed_send).get("error").is_some());

    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    let started = client.update(|u| u["kind"] == "turn_started" && u["note"] == "later");
    assert_eq!(started["client_id"], "c-3");
    assert_eq!(started["queue_id"], queued["id"]);
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(
        client.response(queued_send)["result"]["stop_reason"],
        "end_turn"
    );

    // Without a client_id, none is echoed.
    let (_, notifications) =
        client.turn(json!({ "root": root, "raw": true, "steer": true, "note": "plain" }));
    let started = updates(&notifications)
        .into_iter()
        .find(|u| u["kind"] == "turn_started")
        .unwrap();
    assert!(started.get("client_id").is_none(), "{started}");
}

#[test]
fn snapshots_keep_a_private_index_and_rebuild_a_broken_one() {
    let fixture = Fixture::new("index");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let before = untouched(&repo);
    let mut client = fixture.client();
    review(&mut client, &root);
    let index = repo.join(".git/dev/index");
    assert!(index.exists());

    std::fs::write(&index, "not an index").unwrap();
    std::fs::write(repo.join("lib.rs"), "pub fn lib() {}\n").unwrap();
    assert_eq!(review(&mut client, &root).0, to_strings(&["A lib.rs 1"]));
    assert_ne!(std::fs::read(&index).unwrap(), b"not an index");

    // An ignored file the index holds from before is dropped, as from a fresh index.
    std::fs::write(repo.join(".gitignore"), "lib.rs\n").unwrap();
    assert_eq!(
        review(&mut client, &root).0,
        to_strings(&["A .gitignore 1"])
    );

    let leftovers: Vec<_> = std::fs::read_dir(repo.join(".git"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("dev-snapshot"))
        .collect();
    assert_eq!(leftovers, Vec::<String>::new());
    assert_eq!(untouched(&repo), before);
    assert!(!fixture.dir.join("hook-ran").exists());
}

/// What the fake agent's `CONFIG:` chunk says: its model and effort, and how many options it was set.
fn agent_config(updates: &[Value]) -> String {
    updates
        .iter()
        .filter(|u| u["kind"] == "message")
        .find_map(|u| u["text"].as_str().unwrap().strip_prefix("CONFIG:"))
        .expect("no config chunk")
        .to_owned()
}

/// The fake agent's options as `dev/update` `config` lists them.
fn options(model: &str, effort: Option<&str>) -> Value {
    let mut options = vec![json!({
        "id": "model", "name": "Model", "category": "model", "value": model,
        "options": [
            { "value": "haiku", "name": "Haiku" },
            { "value": "sonnet", "name": "Sonnet", "description": "Balanced" },
            { "value": "opus", "name": "Opus" },
        ],
    })];
    if let Some(effort) = effort {
        let mut levels = vec![
            json!({ "value": "low", "name": "Low" }),
            json!({ "value": "medium", "name": "Medium" }),
            json!({ "value": "high", "name": "High" }),
        ];
        if model == "opus" {
            levels.push(json!({ "value": "max", "name": "Max" }));
        }
        options.push(json!({
            "id": "effort", "name": "Effort", "category": "thought_level", "value": effort,
            "options": levels,
        }));
    }
    options.push(json!({
        "id": "mode", "name": "Mode", "category": "mode", "value": "default",
        "options": [
            { "value": "default", "name": "Default" },
            { "value": "plan", "name": "Plan" },
        ],
    }));
    options.into()
}

fn config_updates(messages: &[Value]) -> Vec<Value> {
    updates(messages)
        .into_iter()
        .filter(|u| u["kind"] == "config")
        .map(|u| u["options"].clone())
        .collect()
}

/// The fixture's root's stored `meta.json`.
fn meta(fixture: &Fixture) -> Value {
    let mut entries = std::fs::read_dir(fixture.dir.join("sessions")).unwrap();
    let dir = entries.next().unwrap().unwrap().path();
    serde_json::from_slice(&std::fs::read(dir.join("meta.json")).unwrap()).unwrap()
}

fn set_config(client: &mut Client, root: &str, id: &str, value: &str) -> Value {
    let request = client.send(
        "dev/setConfig",
        json!({ "root": root, "id": id, "value": value }),
    );
    client.wait(request)
}

#[test]
fn config_options_are_live_and_set_from_the_editor() {
    let fixture = Fixture::with_agent("config", " --config");
    let root = fixture.root().to_owned();
    let mut watcher = fixture.client();
    watcher.call("dev/subscribe", json!({ "root": root }));
    let mut client = fixture.client();
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    let live = updates(&notifications);
    assert_eq!(agent_config(&live), "model=sonnet effort=medium sets=0");
    assert_eq!(
        config_updates(&notifications),
        [options("sonnet", Some("medium"))]
    );
    let subscribed = subscribe(&fixture);
    assert_eq!(
        subscribed["session"]["config"],
        options("sonnet", Some("medium"))
    );
    let entry = listed(&mut client);
    assert_eq!(
        (&entry["model"], &entry["effort"]),
        (&json!("Sonnet"), &json!("Medium"))
    );

    watcher.call("dev/roots", json!({}));
    watcher.notifications.clear();
    let response = set_config(&mut client, &root, "model", "opus");
    assert_eq!(response["result"], json!({}), "{response}");
    let response = set_config(&mut client, &root, "effort", "max");
    assert_eq!(response["result"], json!({}), "{response}");
    let roots = watcher.call("dev/roots", json!({}));
    assert_eq!(
        config_updates(&watcher.notifications),
        [
            options("opus", Some("medium")),
            options("opus", Some("max"))
        ]
    );
    assert_eq!(
        (&roots["roots"][0]["model"], &roots["roots"][0]["effort"]),
        (&json!("Opus"), &json!("Max"))
    );
    assert_eq!(
        meta(&fixture)["preferences"],
        json!({ "custom": { "model": "opus", "effort": "max" } })
    );

    let refused = set_config(&mut client, &root, "effort", "ultra");
    assert_eq!(
        error_message(&refused),
        "Invalid value for config option effort: ultra"
    );
    let unknown = set_config(&mut client, &root, "nope", "x");
    assert_eq!(error_message(&unknown), "Unknown config option: nope");
    assert_eq!(
        meta(&fixture)["preferences"],
        json!({ "custom": { "model": "opus", "effort": "max" } })
    );

    // The agent's own change is live, but not the user's preference.
    let (_, notifications) =
        client.turn(json!({ "root": root, "raw": true, "note": "[switch] go" }));
    assert_eq!(
        agent_config(&updates(&notifications)),
        "model=opus effort=max sets=2"
    );
    assert_eq!(
        config_updates(&notifications),
        [options("opus", Some("high"))]
    );

    // A model without effort levels drops the option, and the next one gets it back.
    watcher.call("dev/roots", json!({}));
    watcher.notifications.clear();
    for model in ["haiku", "sonnet"] {
        let response = set_config(&mut client, &root, "model", model);
        assert_eq!(response["result"], json!({}), "{response}");
        if model == "haiku" {
            assert!(listed(&mut client).get("effort").is_none());
        }
    }
    watcher.call("dev/roots", json!({}));
    assert_eq!(
        config_updates(&watcher.notifications),
        [options("haiku", None), options("sonnet", Some("medium"))]
    );
    assert_eq!(
        meta(&fixture)["preferences"],
        json!({ "custom": { "model": "sonnet", "effort": "max" } })
    );

    let subscribed = subscribe(&fixture);
    let events = subscribed["events"].as_array().unwrap();
    assert!(events.iter().all(|e| e["kind"] != "config"), "{subscribed}");
    let transcript = std::fs::read_dir(fixture.dir.join("sessions"))
        .unwrap()
        .map(|entry| {
            std::fs::read_to_string(entry.unwrap().path().join("transcript.jsonl")).unwrap()
        })
        .collect::<String>();
    assert!(!transcript.contains("\"config\""), "{transcript}");
}

#[test]
fn preferences_apply_to_new_and_resumed_sessions() {
    let mut fixture = Fixture::with_agent("prefer", " --config --resume");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    for (id, value) in [("effort", "max"), ("model", "opus")] {
        let response = set_config(&mut client, &root, id, value);
        assert_eq!(response["result"], json!({}), "{response}");
    }
    assert!(subscribe(&fixture)["session"].is_null());
    assert_eq!(
        meta(&fixture)["preferences"],
        json!({ "custom": { "model": "opus", "effort": "max" } })
    );

    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "first" }));
    let live = updates(&notifications);
    assert!(thought(&live).ends_with(" (new)"));
    assert_eq!(agent_config(&live), "model=opus effort=max sets=2");
    assert_eq!(
        config_updates(&notifications),
        [options("opus", Some("max"))]
    );

    // Before its agent runs again, the session tells its options and its
    // context as they were last known, and takes a value among those listed.
    fixture.restart(false);
    let mut client = fixture.client();
    let session = subscribe(&fixture)["session"].clone();
    assert_eq!(session["config"], options("opus", Some("max")), "{session}");
    assert!(
        session["usage"]["used"]
            .as_u64()
            .is_some_and(|used| used > 0),
        "{session}"
    );
    let response = set_config(&mut client, &root, "effort", "nope");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown value"),
        "{response}"
    );
    let response = set_config(&mut client, &root, "effort", "high");
    assert_eq!(response["result"], json!({}), "{response}");
    assert_eq!(
        subscribe(&fixture)["session"]["config"],
        options("opus", Some("high"))
    );
    set_config(&mut client, &root, "effort", "max");
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "second" }));
    let live = updates(&notifications);
    assert!(thought(&live).ends_with(" (resumed)"), "{live:?}");
    assert_eq!(agent_config(&live), "model=opus effort=max sets=2");

    client.call("dev/reset", json!({ "root": root }));
    assert_eq!(
        meta(&fixture)["preferences"],
        json!({ "custom": { "model": "opus", "effort": "max" } })
    );
    assert!(meta(&fixture).get("session_id").is_none_or(Value::is_null));
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "third" }));
    let live = updates(&notifications);
    assert!(thought(&live).ends_with(" (new)"));
    assert_eq!(agent_config(&live), "model=opus effort=max sets=2");
}

#[test]
fn a_refused_preference_is_dropped() {
    let fixture = Fixture::with_agent("refused", " --config");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    for (id, value) in [("effort", "ultra"), ("model", "opus")] {
        let response = set_config(&mut client, &root, id, value);
        assert_eq!(response["result"], json!({}), "{response}");
    }
    let (response, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    let live = updates(&notifications);
    assert_eq!(agent_config(&live), "model=opus effort=medium sets=1");
    assert!(live.iter().all(|u| u["kind"] != "error"), "{live:?}");
    assert_eq!(
        meta(&fixture)["preferences"],
        json!({ "custom": { "model": "opus" } })
    );
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The fixture's root in `dev/top`.
fn top(client: &mut Client) -> Value {
    let roots = client.call("dev/top", json!({}))["roots"].clone();
    assert_eq!(roots.as_array().unwrap().len(), 1, "{roots}");
    roots[0].clone()
}

/// Asserts that `top` has none of `keys`.
fn lacks(top: &Value, keys: &[&str]) {
    for key in keys {
        assert!(top.get(key).is_none(), "{key} in {top}");
    }
}

#[test]
fn top_shows_what_runs_now() {
    let mut fixture = Fixture::new("top");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    assert_eq!(client.call("dev/top", json!({})), json!({ "roots": [] }));

    let before = unix_now();
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] [pending] go" }),
    );
    let permission = client.permission();
    client.update(|u| u["id"] == "call-0" && u["status"] == "completed");
    let mut top = top(&mut client);
    let after = unix_now();
    for since in [&top["since"], &top["subagents"][0]["since"]] {
        assert!((before..=after).contains(&since.as_u64().unwrap()), "{top}");
    }
    // `dev/roots` and `dev/subscribe` give the subagent's start as `dev/top` does.
    let started = &top["subagents"][0]["since"];
    let roots = client.call("dev/roots", json!({}));
    assert_eq!(
        &roots["roots"][0]["subagents"][0]["since"], started,
        "{roots}"
    );
    let session = subscribe(&fixture)["session"].clone();
    assert_eq!(&session["subagents"][0]["since"], started, "{session}");
    assert!(top["pid"].as_u64().is_some(), "{top}");
    assert!(top["cpu"].as_f64().is_some(), "{top}");
    assert!(top["rss"].as_u64().unwrap() > 0, "{top}");
    assert!(top["asked"].as_u64().is_some(), "a permission waits: {top}");
    for key in ["since", "pid", "cpu", "rss", "asked"] {
        top.as_object_mut().unwrap().remove(key);
    }
    top["subagents"][0].as_object_mut().unwrap().remove("since");
    assert_eq!(
        top,
        json!({
            "root": root, "agent": "custom", "state": "working", "turns": 0, "queued": 0,
            "review": 0, "review_files": 0, "tree": root,
            // The completed call-0 came after call-1, and the subagent's call is not the main agent's.
            "activity": "Write agent_output.txt",
            "permission": true,
            "tools": 3,
            "subagents": [{
                "id": "task-1", "name": subagent_name("task-1"), "task": "Explore the code",
                "tools": 1,
                "activity": "Read sub-1-1.rs",
            }],
        })
    );

    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    let top = self::top(&mut client);
    assert!(top["pid"].as_u64().is_some(), "{top}");
    lacks(&top, &["since", "activity", "permission"]);
    assert_eq!(top["state"], "idle");
    assert_eq!(top["tools"], 3);
    assert_eq!(top["subagents"], json!([]));
    assert_eq!(top["usage"], json!({ "used": 1000, "size": 200_000 }));
    assert_eq!(top["cost"], json!({ "amount": 0.25, "currency": "USD" }));

    // Without an agent process, there is nothing to measure.
    fixture.restart(false);
    let mut client = fixture.client();
    client.call("dev/subscribe", json!({ "root": root }));
    let top = self::top(&mut client);
    assert_eq!(top["turns"], 1);
    lacks(&top, &["pid", "cpu", "rss"]);

    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] [pending] again" }),
    );
    client.permission();
    client.update(|u| u["id"] == "call-0" && u["status"] == "completed");
    assert_eq!(self::top(&mut client)["activity"], "Write agent_output.txt");
    fixture.client().call("dev/reset", json!({ "root": root }));
    client.response(send);
    let top = self::top(&mut client);
    lacks(
        &top,
        &[
            "since",
            "activity",
            "permission",
            "usage",
            "cost",
            "pid",
            "cpu",
            "rss",
        ],
    );
    assert_eq!(top["tools"], 0);
    assert_eq!(top["subagents"], json!([]));
}

/// The pid `dev/top` shows for the fixture's root's agent.
fn agent_pid(fixture: &Fixture) -> Option<u64> {
    top(&mut fixture.client())["pid"].as_u64()
}

fn alive(pid: u64) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Waits up to ten seconds for the fixture's root to have no agent process.
fn wait_for_stop(fixture: &Fixture, pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while agent_pid(fixture).is_some() || alive(pid) {
        assert!(
            Instant::now() < deadline,
            "the idle agent {pid} was not stopped"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Longer than the one second the idle fixtures stop their agents after.
const PAST_IDLE: Duration = Duration::from_millis(2500);

#[test]
fn an_idle_agent_is_stopped_and_its_session_resumed() {
    let fixture = Fixture::stopping_idle("idle", " --resume", Some("1"));
    let root = fixture.root().to_owned();
    let (_, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "first" }));
    let session = thought(&updates(&notifications))
        .strip_suffix(" (new)")
        .expect("a new session")
        .to_owned();
    let pid = agent_pid(&fixture).expect("a live agent");
    wait_for_stop(&fixture, pid);

    let top = top(&mut fixture.client());
    assert_eq!(
        (&top["agent"], &top["state"]),
        (&json!("custom"), &json!("idle"))
    );
    lacks(&top, &["pid", "cpu", "rss"]);
    let events = subscribe(&fixture)["events"].clone();
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] != "error"),
        "{events}"
    );
    let last = events.as_array().unwrap().last().unwrap();
    assert_eq!(
        (&last["kind"], &last["text"]),
        (
            &json!("note"),
            &json!(
                "Custom ($DEV_AGENT_CMD) stopped after 1 s of inactivity; the next prompt resumes it"
            )
        )
    );

    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "second" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let live = updates(&notifications);
    assert_eq!(thought(&live), format!("{session} (resumed)"));
    assert!(live.iter().all(|u| u["kind"] != "error"), "{live:?}");
}

#[test]
fn a_subscribed_root_keeps_its_agent() {
    let fixture = Fixture::stopping_idle("idle-watched", " --resume", Some("1"));
    let root = fixture.root().to_owned();
    let mut editor = fixture.client();
    editor.call("dev/subscribe", json!({ "root": root }));
    fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "first" }));
    let pid = agent_pid(&fixture).expect("a live agent");
    std::thread::sleep(PAST_IDLE);
    assert!(alive(pid) && agent_pid(&fixture) == Some(pid));
    drop(editor);
    wait_for_stop(&fixture, pid);
}

#[test]
fn a_running_turn_and_a_queued_send_keep_the_agent() {
    let fixture = Fixture::stopping_idle("idle-busy", " --resume --no-steering", Some("1"));
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let first = client.permission();
    client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "second" }),
    );
    client.update(|u| u["kind"] == "queued");
    let pid = agent_pid(&fixture).expect("a live agent");
    // The sends go on without the connection that made them.
    drop(client);
    std::thread::sleep(PAST_IDLE);
    assert!(alive(pid) && agent_pid(&fixture) == Some(pid));

    let mut other = fixture.client();
    let id = first["id"].as_u64().unwrap();
    for id in [id, id + 1] {
        let reply = json!({ "root": root, "id": id, "option_id": "allow" });
        let deadline = Instant::now() + Duration::from_secs(10);
        while other
            .call_raw("dev/permissionReply", reply.clone())
            .get("error")
            .is_some()
        {
            assert!(Instant::now() < deadline, "permission {id} never came");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(alive(pid), "stopped while a send was queued or running");
    }
    wait_for_stop(&fixture, pid);
    assert_eq!(top(&mut fixture.client())["turns"], 2);
}

#[test]
fn an_idle_stop_of_zero_keeps_agents() {
    let fixture = Fixture::stopping_idle("idle-never", "", Some("0"));
    let root = fixture.root().to_owned();
    fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "first" }));
    let pid = agent_pid(&fixture).expect("a live agent");
    std::thread::sleep(PAST_IDLE);
    assert!(alive(pid) && agent_pid(&fixture) == Some(pid));
}

/// The `compaction` and `compaction_summary` updates of `updates`, without their `seq`.
fn compactions(updates: &[Value]) -> Vec<Value> {
    updates
        .iter()
        .filter(|u| {
            u["kind"]
                .as_str()
                .is_some_and(|k| k.starts_with("compaction"))
        })
        .map(|u| {
            let mut update = u.clone();
            update.as_object_mut().unwrap().remove("seq");
            update
        })
        .collect()
}

/// Runs a raw send that asks for no permission; returns its updates.
fn compact(client: &mut Client, root: &str, note: &str) -> Vec<Value> {
    client.notifications.clear();
    let result = client.call(
        "dev/send",
        json!({ "root": root, "raw": true, "note": note }),
    );
    assert_eq!(result["stop_reason"], "end_turn", "{result}");
    updates(&std::mem::take(&mut client.notifications))
}

#[test]
fn compactions_are_logged_with_their_summary() {
    let mut fixture = Fixture::new("compact");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    client.turn(json!({ "root": root, "raw": true, "note": "hi" }));

    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "/compact [hold]" }),
    );
    let started = json!({
        "kind": "compaction", "id": "compact-2", "status": "started", "before": 1000,
    });
    assert_eq!(client.update(|u| u["kind"] == "compaction"), started);
    let permission = client.permission();
    let mut other = fixture.client();
    assert_eq!(
        other.call("dev/roots", json!({}))["roots"][0]["compacting"],
        true
    );
    assert_eq!(top(&mut other)["compacting"], true);
    assert_eq!(subscribe(&fixture)["session"]["compacting"], true);
    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    let completed = json!({
        "kind": "compaction", "id": "compact-2", "status": "completed",
        "before": 1000, "after": 300,
    });
    let summary =
        |text: &str| json!({ "kind": "compaction_summary", "id": "compact-2", "text": text });
    let live = updates(&client.seen);
    assert_eq!(
        compactions(&live),
        [
            started.clone(),
            summary("The user "),
            summary("said hi."),
            completed.clone()
        ]
    );
    let after = live
        .iter()
        .position(|u| u["kind"] == "usage" && u["used"] == 300);
    let logged = live.iter().position(|u| *u == completed);
    assert!(logged < after, "{live:?}");
    let entry = other.call("dev/roots", json!({}))["roots"][0].clone();
    assert!(entry.get("compacting").is_none(), "{entry}");
    let subscribed = subscribe(&fixture);
    assert!(subscribed["session"].get("compacting").is_none());
    assert_eq!(
        compactions(subscribed["events"].as_array().unwrap()),
        [started, summary("The user said hi."), completed]
    );

    // A summary on the last update; a failure.
    let live = compact(&mut client, &root, "/compact [whole]");
    let id = json!("compact-3");
    assert_eq!(
        compactions(&live),
        [
            json!({ "kind": "compaction", "id": id, "status": "started", "before": 300 }),
            json!({ "kind": "compaction_summary", "id": id, "text": "The user said hi." }),
            json!({
                "kind": "compaction", "id": id, "status": "completed", "before": 300, "after": 300,
            }),
        ]
    );
    let live = compact(&mut client, &root, "/compact [fail]");
    let id = json!("compact-4");
    assert_eq!(
        compactions(&live),
        [
            json!({ "kind": "compaction", "id": id, "status": "started", "before": 300 }),
            json!({
                "kind": "compaction", "id": id, "status": "failed", "before": 300,
                "error": "Conversation too long",
            }),
        ]
    );
    assert!(top(&mut other).get("compacting").is_none());

    // Each completed compaction rotated the stored transcript, which starts
    // again at the last one; what came before is replayed from the archives.
    let stored = std::fs::read_dir(fixture.dir.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let archived = fixture
        .dir
        .join("archives")
        .join(stored.file_name().unwrap())
        .join("main");
    let archives = || {
        let mut names: Vec<String> = std::fs::read_dir(&archived)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    // Once each is compressed.
    let compressed = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while archives().iter().any(|name| !name.ends_with(".jsonl.gz")) {
            assert!(Instant::now() < deadline, "{:?}", archives());
            std::thread::sleep(Duration::from_millis(20));
        }
        archives()
    };
    assert_eq!(compressed().len(), 2, "{:?}", archives());
    let transcript = std::fs::read_to_string(stored.join("transcript.jsonl")).unwrap();
    let first: Value = serde_json::from_str(transcript.lines().next().unwrap()).unwrap();
    assert_eq!(first["kind"], "compaction");
    assert_eq!(first["id"], "compact-3");
    assert_eq!(first["status"], "started");

    let events = subscribe(&fixture)["events"].clone();
    fixture.restart(false);
    assert_eq!(subscribe(&fixture)["events"], events);
    fixture.restart(true);
    assert_eq!(subscribe(&fixture)["events"], events);

    // A reset archives the transcript too, and replays none of it.
    fixture.client().call("dev/reset", json!({ "root": root }));
    assert_eq!(compressed().len(), 3, "{:?}", archives());
    assert!(!stored.join("transcript.jsonl").exists());
    fixture.restart(false);
    assert_eq!(subscribe(&fixture)["events"], json!([]));
}

#[test]
fn a_context_past_the_threshold_is_compacted_once_the_turn_ends() {
    let mut fixture = Fixture::with_agent("autocompact", " --commands");
    let config = "[compaction]\nthreshold = 1500\n";
    std::fs::write(fixture.dir.join("config.toml"), config).unwrap();
    fixture.restart(false);
    let root = fixture.root().to_owned();
    let mut client = fixture.client();

    client.turn(json!({ "root": root, "raw": true, "note": "first" }));
    client.turn(json!({ "root": root, "raw": true, "note": "second" }));
    // The compaction runs in a turn of its own, told why.
    let deadline = Instant::now() + Duration::from_secs(10);
    let events = loop {
        let events = subscribe(&fixture)["events"].clone();
        let kinds: Vec<&str> = events
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        if kinds.last() == Some(&"turn_ended") && kinds.contains(&"compaction") {
            break events;
        }
        assert!(Instant::now() < deadline, "{events}");
        std::thread::sleep(Duration::from_millis(20));
    };
    let events = events.as_array().unwrap();
    let notes: Vec<&Value> = events.iter().filter(|e| e["kind"] == "note").collect();
    assert_eq!(notes.len(), 1, "{events:?}");
    assert_eq!(
        notes[0]["text"],
        "context at 1% (2k of 200k): compacting it"
    );
    let started: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == "turn_started")
        .map(|e| &e["note"])
        .collect();
    assert_eq!(started, ["first", "second", "/compact"]);
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "compaction" && e["status"] == "completed")
    );

    // Nothing compacts a compaction, and the context is under the threshold again.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(subscribe(&fixture)["events"].as_array().unwrap(), events);
}

#[test]
fn the_day_spend_adds_up_and_tells_once_past_the_budget() {
    let mut fixture = Fixture::new("spend");
    std::fs::write(fixture.dir.join("config.toml"), "[budget]\ndaily = 0.4\n").unwrap();
    fixture.restart(false);
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    let notes = |updates: &[Value]| -> Vec<Value> {
        let notes = updates.iter().filter(|u| u["kind"] == "note");
        notes.map(|u| u["text"].clone()).collect()
    };

    let (_, first) = client.turn(json!({ "root": root, "raw": true, "note": "first" }));
    assert_eq!(notes(&updates(&first)), Vec::<Value>::new());
    let today = client.call("dev/top", json!({}))["today"].clone();
    assert_eq!(
        today,
        json!({ "amount": 0.25, "currency": "USD", "budget": 0.4 })
    );
    let (_, second) = client.turn(json!({ "root": root, "raw": true, "note": "second" }));
    assert_eq!(
        notes(&updates(&second)),
        ["today's spend passed the daily budget of $0.40: $0.50 across all sessions"]
    );
    let (_, third) = client.turn(json!({ "root": root, "raw": true, "note": "third" }));
    assert_eq!(notes(&updates(&third)), Vec::<Value>::new());

    // Kept across a restart, as is what was counted of the session's cost.
    fixture.restart(false);
    let today = fixture.client().call("dev/top", json!({}))["today"].clone();
    assert_eq!(today["amount"], 0.75);
}

#[test]
fn a_compaction_reported_as_a_tool_call() {
    let fixture = Fixture::with_agent("compact-tool", " --legacy-compaction");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    let live = compact(&mut client, &root, "/compact");
    assert!(
        live.iter()
            .all(|u| !u["kind"].as_str().unwrap().starts_with("tool_call")),
        "{live:?}"
    );
    assert_eq!(
        compactions(&live),
        [
            json!({ "kind": "compaction", "id": "compact-1", "status": "started" }),
            json!({
                "kind": "compaction", "id": "compact-1", "status": "completed",
                "before": 412_000, "after": 38_000, "trigger": "manual",
            }),
        ]
    );

    let live = compact(&mut client, &root, "/compact [fail]");
    assert_eq!(
        compactions(&live)[1],
        json!({
            "kind": "compaction", "id": "compact-2", "status": "failed", "before": 38_000,
            "error": "Conversation too long",
        })
    );

    // Left running by the agent, it ends with the turn.
    let live = compact(&mut client, &root, "/compact [dangle]");
    let cancelled = json!({
        "kind": "compaction", "id": "compact-3", "status": "cancelled", "before": 38_000,
    });
    assert_eq!(compactions(&live)[1], cancelled);
    let ended = live.iter().position(|u| u["kind"] == "turn_ended");
    assert_eq!(
        live.iter().position(|u| *u == cancelled),
        ended.map(|e| e - 1)
    );
    assert!(top(&mut client).get("compacting").is_none());
}

#[test]
fn commands_are_live_and_kept_until_reset() {
    let fixture = Fixture::stopping_idle("commands", " --commands --resume", Some("1"));
    let root = fixture.root().to_owned();
    let commands = |changed: bool| {
        let mut commands = vec![
            json!({
                "name": "compact",
                "description": "Clear conversation history but keep a summary in context",
                "hint": "<optional custom summarization instructions>",
            }),
            json!({ "name": "review", "description": "Review a pull request" }),
        ];
        if changed {
            commands.push(json!({ "name": "deploy", "hint": "<env>" }));
        }
        Value::from(commands)
    };
    let listed = |notifications: &[Value]| -> Vec<Value> {
        updates(notifications)
            .into_iter()
            .filter(|u| u["kind"] == "commands")
            .map(|u| u["commands"].clone())
            .collect()
    };
    let (_, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "hi" }));
    assert_eq!(listed(&notifications), [commands(false)]);
    assert_eq!(subscribe(&fixture)["session"]["commands"], commands(false));

    let pid = agent_pid(&fixture).expect("a live agent");
    wait_for_stop(&fixture, pid);
    assert_eq!(subscribe(&fixture)["session"]["commands"], commands(false));

    // A resumed session lists the same ones, which is no change.
    let mut client = fixture.client();
    let (_, notifications) = client.turn(json!({
        "root": root, "raw": true, "note": "/review 12 [commands]",
    }));
    let live = updates(&notifications);
    assert_eq!(echoed_prompt(&live), "/review 12 [commands]");
    assert_eq!(listed(&notifications), [commands(true)]);
    let subscribed = subscribe(&fixture);
    assert_eq!(subscribed["session"]["commands"], commands(true));
    let events = subscribed["events"].as_array().unwrap();
    assert!(
        events.iter().all(|e| e["kind"] != "commands"),
        "{subscribed}"
    );
    let transcript = std::fs::read_dir(fixture.dir.join("sessions"))
        .unwrap()
        .map(|entry| {
            std::fs::read_to_string(entry.unwrap().path().join("transcript.jsonl")).unwrap()
        })
        .collect::<String>();
    assert!(!transcript.contains("\"commands\""), "{transcript}");

    client.call("dev/reset", json!({ "root": root }));
    assert_eq!(
        subscribe(&fixture)["session"],
        json!({ "review": 1, "review_files": 1 })
    );
}

#[test]
fn preferences_are_kept_per_agent() {
    let mut fixture = Fixture::with_agent("peragent", " --config");
    // Claude Code is installed too: the fake agent, with its options.
    let bin = fixture.dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(fake_agent(), bin.join("claude-agent-acp")).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    fixture.env = vec![
        ("PATH".into(), format!("{}:{path}", bin.display())),
        ("FAKE_AGENT_FLAGS".into(), "--config".into()),
    ];
    fixture.restart(false);
    let root = fixture.root().to_owned();
    let mut client = fixture.client();

    // Before any session, a preference is the default agent's.
    let response = set_config(&mut client, &root, "model", "opus");
    assert_eq!(response["result"], json!({}), "{response}");
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "first" }));
    assert_eq!(
        agent_config(&updates(&notifications)),
        "model=opus effort=medium sets=1"
    );
    let response = set_config(&mut client, &root, "mode", "plan");
    assert_eq!(response["result"], json!({}), "{response}");
    assert_eq!(listed(&mut client)["mode"], "Plan");
    let custom = json!({ "model": "opus", "mode": "plan" });
    assert_eq!(meta(&fixture)["preferences"], json!({ "custom": custom }));

    // Another agent gets none of them, and keeps its own apart.
    client.call("dev/reset", json!({ "root": root }));
    let (_, notifications) =
        client.turn(json!({ "root": root, "raw": true, "note": "second", "agent": "claude" }));
    assert_eq!(
        agent_config(&updates(&notifications)),
        "model=sonnet effort=medium sets=0"
    );
    assert_eq!(listed(&mut client)["mode"], "Default");
    let response = set_config(&mut client, &root, "model", "haiku");
    assert_eq!(response["result"], json!({}), "{response}");
    let both = json!({ "custom": custom, "claude": { "model": "haiku" } });
    assert_eq!(meta(&fixture)["preferences"], both);

    // Back to the first agent after a reset, which keeps them all.
    client.call("dev/reset", json!({ "root": root }));
    assert_eq!(meta(&fixture)["preferences"], both);
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "third" }));
    assert_eq!(
        agent_config(&updates(&notifications)),
        "model=opus effort=medium sets=2"
    );
    assert_eq!(listed(&mut client)["mode"], "Plan");
    assert_eq!(meta(&fixture)["preferences"], both);
}

/// The daemon's `approvals` option as the session's options list it.
fn approvals(value: &str) -> Value {
    json!({
        "id": "approvals", "name": "Approvals", "category": "approvals", "value": value,
        "options": [
            {
                "value": "ask",
                "name": "Ask",
                "description": "Ask before anything that is not a read",
            },
            {
                "value": "all",
                "name": "Accept all",
                "description": "Answer every permission request with allow",
            },
        ],
    })
}

/// The fake agent's options with the daemon's `approvals` option at `value`.
fn options_and_approvals(value: &str) -> Value {
    let mut options = options("sonnet", Some("medium"));
    options.as_array_mut().unwrap().push(approvals(value));
    options
}

fn asked(notifications: &[Value]) -> bool {
    notifications
        .iter()
        .any(|m| m["method"] == "dev/permission")
}

#[test]
fn approvals_all_answers_every_permission_until_back_to_ask() {
    let mut fixture = Fixture::with_agent("approvals", " --config");
    fixture.env = vec![("DEV_AGENT_APPROVALS".into(), "1".into())];
    fixture.restart(false);
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "first" }));
    assert!(asked(&notifications));
    assert_eq!(
        config_updates(&notifications),
        [options_and_approvals("ask")]
    );
    assert!(listed(&mut client).get("approvals").is_none());

    let mut watcher = fixture.client();
    let subscribed = watcher.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(
        subscribed["session"]["config"],
        options_and_approvals("ask")
    );
    let response = set_config(&mut client, &root, "approvals", "all");
    assert_eq!(response["result"], json!({}), "{response}");
    watcher.call("dev/roots", json!({}));
    assert_eq!(
        config_updates(&watcher.notifications),
        [options_and_approvals("all")]
    );
    assert_eq!(listed(&mut client)["approvals"], "all");
    assert_eq!(top(&mut client)["approvals"], "all");
    assert_eq!(
        meta(&fixture)["preferences"],
        json!({ "custom": { "approvals": "all" } })
    );

    // Answered at once with allow, the tool call logged as usual.
    let (response, notifications) =
        client.turn(json!({ "root": root, "raw": true, "note": "second" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    assert!(!asked(&notifications), "{notifications:#?}");
    let live = updates(&notifications);
    assert!(
        live.iter().any(|u| u["text"] == "\nPERMISSION:allow"),
        "{live:#?}"
    );
    assert!(
        live.iter()
            .any(|u| u["id"] == "call-1" && u["status"] == "completed"),
        "{live:#?}"
    );

    // A request pending when it is set stays pending.
    let response = set_config(&mut client, &root, "approvals", "ask");
    assert_eq!(response["result"], json!({}), "{response}");
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "third" }),
    );
    let permission = client.permission();
    let response = set_config(&mut fixture.client(), &root, "approvals", "all");
    assert_eq!(response["result"], json!({}), "{response}");
    let pending = subscribe(&fixture)["permissions"].clone();
    assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");

    // Back to ask, it asks again.
    let response = set_config(&mut client, &root, "approvals", "ask");
    assert_eq!(response["result"], json!({}), "{response}");
    assert!(listed(&mut client).get("approvals").is_none());
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "fourth" }));
    assert!(asked(&notifications));

    let refused = set_config(&mut client, &root, "approvals", "maybe");
    assert_eq!(
        error_message(&refused),
        "unknown value maybe for option approvals"
    );
}

#[test]
fn approvals_are_only_for_agents_that_need_them() {
    let fixture = Fixture::with_agent("noapprovals", " --config");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    let (_, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    assert_eq!(
        config_updates(&notifications),
        [options("sonnet", Some("medium"))]
    );
    let refused = set_config(&mut client, &root, "approvals", "all");
    assert_eq!(error_message(&refused), "unknown option approvals");
    assert!(meta(&fixture).get("preferences").is_none());

    // An agent with no options of its own still gets it.
    let mut fixture = Fixture::new("onlyapprovals");
    fixture.env = vec![("DEV_AGENT_APPROVALS".into(), "1".into())];
    fixture.restart(false);
    let root = fixture.root().to_owned();
    let (_, notifications) = fixture
        .client()
        .turn(json!({ "root": root, "raw": true, "note": "hi" }));
    assert_eq!(config_updates(&notifications), [json!([approvals("ask")])]);
}

#[test]
fn an_edit_named_by_another_spelling_of_the_root_is_attributed_to_its_call() {
    let fixture = Fixture::new("spelled");
    // The root through a symlink, as `/tmp` is `/private/tmp`; the agent names
    // the file by its real path.
    let link = fixture.dir.join("link");
    std::os::unix::fs::symlink(&fixture.repo, &link).unwrap();
    let root = link.to_str().unwrap().to_owned();
    let mut client = fixture.client();
    review(&mut client, &root);
    let real = fixture.repo.join("real.txt");
    let note = format!("spelled\n[edit {}] real\\n", real.display());
    let (response, notifications) = client.turn(json!({ "root": root, "raw": true, "note": note }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    // One root, named resolved, however the editor spelled it.
    assert!(
        notifications
            .iter()
            .all(|n| n["params"]["root"] == json!(fixture.repo)),
        "{notifications:#?}"
    );
    review(&mut client, &root);
    let file = review_file(&mut client, &root, "real.txt");
    assert_eq!(
        attributed(&file),
        [(1, 1, by_tool(1, "edit-1-1"))],
        "{file}"
    );
}

#[test]
fn subagents_keep_their_names_across_a_restart() {
    let mut fixture = Fixture::with_agent("names", " --resume");
    let root = fixture.root().to_owned();
    // Two calls whose names collide: the second one's gets a suffix.
    let first = "task-a".to_owned();
    let name = subagent_name(&first);
    let twin = (0..)
        .map(|n| format!("task-b{n}"))
        .find(|id| subagent_name(id) == name)
        .unwrap();
    let names = |fixture: &Fixture| -> Vec<(String, String)> {
        let listed = listed_subagents(&mut fixture.client());
        listed
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["id"].as_str().unwrap().into(),
                    s["name"].as_str().unwrap().into(),
                )
            })
            .collect()
    };
    let expected = vec![
        (first.clone(), name.clone()),
        (twin.clone(), format!("{name}-2")),
    ];
    let mut client = fixture.client();
    let note = format!("[start {first}]\n[start {twin}]");
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": note }),
    );
    let permission = client.permission();
    assert_eq!(names(&fixture), expected);
    client.allow(&permission);
    client.response(send);
    fixture.restart(false);

    // The agent goes on with the second one first: each keeps its name.
    let mut client = fixture.client();
    let note = format!("[under {twin}]\n[under {first}]");
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": note }),
    );
    let permission = client.permission();
    assert_eq!(names(&fixture), expected);
    client.allow(&permission);
    client.response(send);
    // The log has them, for `dev logs` to find them by the same names.
    let events = subscribe(&fixture)["events"].clone();
    let logged: Vec<(String, String)> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "tool_call" && e["tool_name"] == "Agent")
        .map(|e| {
            (
                e["id"].as_str().unwrap().into(),
                e["name"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(logged, expected);
}

/// A fixture whose daemon also has pi installed: the fake agent again, under its
/// command's name, both resuming their sessions.
fn two_agents(tag: &str) -> Fixture {
    two_agents_with(tag, "", &[])
}

/// [`two_agents`], the agents also given `flags`, and `env` set in the daemon's
/// environment.
fn two_agents_with(tag: &str, flags: &str, env: &[(&str, &str)]) -> Fixture {
    let mut fixture = Fixture::with_agent(tag, " --resume --no-steering");
    let bin = fixture.dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(fake_agent(), bin.join("pi-acp")).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    fixture.env = vec![
        ("PATH".into(), format!("{}:{path}", bin.display())),
        (
            "FAKE_AGENT_FLAGS".into(),
            format!("--resume --no-steering {flags}"),
        ),
    ];
    for (key, value) in env {
        fixture.env.push(((*key).into(), (*value).into()));
    }
    fixture.restart(false);
    fixture
}

fn switch(fixture: &Fixture, agent: &str) -> Value {
    fixture.client().call(
        "dev/switch",
        json!({ "root": fixture.root(), "agent": agent }),
    )
}

/// Runs a raw turn on the fixture's root; returns its live updates.
fn raw_turn(fixture: &Fixture, note: &str) -> Vec<Value> {
    let (response, notifications) = fixture
        .client()
        .turn(json!({ "root": fixture.root(), "raw": true, "note": note }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    updates(&notifications)
}

#[test]
fn switching_agents_goes_on_with_one_conversation() {
    let mut fixture = two_agents("switch");
    let first = raw_turn(&fixture, "first");
    assert_eq!(echoed_prompt(&first), "first");
    let custom_session = thought(&first);
    assert!(custom_session.ends_with("(new)"), "{custom_session}");

    // A dry run tells what would be handed over and switches nothing.
    let dry = fixture.client().call(
        "dev/switch",
        json!({ "root": fixture.root(), "agent": "pi", "dry_run": true }),
    );
    assert_eq!(dry["switched"], false);
    assert!(dry["handover"]["tokens"].as_u64().unwrap() > 0, "{dry}");
    assert_eq!(subscribe(&fixture)["session"]["agent"], "custom");

    // Switching and switching back without a prompt hands over nothing.
    let to_pi = switch(&fixture, "pi");
    assert_eq!(
        (
            &to_pi["switched"],
            &to_pi["from"],
            &to_pi["handover"]["cut"]
        ),
        (&json!(true), &json!("custom"), &json!(false))
    );
    let back = switch(&fixture, "custom");
    assert_eq!(back["handover"], Value::Null, "{back}");
    let second = raw_turn(&fixture, "second");
    assert_eq!(echoed_prompt(&second), "second");
    assert_eq!(
        thought(&second),
        custom_session.replace("(new)", "(resumed)"),
        "the custom session goes on"
    );
    assert!(second.iter().all(|u| u.get("handover").is_none()));

    // The first prompt to an agent new here carries the conversation, the
    // transcript keeping the prompt as typed.
    switch(&fixture, "pi");
    let third = raw_turn(&fixture, "third");
    let echoed = echoed_prompt(&third);
    assert!(
        echoed.starts_with("<conversation_so_far>\nBefore this prompt"),
        "{echoed}"
    );
    let first_at = echoed.find("User: first").expect("first handed over");
    assert!(echoed[first_at..].contains("User: second"), "{echoed}");
    assert!(
        echoed
            .contains("Custom ($DEV_AGENT_CMD) called a tool: Write agent_output.txt (completed)")
    );
    assert!(!echoed.contains("thinking in"), "no thoughts: {echoed}");
    assert!(
        echoed.ends_with("</conversation_so_far>\n\nthird"),
        "{echoed}"
    );
    assert!(thought(&third).ends_with("(new)"));
    let note = third
        .iter()
        .position(|u| u.get("handover").is_some())
        .unwrap();
    let started = third
        .iter()
        .position(|u| u["kind"] == "turn_started")
        .unwrap();
    assert!(note < started);
    assert_eq!(third[note]["handover"]["agent"], "pi");
    assert_eq!(third[started]["note"], "third");
    assert_eq!(third[started]["agent"], "pi");
    assert_eq!(echoed_prompt(&raw_turn(&fixture, "fourth")), "fourth");

    // Across a restart, a return to a known agent resumes its session and
    // hands over only what it missed.
    fixture.restart(false);
    let events = subscribe(&fixture)["events"].clone();
    let switches: Vec<&Value> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e.get("switch").is_some())
        .collect();
    assert_eq!(switches.len(), 3);
    assert_eq!(
        switches[0]["text"],
        "switched from Custom ($DEV_AGENT_CMD) to pi"
    );
    assert_eq!(switch(&fixture, "custom")["switched"], true);
    let fifth = raw_turn(&fixture, "fifth");
    let echoed = echoed_prompt(&fifth);
    assert!(
        echoed.starts_with("<conversation_so_far>\nSince your last turn"),
        "{echoed}"
    );
    assert!(
        echoed.contains("User: third") && echoed.contains("pi: ECHO:"),
        "{echoed}"
    );
    assert!(echoed.contains("User: fourth"), "{echoed}");
    let body = echoed.split("\n\n").nth(1).unwrap();
    assert!(
        body.starts_with("(switched from Custom ($DEV_AGENT_CMD) to pi)\nUser: third\n"),
        "only the delta: {echoed}"
    );
    assert_eq!(
        thought(&fifth),
        custom_session.replace("(new)", "(resumed)")
    );

    // Over the budget, the most recent part is kept, and the note says so.
    fixture
        .env
        .push(("DEV_HANDOVER_CHARS".into(), "300".into()));
    fixture.restart(false);
    assert_eq!(switch(&fixture, "pi")["handover"]["how"], "cut");
    let sixth = raw_turn(&fixture, "sixth");
    let echoed = echoed_prompt(&sixth);
    assert!(
        echoed.contains("[Earlier parts of the conversation were left out.]"),
        "{echoed}"
    );
    assert!(!echoed.contains("User: fifth"), "{echoed}");
    assert!(echoed.ends_with("PERMISSION:allow\n(switched from Custom ($DEV_AGENT_CMD) to pi)\n</conversation_so_far>\n\nsixth"), "{echoed}");
    let note = sixth.iter().find(|u| u.get("handover").is_some()).unwrap();
    assert_eq!(note["handover"]["cut"], true);
    assert!(
        note["text"]
            .as_str()
            .unwrap()
            .ends_with("earlier parts were left out")
    );
    assert!(
        thought(&sixth).ends_with("(resumed)"),
        "pi's session goes on"
    );
}

#[test]
fn a_switch_waits_for_the_running_turn() {
    let fixture = two_agents("switchbusy");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    let running = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "one" }),
    );
    let permission = client.permission();
    let queued = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "two" }),
    );
    client.update(|u| u["kind"] == "queued");

    let refused = fixture
        .client()
        .call_raw("dev/switch", json!({ "root": root, "agent": "pi" }));
    assert!(
        error_message(&refused).starts_with("a turn is running here"),
        "{refused}"
    );

    client.allow(&permission);
    let next = client.permission();
    client.allow(&next);
    assert_eq!(
        client.response(running)["result"]["stop_reason"],
        "end_turn"
    );
    assert_eq!(client.response(queued)["result"]["stop_reason"], "end_turn");
    assert_eq!(client.started_notes(), [json!("one"), json!("two")]);
    assert_eq!(switch(&fixture, "pi")["switched"], true);
}

fn handover_note(updates: &[Value]) -> Value {
    updates
        .iter()
        .find(|u| u["handover"]["tokens"].is_u64())
        .cloned()
        .expect("no handover note")
}

/// A conversation goes as it is only when shorter than this.
const SHORT: &[(&str, &str)] = &[("DEV_HANDOVER_AS_IS_CHARS", "50")];

#[test]
fn a_short_conversation_goes_as_it_is_without_a_compaction() {
    let fixture = two_agents_with("switchshort", "--commands", &[]);
    raw_turn(&fixture, "first");
    assert_eq!(switch(&fixture, "pi")["handover"]["how"], "as_is");
    let second = raw_turn(&fixture, "second");
    assert!(echoed_prompt(&second).contains("User: first"));
    let notes: Vec<&Value> = second
        .iter()
        .filter(|u| u.get("handover").is_some())
        .collect();
    assert_eq!(notes.len(), 1, "no compaction: {notes:#?}");
    assert_eq!(notes[0]["handover"]["how"], "as_is");
}

#[test]
fn a_compaction_with_no_turn_since_is_taken_as_it_is() {
    let fixture = two_agents_with("switchfresh", "--commands", SHORT);
    raw_turn(&fixture, "first");
    let (response, _) = fixture
        .client()
        .turn(json!({ "root": fixture.root(), "raw": true, "note": "/compact" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    assert_eq!(switch(&fixture, "pi")["handover"]["how"], "summary_stored");
    let second = raw_turn(&fixture, "second");
    let echoed = echoed_prompt(&second);
    let body = echoed.split("\n\n").nth(1).unwrap();
    assert_eq!(
        body,
        "Summary of the conversation so far, by Custom ($DEV_AGENT_CMD):\nThe user said hi.\n\
         (switched from Custom ($DEV_AGENT_CMD) to pi)\n</conversation_so_far>"
    );
    let notes: Vec<&Value> = second
        .iter()
        .filter(|u| u.get("handover").is_some())
        .collect();
    assert_eq!(notes.len(), 1, "no compaction: {notes:#?}");
    assert_eq!(notes[0]["handover"]["how"], "summary_stored");
}

#[test]
fn over_the_budget_a_stored_compaction_summary_stands_for_the_start() {
    let fixture = two_agents_with("switchstored", "", &[("DEV_HANDOVER_CHARS", "200")]);
    raw_turn(&fixture, "first");
    let (response, _) = fixture
        .client()
        .turn(json!({ "root": fixture.root(), "raw": true, "note": "/compact" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    assert_eq!(switch(&fixture, "pi")["handover"]["how"], "summary_stored");
    let second = raw_turn(&fixture, "second");
    let echoed = echoed_prompt(&second);
    let body = echoed.split("\n\n").nth(1).unwrap();
    assert!(
        body.starts_with("Summary of the conversation before: The user said hi.\n(switched"),
        "{echoed}"
    );
    assert!(!echoed.contains("User: first"), "{echoed}");
    assert_eq!(handover_note(&second)["handover"]["how"], "summary_stored");
}

#[test]
fn the_previous_agent_summarises_with_the_next_prompt() {
    let fixture = two_agents_with("switchcompact", "--commands", SHORT);
    raw_turn(&fixture, "first");
    let to_pi = switch(&fixture, "pi");
    assert_eq!(to_pi["handover"]["how"], "summary_by_compaction", "{to_pi}");
    assert_eq!(to_pi["handover"]["context"], 1000);
    let events = subscribe(&fixture)["events"].clone();
    let note = events.as_array().unwrap().last().unwrap().clone();
    assert_eq!(note["switch"]["handover"]["how"], "summary_by_compaction");

    let second = raw_turn(&fixture, "second");
    let echoed = echoed_prompt(&second);
    let body = echoed.split("\n\n").nth(1).unwrap();
    assert_eq!(
        body,
        "Summary of the conversation so far, by Custom ($DEV_AGENT_CMD):\nThe user said hi.\n\
         (switched from Custom ($DEV_AGENT_CMD) to pi)\n</conversation_so_far>"
    );
    assert!(echoed.ends_with("\n\nsecond"));
    let notes: Vec<&Value> = second
        .iter()
        .filter(|u| u.get("handover").is_some())
        .collect();
    assert_eq!(notes[0]["handover"]["how"], "summary_by_compaction");
    assert!(
        notes[0]["text"]
            .as_str()
            .unwrap()
            .ends_with("the prompt waits")
    );
    assert_eq!(notes[1]["handover"]["how"], "summary_by_compaction");
    let started = second
        .iter()
        .position(|u| u["kind"] == "turn_started")
        .unwrap();
    assert!(second.iter().position(|u| u == notes[1]).unwrap() < started);
    assert!(
        second.iter().all(|u| u["kind"] != "compaction"),
        "the previous agent's compaction stays out of the transcript"
    );
}

#[test]
fn a_failed_summary_falls_back_to_the_most_recent_part() {
    let fixture = two_agents_with(
        "switchfail",
        "--commands --fail-compact",
        &[SHORT[0], ("DEV_HANDOVER_CHARS", "150")],
    );
    raw_turn(&fixture, "first");
    switch(&fixture, "pi");
    let second = raw_turn(&fixture, "second");
    let echoed = echoed_prompt(&second);
    assert!(
        echoed.contains("[Earlier parts of the conversation were left out.]"),
        "{echoed}"
    );
    let note = handover_note(&second);
    assert_eq!(note["handover"]["how"], "cut");
    let text = note["text"].as_str().unwrap();
    assert!(
        text.contains("could not summarise it (Conversation too long)"),
        "{text}"
    );
}

#[test]
fn cancelling_while_the_previous_agent_summarises_gives_the_prompt_back() {
    let fixture = two_agents_with("switchcancel", "--commands --slow-compact", SHORT);
    raw_turn(&fixture, "first");
    switch(&fixture, "pi");
    let mut client = fixture.client();
    let send = client.send(
        "dev/send",
        json!({ "root": fixture.root(), "raw": true, "note": "second" }),
    );
    client.update(|u| {
        u["text"]
            .as_str()
            .is_some_and(|t| t.ends_with("the prompt waits"))
    });
    fixture
        .client()
        .call("dev/cancel", json!({ "root": fixture.root() }));
    let response = client.response(send);
    assert!(
        error_message(&response).contains("removed from the queue"),
        "{response}"
    );
    assert!(client.started_notes().is_empty());
}

/// The review files of the root `root` in a `dev/roots` notification.
fn roots_review(message: &Value, root: &str) -> Option<u64> {
    if message["method"] != "dev/roots" {
        return None;
    }
    let roots = message["params"]["roots"].as_array()?;
    let entry = roots.iter().find(|r| r["root"] == root)?;
    entry["review_files"].as_u64()
}

#[test]
fn review_counts_follow_each_edit_while_the_turn_runs() {
    let fixture = Fixture::new("live-counts");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));
    let mut client = fixture.client();

    let note = [
        "[subagent] edit things",
        "[edit main.txt] main\\n",
        "[ask]",
        "[subedit sub.txt] sub\\n",
        "[ask]",
        "[agyedit agy.txt] agy\\n",
        "[ask]",
        "[shell shell.txt] shell\\n",
        "[ask]",
    ]
    .join("\n");
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": note }),
    );
    let permission = client.permission();
    client.allow(&permission);
    // Each edit reaches the watchers while the turn waits, nobody asking for the review.
    for files in 1..=4 {
        let ask = client.permission();
        assert_eq!(ask["title"], "Go on");
        watcher.find(|m| roots_review(m, &root) == Some(files));
        client.allow(&ask);
    }
    assert_eq!(
        recorded_tools(&repo),
        ["edit-1-1", "subedit-1-2", "agy-1-3"]
    );
    let format = "--format=%(trailers:key=Dev-Agent,valueonly,separator=)%x09%(trailers:key=Dev-Turn,valueonly,separator=)%x09%(trailers:key=Dev-Tool,valueonly,separator=)";
    let agy = git_out(&repo, &["log", format, "refs/dev/changes"]);
    assert!(agy.lines().any(|l| l == "custom\t1\tagy-1-3"), "{agy}");
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
}

/// A fixture whose agent steers as agy does: by another `session/prompt`.
fn prompt_steering(tag: &str) -> Fixture {
    Fixture::with_env(
        tag,
        " --prompt-steering",
        &[("DEV_AGENT_STEERING", "prompt")],
    )
}

fn turns_ended(client: &Client) -> usize {
    updates(&client.seen)
        .iter()
        .filter(|u| u["kind"] == "turn_ended")
        .count()
}

/// Starts a raw turn the fake agent holds, without a permission waiting,
/// until a prompt steers it.
fn lingering(client: &mut Client, root: &str, note: &str) -> u64 {
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": format!("{note}\n[linger]") }),
    );
    client.update(|u| {
        u["kind"] == "message" && u["text"].as_str().is_some_and(|t| t.starts_with("ECHO:"))
    });
    send
}

#[test]
fn a_second_prompt_steers_an_agent_that_takes_it_so() {
    let fixture = prompt_steering("psteer");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = lingering(&mut client, root, "first");
    let steer = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "also this" }),
    );
    assert_eq!(client.response(steer)["result"], json!({ "steered": true }));
    let steered = client.update(|u| u["kind"] == "steered");
    assert_eq!(steered["note"], "also this");
    client.update(|u| u["kind"] == "message" && u["text"] == "\nSTEERED:also this");
    let steered_at = client.position(|m| m["params"]["update"]["kind"] == "steered");
    let echoed_at = client.position(|m| m["params"]["update"]["text"] == "\nSTEERED:also this");
    assert!(steered_at < echoed_at);

    // The prompt it replaced was answered at once: the turn goes on until the
    // steer's answer ends it, once.
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    assert_eq!(turns_ended(&client), 1);
    assert_eq!(client.started_notes(), [json!("first\n[linger]")]);
    assert_eq!(listed(&mut fixture.client())["state"], "idle");
    assert_eq!(listed(&mut fixture.client())["turns"], 1);
}

#[test]
fn a_second_prompt_refused_while_a_permission_waits_is_queued() {
    let fixture = prompt_steering("psteer-refused");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let permission = client.permission();
    let second = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "second" }),
    );
    client.update(|u| u["kind"] == "queued" && u["note"] == "second");
    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(second)["result"]["stop_reason"], "end_turn");
    assert_eq!(client.started_notes(), [json!("first"), json!("second")]);
    assert_eq!(turns_ended(&client), 2);
    assert!(updates(&client.seen).iter().all(|u| u["kind"] != "steered"));
}

#[test]
fn a_steer_answered_before_the_prompt_it_steered_ends_the_turn_once() {
    let fixture = prompt_steering("psteer-early");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = lingering(&mut client, root, "first");
    let steer = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "[early] now" }),
    );
    assert_eq!(client.response(steer)["result"], json!({ "steered": true }));
    client.update(|u| u["kind"] == "steered" && u["note"] == "[early] now");
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(first)["result"]["stop_reason"], "end_turn");
    assert_eq!(turns_ended(&client), 1);
    assert_eq!(listed(&mut fixture.client())["turns"], 1);
}

#[test]
fn cancel_ends_a_turn_steered_by_a_second_prompt() {
    let fixture = prompt_steering("psteer-cancel");
    let root = fixture.root();
    let mut client = fixture.client();

    let first = lingering(&mut client, root, "first");
    let steer = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "more" }),
    );
    assert_eq!(client.response(steer)["result"], json!({ "steered": true }));
    client.permission();
    let cancel = client.send("dev/cancel", json!({ "root": root }));
    assert_eq!(client.response(cancel)["result"], json!({}));
    assert!(client.response(first)["result"]["stop_reason"].is_string());
    assert_eq!(turns_ended(&client), 1);
    assert_eq!(listed(&mut fixture.client())["state"], "idle");

    // Steering closed with the turn: the next prompt starts one of its own.
    let next = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "steer": true, "note": "after" }),
    );
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(next)["result"]["stop_reason"], "end_turn");
    assert_eq!(
        client.started_notes(),
        [json!("first\n[linger]"), json!("after")]
    );
}

#[test]
fn shell_output_input_and_exit_are_scoped_to_the_workspace() {
    let fixture = Fixture::with_env("workspace-shell", "", &[("SHELL", "/bin/sh")]);
    let mut client = fixture.client();
    let a = json!({"workspace":"/tmp"});
    let b = json!({"workspace":"/"});
    client.call("dev/shell/open", a.clone());
    client.call(
        "dev/shell/input",
        json!({"workspace":"/tmp","data":"echo marker-$((6*7))\n"}),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = client.call("dev/shell/open", a.clone());
        assert_eq!(reply["workspace"], "/tmp");
        if reply["output"].as_str().unwrap().contains("marker-42") {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        client
            .notifications
            .iter()
            .any(|m| m["method"] == "dev/shell/output" && m["params"]["workspace"] == "/tmp")
    );
    let separate = client.call("dev/shell/open", b.clone());
    assert!(!separate["output"].as_str().unwrap().contains("marker-42"));
    client.call("dev/shell/close", b);
    assert!(
        client
            .notifications
            .iter()
            .any(|m| m["method"] == "dev/shell/exit" && m["params"]["workspace"] == "/")
    );
    assert!(
        client.call("dev/shell/open", a.clone())["output"]
            .as_str()
            .unwrap()
            .contains("marker-42")
    );
    client.call("dev/shell/close", a);
}

#[test]
fn a_shell_of_the_host_is_opened_typed_into_and_found_again() {
    let fixture = Fixture::with_env("shell", "", &[("SHELL", "/bin/sh")]);
    let mut client = fixture.client();
    let printed = |client: &mut Client, wanted: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let open = client.call("dev/shell/open", json!({ "cols": 80, "rows": 24 }));
            let output = open["output"].as_str().unwrap().to_owned();
            if output.contains(wanted) {
                return output;
            }
            assert!(
                Instant::now() < deadline,
                "never printed {wanted:?}: {output:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // Its prompt: it reads what is typed from then on.
    printed(&mut client, "$");
    client.call(
        "dev/shell/input",
        json!({ "data": "echo shell-$((6*7))\n" }),
    );
    printed(&mut client, "shell-42");
    // It was told of what the shell printed as it came.
    let told =
        |client: &Client, method: &str| client.notifications.iter().any(|m| m["method"] == method);
    assert!(told(&client, "dev/shell/output"));

    // Another connection finds it as it is, and what was printed.
    let mut other = fixture.client();
    printed(&mut other, "shell-42");
    other.call(
        "dev/shell/input",
        json!({ "data": "cd /tmp && echo in-$(basename $PWD)\n" }),
    );
    printed(&mut client, "in-tmp");

    client.call("dev/shell/close", json!({}));
    other.find(|m| m["method"] == "dev/shell/exit");
    let refused = client.call_raw("dev/shell/input", json!({ "data": "x" }));
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no shell runs")
    );
}

#[test]
fn a_restart_asked_of_the_daemon_starts_it_again_where_it_listened() {
    use std::io::Read;
    let fixture = Fixture::new("restart");
    let mut client = fixture.client();
    let before = client.call("dev/version", json!({}));
    // Ends with the daemon that runs now.
    let mut held = std::os::unix::net::UnixStream::connect(&fixture.socket).unwrap();
    held.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    client.call("dev/restart", json!({}));
    assert_eq!(held.read(&mut [0; 16]).unwrap(), 0, "the daemon went on");

    let after = fixture.client().call("dev/version", json!({}));
    assert_eq!(after["version"], before["version"]);
    assert_eq!(after["replaced"], false);
}

#[test]
fn a_turn_that_ended_is_unread_until_a_client_says_it_was_seen() {
    let fixture = Fixture::new("unread");
    let mut client = fixture.client();
    let root = fixture.repo.to_str().unwrap().to_owned();
    let entry = |client: &mut Client| client.call("dev/roots", json!({}))["roots"][0].clone();
    client.call("dev/subscribe", json!({ "root": root }));
    client.turn(json!({ "root": root, "raw": true, "note": "say hi" }));
    // Followed as it ran is not seen: a client says when the user looked.
    let ended = entry(&mut client);
    assert_eq!(ended["unread"], true, "{ended}");
    assert!(ended["ended"].as_u64().is_some_and(|at| at > 0), "{ended}");
    client.call("dev/seen", json!({ "root": root }));
    let seen = entry(&mut client);
    assert!(seen.get("unread").is_none(), "{seen}");
    assert_eq!(seen["ended"], ended["ended"]);
}

#[test]
fn image_references_reach_acp_without_putting_bytes_in_history() {
    let fixture = Fixture::new("image");
    let root = fixture.root();
    let mut client = fixture.client();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a3XcAAAAASUVORK5CYII=";
    let put = client.call("dev/image/put", json!({"root":root,"data":png}));
    let id = put["id"].as_str().unwrap();
    let get = client.call("dev/image/get", json!({"root":root,"id":id}));
    assert_eq!(get["data"], png);
    let note = format!("[dev-image:{id}]\nwhat colour? [show-image]");
    let send = client.send("dev/send", json!({"root":root,"raw":true,"note":note}));
    let started = client.update(|u| u["kind"] == "turn_started");
    assert_eq!(started["note"], note);
    let image = client.update(|u| {
        u["kind"] == "message" && u["text"].as_str().is_some_and(|s| s.starts_with("IMAGE:"))
    });
    assert_eq!(image["text"], format!("IMAGE:image/png:{}", png.len()));
    let permission = client.permission();
    client.allow(&permission);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
    let replay = client.call("dev/subscribe", json!({"root":root}));
    assert!(!replay.to_string().contains(png));
    let images: Vec<_> = replay["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "image")
        .collect();
    assert_eq!(images.len(), 3);
    let archive = std::fs::read_dir(fixture.dir.join("archives"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path().join("main"))
        .find(|path| path.join("images").join(id).is_file())
        .unwrap();
    for image in images {
        assert!(
            archive
                .join("artifacts")
                .join(image["image"].as_str().unwrap())
                .is_file()
        );
        let get = client.call(
            "dev/image/get",
            json!({"root":root,"artifact":true,"id":image["image"]}),
        );
        assert_eq!(get["data"], png);
    }
    let label = "/not-a-real-directory/render.png";
    let published = client.call(
        "dev/image/publish",
        json!({
            "root":root, "message_seq":8510, "label":label, "data":png
        }),
    );
    let get = client.call(
        "dev/image/get",
        json!({"root":root,"artifact":true,"id":published["id"]}),
    );
    assert_eq!(get["data"], png);
    let replay = client.call("dev/subscribe", json!({"root":root}));
    let link = replay["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "image_link")
        .unwrap();
    assert_eq!(link["label"], label);
    assert_eq!(link["image"], published["id"]);
    assert!(!replay.to_string().contains(png));
    let bad = client.send("dev/image/get", json!({"root":root,"id":"../meta.json"}));
    assert!(client.response(bad)["error"].is_object());
}
