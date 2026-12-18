//! Messages between sessions: `dev mcp` as the agents' MCP server, driven by
//! the fake agent, `dev/session/tell` and its delivery, drafts, held messages
//! and the hop cap.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

mod common;

use common::*;

fn create(client: &mut Client, root: &str, mut params: Value) -> Value {
    params["root"] = root.into();
    client.call("dev/session/create", params)
}

fn raw(root: &str, session: &str, note: &str) -> Value {
    json!({ "root": root, "session": session, "raw": true, "note": note })
}

fn texts(updates: &[Value]) -> String {
    updates
        .iter()
        .filter(|u| u["kind"] == "message")
        .filter_map(|u| u["text"].as_str())
        .collect()
}

/// The `MCP:`/`MCP_ERROR:` chunk of `tool` in a turn's updates.
fn mcp_answer(updates: &[Value], tool: &str) -> String {
    let text = texts(updates);
    text.lines()
        .find(|line| {
            line.starts_with(&format!("MCP:{tool}:"))
                || line.starts_with(&format!("MCP_ERROR:{tool}:"))
        })
        .unwrap_or_else(|| panic!("no answer of {tool} in {text}"))
        .to_owned()
}

/// Whether `message` is a `dev/update` of `session` whose update `pred` takes.
fn update_of(message: &Value, session: &str, pred: impl Fn(&Value) -> bool) -> bool {
    message["method"] == "dev/update"
        && message["params"]["session"] == session
        && pred(&message["params"]["update"])
}

/// Reads messages, allowing every permission asked, until one `until` takes.
fn drive(client: &mut Client, until: impl Fn(&Value) -> bool) -> Value {
    if let Some(found) = client.seen.iter().find(|m| until(m)) {
        return found.clone();
    }
    loop {
        let message = client.read();
        client.seen.push(message.clone());
        if message["method"] == "dev/permission" {
            let permission = message["params"].clone();
            client.allow(&permission);
        }
        if until(&message) {
            return message;
        }
    }
}

/// The updates of `session` `client` saw.
fn seen_of(client: &Client, session: &str) -> Vec<Value> {
    client
        .seen
        .iter()
        .filter(|m| update_of(m, session, |_| true))
        .map(|m| m["params"]["update"].clone())
        .collect()
}

fn ended(session: &'static str) -> impl Fn(&Value) -> bool {
    move |m| update_of(m, session, |u| u["kind"] == "turn_ended")
}

fn entry(client: &mut Client, root: &str, name: &str) -> Value {
    let listed = client.call("dev/session/list", json!({ "root": root }));
    listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no session {name} in {listed}"))
}

#[test]
fn dev_mcp_answers_the_handshake_and_lists_its_tools() {
    let mut server = Command::new(dev_cli())
        .arg("mcp")
        .env("DEV_ROOT", "/nowhere")
        .env("DEV_SESSION", "main")
        .env("DEV_SOCKET", "/nowhere/d.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut stdout = BufReader::new(server.stdout.take().unwrap());
    let mut ask = |message: Value| {
        writeln!(stdin, "{message}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let initialized = ask(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-03-26", "capabilities": {},
                    "clientInfo": { "name": "t", "version": "0" } },
    }));
    assert_eq!(initialized["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(initialized["result"]["serverInfo"]["name"], "dev");
    assert!(initialized["result"]["capabilities"]["tools"].is_object());
    let listed = ask(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "list_sessions",
            "workspace",
            "add_tree",
            "restack",
            "create_pr",
            "send_message"
        ]
    );
    assert_eq!(
        ask(json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }))["result"],
        json!({})
    );
    let unknown = ask(json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" }));
    assert_eq!(unknown["error"]["code"], -32601);
    // No daemon there: the tool fails as a tool, the server stays up.
    let called = ask(json!({
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": { "name": "list_sessions", "arguments": {} },
    }));
    assert_eq!(called["result"]["isError"], true, "{called}");
    assert!(
        called["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not running")
    );
    drop(stdin);
    assert!(server.wait().unwrap().success());
}

#[test]
fn agents_get_dev_mcp_and_list_their_sessions_through_it() {
    let fixture = Fixture::new("m-list");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let (response, notifications) = client.turn(raw(root, "main", "[mcp-servers]\n[list]"));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    let turn = updates(&notifications);
    let text = texts(&turn);
    let servers = text
        .lines()
        .find_map(|line| line.strip_prefix("MCP_SERVERS:"))
        .unwrap();
    let servers: Value = serde_json::from_str(servers).unwrap();
    assert_eq!(servers[0]["name"], "dev");
    assert_eq!(servers[0]["command"], json!(dev_cli()));
    assert_eq!(servers[0]["args"], json!(["mcp"]));
    let env: Vec<(String, String)> = servers[0]["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["name"].as_str().unwrap().into(),
                e["value"].as_str().unwrap().into(),
            )
        })
        .collect();
    let socket = fixture.socket.to_str().unwrap().to_owned();
    assert_eq!(
        env,
        [
            ("DEV_SOCKET".to_owned(), socket),
            ("DEV_ROOT".to_owned(), root.to_owned()),
            ("DEV_SESSION".to_owned(), "main".to_owned()),
        ]
    );
    assert!(
        text.contains("MCP_TOOLS:list_sessions,workspace,add_tree,restack,create_pr,send_message"),
        "{text}"
    );
    let listed = mcp_answer(&turn, "list_sessions");
    assert!(
        listed.starts_with("MCP:list_sessions:workspace at "),
        "{listed}"
    );
    assert!(
        listed.contains("- main (you): custom, working, in the shared tree"),
        "{listed}"
    );
    assert!(listed.contains("- oak: no agent yet, idle"), "{listed}");

    // A session's own server names it.
    let (_, notifications) = client.turn(raw(root, "oak", "[mcp-servers]"));
    let text = texts(&updates(&notifications));
    assert!(
        text.contains(r#"{"name":"DEV_SESSION","value":"1"}"#),
        "{text}"
    );
}

#[test]
fn a_message_to_an_idle_session_starts_a_turn_there() {
    let fixture = Fixture::new("m-idle");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut watcher = fixture.client();
    watcher.call("dev/subscribe", json!({ "root": root, "session": "oak" }));

    let (_, notifications) = client.turn(raw(root, "main", "[tell oak] look at the parser"));
    let answer = mcp_answer(&updates(&notifications), "send_message");
    assert_eq!(
        answer,
        "MCP:send_message:delivered to oak, which was idle: a turn started there"
    );
    let sent = updates(&notifications)
        .into_iter()
        .find(|u| u["kind"] == "message_sent")
        .unwrap();
    assert_eq!(sent["to"], "oak");
    assert_eq!(sent["to_id"], "1");
    assert_eq!(sent["text"], "look at the parser");
    assert_eq!(sent["delivery"], "started");
    assert_eq!(sent["message"], 1);

    drive(&mut watcher, ended("oak"));
    let oak = seen_of(&watcher, "oak");
    assert_eq!(oak[0]["kind"], "message_received", "{oak:?}");
    assert_eq!(oak[0]["from"], "main");
    assert_eq!(oak[0]["from_id"], "main");
    assert_eq!(oak[0]["delivery"], "started");
    assert_eq!(oak[0]["hops"], 1);
    assert_eq!(oak[0]["text"], "look at the parser");
    assert!(oak[0].get("from_workspace").is_none());
    assert_eq!(oak[1]["kind"], "turn_started");
    assert_eq!(oak[1]["mode"], "raw");
    assert_eq!(oak[1]["from"], "main");
    assert_eq!(oak[1]["message"], 1);
    assert_eq!(oak[1]["note"], "look at the parser");
    assert_eq!(
        echoed_prompt(&oak),
        "message from main (another session of this workspace):\n\nlook at the parser"
    );
    let listed = entry(&mut client, root, "oak");
    assert_eq!(listed["turns"], 1);
    assert_eq!(
        listed["last_prompt"],
        "message from main: look at the parser"
    );
}

fn tell(root: &str, to: &str, message: &str, mode: Option<&str>) -> Value {
    let mut params = json!({ "root": root, "session": to, "from": "main", "message": message });
    if let Some(mode) = mode {
        params["mode"] = mode.into();
    }
    params
}

#[test]
fn a_message_is_steered_into_a_running_turn_like_a_user_prompt() {
    let fixture = Fixture::new("m-steer");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut oak = fixture.client();
    let busy = oak.send("dev/send", raw(root, "oak", "busy"));
    let permission = oak.permission();

    let (_, notifications) = client.turn(raw(root, "main", "[tell oak] look at the parser"));
    let turn = updates(&notifications);
    assert_eq!(
        mcp_answer(&turn, "send_message"),
        "MCP:send_message:steered into the running turn of oak: its agent reads it at its next step"
    );
    let sent = turn.iter().find(|u| u["kind"] == "message_sent").unwrap();
    assert_eq!(sent["delivery"], "steered");
    assert_eq!(sent["mode"], "now");
    let received = oak.update(|u| u["kind"] == "message_received");
    assert_eq!(received["delivery"], "steered");
    assert_eq!(received["mode"], "now");
    assert_eq!(received["hops"], 1);
    let steered = oak.update(|u| u["kind"] == "steered");
    assert_eq!(steered["from"], "main");
    assert_eq!(steered["note"], "look at the parser");
    assert_eq!(steered["message"], received["message"]);
    let chunk =
        oak.update(|u| u["kind"] == "message" && u["text"].as_str().unwrap().contains("STEERED:"));
    assert_eq!(
        chunk["text"],
        "\nSTEERED:message from main (another session of this workspace):\n\nlook at the parser"
    );
    let at =
        |client: &Client, kind: &str| client.position(|m| m["params"]["update"]["kind"] == kind);
    assert!(at(&oak, "message_received") < at(&oak, "steered"));
    oak.allow(&permission);
    assert_eq!(oak.response(busy)["result"]["stop_reason"], "end_turn");
    assert_eq!(oak.started_notes(), [json!("busy")], "no turn of its own");
    assert_eq!(entry(&mut client, root, "oak")["turns"], 1);
}

#[test]
fn a_message_waits_when_the_agent_cannot_be_steered() {
    let fixture = Fixture::without_steering("m-nosteer");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut oak = fixture.client();
    let busy = oak.send("dev/send", raw(root, "oak", "busy"));
    let permission = oak.permission();
    let told = client.call("dev/session/tell", tell(root, "oak", "after you", None));
    assert_eq!(told["delivery"], "queued", "{told}");
    let received = oak.update(|u| u["kind"] == "message_received");
    assert_eq!(received["delivery"], "queued");
    assert_eq!(received["mode"], "now");
    oak.allow(&permission);
    assert_eq!(oak.response(busy)["result"]["stop_reason"], "end_turn");
    oak.update(|u| u["kind"] == "turn_started" && u["note"] == "after you");
    assert!(seen_of(&oak, "oak").iter().all(|u| u["kind"] != "steered"));
}

#[test]
fn a_queued_message_waits_and_user_prompts_still_steer_past_it() {
    let fixture = Fixture::new("m-busy");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut oak = fixture.client();
    let busy = oak.send("dev/send", raw(root, "oak", "busy"));
    let permission = oak.permission();

    let (_, notifications) = client.turn(raw(root, "main", "[queue oak] after you"));
    assert_eq!(
        mcp_answer(&updates(&notifications), "send_message"),
        "MCP:send_message:queued in oak, which is at work: it runs once what is ahead of it is done"
    );
    let queued = oak.update(|u| u["kind"] == "queued");
    assert_eq!(queued["from"], "main");
    assert_eq!(queued["note"], "after you");
    // What waits in the queue does not hold the user's prompt back.
    let mut now = raw(root, "oak", "user now");
    now["steer"] = true.into();
    let user = oak.send("dev/send", now);
    assert_eq!(oak.response(user)["result"], json!({ "steered": true }));
    oak.update(|u| u["kind"] == "steered" && u["note"] == "user now");
    // Nor a message in the default mode.
    let told = client.call("dev/session/tell", tell(root, "oak", "also now", None));
    assert_eq!(told["delivery"], "steered", "{told}");
    oak.allow(&permission);
    assert_eq!(oak.response(busy)["result"]["stop_reason"], "end_turn");
    drive(&mut oak, |m| {
        update_of(m, "oak", |u| {
            u["kind"] == "turn_started" && u["note"] == "after you"
        })
    });
    drive(&mut oak, ended("oak"));
    let seen = seen_of(&oak, "oak");
    let received: Vec<&Value> = seen
        .iter()
        .filter(|u| u["kind"] == "message_received")
        .collect();
    assert_eq!(received[0]["delivery"], "queued");
    assert_eq!(received[0]["mode"], "queue");
    assert_eq!(received[1]["delivery"], "steered");
    assert_eq!(oak.started_notes(), [json!("busy"), json!("after you")]);
}

#[test]
fn the_default_mode_is_read_from_the_environment() {
    let fixture = Fixture::with_env("m-envmode", "", &[("DEV_MESSAGE_MODE", "queue")]);
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut oak = fixture.client();
    let busy = oak.send("dev/send", raw(root, "oak", "busy"));
    let permission = oak.permission();
    let told = client.call("dev/session/tell", tell(root, "oak", "later", None));
    assert_eq!(told["delivery"], "queued", "{told}");
    let received = oak.update(|u| u["kind"] == "message_received");
    assert_eq!(received["mode"], "queue");
    // A mode given still wins.
    let told = client.call("dev/session/tell", tell(root, "oak", "now", Some("now")));
    assert_eq!(told["delivery"], "steered", "{told}");
    oak.allow(&permission);
    oak.response(busy);
}

#[test]
fn a_draft_is_kept_until_taken() {
    let mut fixture = Fixture::new("m-draft");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    create(&mut client, &root, json!({ "mode": "blank" }));
    let (_, notifications) = client.turn(raw(&root, "main", "[draft oak] fix the docs"));
    assert!(
        mcp_answer(&updates(&notifications), "send_message")
            .starts_with("MCP:send_message:drafted")
    );
    let draft = notifications
        .iter()
        .find(|m| m["method"] == "dev/session/draft")
        .expect("no dev/session/draft")["params"]
        .clone();
    assert_eq!(draft["session"], "oak");
    assert_eq!(draft["id"], "1");
    assert_eq!(draft["draft"]["text"], "fix the docs");
    assert_eq!(draft["draft"]["from"], "main");

    // Kept across a restart, with nobody to take it meanwhile.
    drop(client);
    fixture.restart(false);
    let mut client = fixture.client();
    let listed = entry(&mut client, &root, "oak");
    assert_eq!(listed["drafts"], 1);
    assert_eq!(listed["turns"], 0, "a draft does not run");
    let kept = client.call(
        "dev/session/messages",
        json!({ "root": root, "session": "oak" }),
    );
    assert_eq!(kept["held"], json!([]));
    let id = kept["drafts"][0]["id"].clone();
    let taken = client.call(
        "dev/session/takeDraft",
        json!({ "root": root, "session": "oak", "id": id }),
    );
    assert_eq!(taken["draft"]["text"], "fix the docs");
    let again = client.call_raw(
        "dev/session/takeDraft",
        json!({ "root": root, "session": "oak", "id": id }),
    );
    assert!(
        again["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no drafted message")
    );
    assert!(entry(&mut client, &root, "oak").get("drafts").is_none());
    let events =
        client.call("dev/subscribe", json!({ "root": root, "session": "oak" }))["events"].clone();
    let kinds: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["message_received", "draft_taken"]);
    assert_eq!(events[0]["delivery"], "drafted");
    assert_eq!(events[0]["mode"], "draft");
}

#[test]
fn a_message_reopens_a_closed_session_and_runs() {
    let fixture = Fixture::new("m-closed");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    client.call(
        "dev/session/close",
        json!({ "root": root, "session": "oak" }),
    );
    assert_eq!(entry(&mut client, root, "oak")["state"], "closed");
    let mut watcher = fixture.client();
    watcher.call("dev/subscribe", json!({ "root": root, "session": "oak" }));
    let (_, notifications) = client.turn(raw(root, "main", "[tell oak] wake up"));
    assert!(mcp_answer(&updates(&notifications), "send_message").contains("a turn started there"));
    drive(&mut watcher, ended("oak"));
    let opened = watcher.find(|m| {
        m["method"] == "dev/sessions/changed" && m["params"]["event"]["kind"] == "opened"
    });
    assert_eq!(opened["params"]["event"]["session"], "oak");
    assert_eq!(entry(&mut client, root, "oak")["state"], "idle");
}

#[test]
fn the_hop_cap_holds_the_fourth_hop_until_released_or_dropped() {
    let fixture = Fixture::with_env("m-hops", "", &[("DEV_MESSAGE_HOPS", "3")]);
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut driver = fixture.client();
    driver.call("dev/subscribe", json!({ "root": root, "session": "main" }));
    driver.call("dev/subscribe", json!({ "root": root, "session": "oak" }));
    let held_in_oak = |m: &Value| {
        update_of(m, "oak", |u| {
            u["kind"] == "message_received" && u["delivery"] == "held"
        })
    };
    driver.send(
        "dev/send",
        raw(
            root,
            "oak",
            "[queue main] [queue oak] [queue main] [queue oak] x",
        ),
    );
    drive(&mut driver, held_in_oak);
    let hops: Vec<(Value, Value, Value)> = driver
        .seen
        .iter()
        .filter(|m| m["params"]["update"]["kind"] == "message_received")
        .map(|m| {
            let u = &m["params"]["update"];
            (
                m["params"]["session"].clone(),
                u["hops"].clone(),
                u["delivery"].clone(),
            )
        })
        .collect();
    // A sender may still be finishing its own turn: then it waits for it.
    let ran = |d: &Value| *d == "started" || *d == "queued";
    assert_eq!(hops.len(), 4, "{hops:?}");
    for (i, (session, count, delivery)) in hops.iter().enumerate() {
        assert_eq!(
            *session,
            if i % 2 == 0 { "main" } else { "oak" },
            "{hops:?}"
        );
        assert_eq!(*count, i + 1, "{hops:?}");
        assert!(
            if i < 3 {
                ran(delivery)
            } else {
                *delivery == "held"
            },
            "{hops:?}"
        );
    }
    let held = driver.update(|u| u["kind"] == "message_received" && u["delivery"] == "held");
    assert_eq!(held["reason"], "hop_cap");
    assert_eq!(held["text"], "x");
    let sent = driver.update(|u| u["kind"] == "message_sent" && u["delivery"] == "held");
    assert_eq!(sent["reason"], "hop_cap");
    driver.find(|m| {
        m["method"] == "dev/sessions/changed"
            && m["params"]["event"]["kind"] == "held"
            && m["params"]["event"]["session"] == "oak"
    });
    // Every turn of the chain ends; then oak asks for attention.
    settle(&mut driver, &fixture, root);
    let oak = entry(&mut client, root, "oak");
    assert_eq!(oak["held"], 1, "{oak}");
    assert_eq!(oak["attention"], "held");
    let turns = oak["turns"].clone();

    let id = held["message"].clone();
    let released = client.call(
        "dev/session/release",
        json!({ "root": root, "session": "oak", "id": id }),
    );
    assert_eq!(released["delivery"], "started");
    drive(&mut driver, |m| {
        update_of(m, "oak", |u| {
            u["kind"] == "turn_started" && u["note"] == "x"
        })
    });
    settle(&mut driver, &fixture, root);
    let oak = entry(&mut client, root, "oak");
    assert!(oak.get("held").is_none(), "{oak}");
    assert_eq!(oak["turns"], turns.as_u64().unwrap() + 1);
    assert!(
        driver
            .seen
            .iter()
            .any(|m| update_of(m, "oak", |u| u["kind"] == "message_released"))
    );

    // A user prompt starts a new count: the chain is held at its fourth hop again.
    driver.seen.clear();
    driver.send(
        "dev/send",
        raw(
            root,
            "oak",
            "[queue main] [queue oak] [queue main] [queue oak] y",
        ),
    );
    let held = drive(&mut driver, held_in_oak)["params"]["update"].clone();
    assert_eq!(held["text"], "y");
    settle(&mut driver, &fixture, root);
    let dropped = client.call(
        "dev/session/drop",
        json!({ "root": root, "session": "oak", "id": held["message"] }),
    );
    assert_eq!(dropped, json!({}));
    assert!(entry(&mut client, root, "oak").get("held").is_none());
    let refused = client.call_raw(
        "dev/session/release",
        json!({ "root": root, "session": "oak", "id": held["message"] }),
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no held message")
    );
}

#[test]
fn steered_messages_count_their_hops_and_are_held_past_the_cap() {
    let fixture = Fixture::with_env("m-hopsteer", "", &[("DEV_MESSAGE_HOPS", "3")]);
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut driver = fixture.client();
    driver.call("dev/subscribe", json!({ "root": root, "session": "main" }));
    driver.call("dev/subscribe", json!({ "root": root, "session": "oak" }));
    // No permission is answered until the hold: both turns stay open, and
    // the two agents steer each other back and forth.
    driver.send(
        "dev/send",
        raw(
            root,
            "oak",
            "[tell main] [tell oak] [tell main] [tell oak] x",
        ),
    );
    let held = |m: &Value| {
        update_of(m, "oak", |u| {
            u["kind"] == "message_received" && u["delivery"] == "held"
        })
    };
    driver.find(held);
    let hops: Vec<(Value, Value, Value)> = driver
        .seen
        .iter()
        .filter(|m| m["params"]["update"]["kind"] == "message_received")
        .map(|m| {
            let u = &m["params"]["update"];
            (
                m["params"]["session"].clone(),
                u["hops"].clone(),
                u["delivery"].clone(),
            )
        })
        .collect();
    assert_eq!(
        hops,
        [
            (json!("main"), json!(1), json!("started")),
            (json!("oak"), json!(2), json!("steered")),
            (json!("main"), json!(3), json!("steered")),
            (json!("oak"), json!(4), json!("held")),
        ]
    );
    let asked: Vec<Value> = driver
        .seen
        .iter()
        .filter(|m| m["method"] == "dev/permission")
        .map(|m| m["params"].clone())
        .collect();
    for permission in &asked {
        driver.allow(permission);
    }
    settle(&mut driver, &fixture, root);
    let oak = entry(&mut client, root, "oak");
    assert_eq!(oak["held"], 1, "{oak}");
    assert_eq!(oak["turns"], 1, "a steered message starts no turn");
}

/// Reads messages, allowing every permission asked, until no session of the
/// fixture's workspace is at work.
fn settle(driver: &mut Client, fixture: &Fixture, root: &str) {
    while !driver_idle(fixture, root) {
        let message = driver.read();
        driver.seen.push(message.clone());
        if message["method"] == "dev/permission" {
            let permission = message["params"].clone();
            driver.allow(&permission);
        }
    }
}

/// Whether no session of the fixture's workspace is at work.
fn driver_idle(fixture: &Fixture, root: &str) -> bool {
    let mut client = fixture.client();
    let listed = client.call("dev/session/list", json!({ "root": root }));
    listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["state"] == "idle")
}

#[test]
fn messages_cross_workspaces_by_name_or_home_and_count_their_hops() {
    let fixture = Fixture::new("m-cross");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let other = client.call("dev/workspace/create", json!({ "name": "other" }));
    let home = other["home"].as_str().unwrap().to_owned();
    let mut driver = fixture.client();
    driver.call("dev/subscribe", json!({ "root": home, "session": "main" }));
    driver.call("dev/subscribe", json!({ "root": root, "session": "oak" }));

    // Its main tells oak of the first workspace back, by its home.
    let note = format!("[tell other/main] [tell {root}/oak] back at you");
    let (_, notifications) = client.turn(raw(root, "main", &note));
    let answer = mcp_answer(&updates(&notifications), "send_message");
    assert_eq!(
        answer,
        "MCP:send_message:delivered to main in other, which was idle: a turn started there"
    );
    let sent = updates(&notifications)
        .into_iter()
        .find(|u| u["kind"] == "message_sent")
        .unwrap();
    assert_eq!(sent["to_workspace"], "other");
    drive(&mut driver, ended("oak"));
    let received: Vec<Value> = driver
        .seen
        .iter()
        .filter(|m| m["params"]["update"]["kind"] == "message_received")
        .map(|m| m["params"].clone())
        .collect();
    assert_eq!(received[0]["root"], json!(home));
    assert_eq!(received[0]["update"]["from_workspace"], json!(root));
    assert_eq!(received[0]["update"]["hops"], 1);
    assert_eq!(received[1]["root"], json!(root));
    assert_eq!(received[1]["update"]["from_workspace"], "other");
    assert_eq!(received[1]["update"]["from"], "main");
    assert_eq!(
        received[1]["update"]["hops"], 2,
        "hops count across workspaces"
    );
    let oak = seen_of(&driver, "oak");
    assert_eq!(
        echoed_prompt(&oak),
        "message from main in other (a session of another workspace):\n\nback at you"
    );

    // Every workspace's sessions, from an agent.
    let (_, notifications) = client.turn(raw(root, "main", "[list *]\n[list other]"));
    let text = texts(&updates(&notifications));
    let all = text
        .lines()
        .find(|l| l.starts_with("MCP:list_sessions:") && l.contains("workspace other"))
        .unwrap();
    assert!(all.contains(&format!("workspace {root} ({root})")), "{all}");
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("MCP:list_sessions:"))
        .collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[1].starts_with("MCP:list_sessions:workspace other ("),
        "{text}"
    );
    assert!(!lines[1].contains("(you)"), "{text}");
}

#[test]
fn messages_to_oneself_or_nobody_or_too_long_are_refused() {
    let fixture = Fixture::new("m-refused");
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let (_, notifications) = client.turn(raw(root, "main", "[tell main] hello me"));
    let answer = mcp_answer(&updates(&notifications), "send_message");
    assert!(answer.starts_with("MCP_ERROR:send_message:"), "{answer}");
    assert!(
        answer.contains("cannot send a message to itself"),
        "{answer}"
    );
    let (_, notifications) = client.turn(raw(root, "main", "[tell elm] hello"));
    assert!(mcp_answer(&updates(&notifications), "send_message").contains("no session elm"));
    let (_, notifications) = client.turn(raw(root, "main", "[tell nowhere/main] hello"));
    assert!(mcp_answer(&updates(&notifications), "send_message").contains("no workspace nowhere"));
    let tell = |message: String| json!({ "root": root, "session": "oak", "from": "main", "message": message });
    let refused = client.call_raw("dev/session/tell", tell("x".repeat(600 * 1024)));
    let error = refused["error"]["message"].as_str().unwrap();
    assert!(error.contains("over the limit of 524288"), "{error}");
    let refused = client.call_raw("dev/session/tell", tell("  ".into()));
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("empty")
    );
    let held_nothing = client.call(
        "dev/session/messages",
        json!({ "root": root, "session": "oak" }),
    );
    assert_eq!(held_nothing, json!({ "held": [], "drafts": [] }));
}

#[test]
fn a_message_steers_an_agent_that_takes_a_second_prompt() {
    let fixture = Fixture::with_env(
        "m-psteer",
        " --prompt-steering",
        &[("DEV_AGENT_STEERING", "prompt")],
    );
    let root = fixture.root();
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    let mut oak = fixture.client();
    let busy = oak.send("dev/send", raw(root, "oak", "busy\n[linger]"));
    oak.update(|u| {
        u["kind"] == "message" && u["text"].as_str().is_some_and(|t| t.starts_with("ECHO:"))
    });

    let (_, notifications) = client.turn(raw(root, "main", "[tell oak] look at the parser"));
    let sent = updates(&notifications)
        .into_iter()
        .find(|u| u["kind"] == "message_sent")
        .unwrap();
    assert_eq!(sent["delivery"], "steered");
    let received = oak.update(|u| u["kind"] == "message_received");
    assert_eq!(received["delivery"], "steered");
    assert_eq!(received["hops"], 1);
    let steered = oak.update(|u| u["kind"] == "steered");
    assert_eq!(steered["from"], "main");
    oak.update(|u| u["kind"] == "message" && u["text"].as_str().unwrap().contains("STEERED:"));
    let permission = oak.permission();
    oak.allow(&permission);
    assert_eq!(oak.response(busy)["result"]["stop_reason"], "end_turn");
    assert_eq!(
        oak.started_notes(),
        [json!("busy\n[linger]")],
        "no turn of its own"
    );
    assert_eq!(entry(&mut client, root, "oak")["turns"], 1);
}
