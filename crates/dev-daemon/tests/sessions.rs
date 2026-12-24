//! Several sessions per context: `dev/session/*`, the `session` param of the
//! per-conversation methods, and what the sessions share.

use serde_json::{Value, json};

mod common;

use common::*;

fn create(client: &mut Client, root: &str, mut params: Value) -> Value {
    params["root"] = root.into();
    client.call("dev/session/create", params)
}

fn sessions(client: &mut Client, root: &str) -> Vec<Value> {
    let listed = client.call("dev/session/list", json!({ "root": root }));
    listed["sessions"].as_array().unwrap().clone()
}

fn names(sessions: &[Value]) -> Vec<&str> {
    sessions
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect()
}

fn session<'a>(sessions: &'a [Value], name: &str) -> &'a Value {
    sessions
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no session {name} in {sessions:?}"))
}

fn raw(root: &str, session: &str, note: &str) -> Value {
    json!({ "root": root, "session": session, "raw": true, "note": note })
}

/// Runs a raw turn in `session`, allowing its permission; returns its updates.
fn turn(fixture: &Fixture, session: &str, note: &str) -> Vec<Value> {
    let (response, notifications) = fixture.client().turn(raw(fixture.root(), session, note));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    for notification in &notifications {
        if matches!(
            notification["method"].as_str(),
            Some("dev/update" | "dev/permission")
        ) {
            assert_eq!(notification["params"]["session"], session, "{notification}");
        }
    }
    updates(&notifications)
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

fn error(response: &Value) -> String {
    response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error: {response}"))
        .to_owned()
}

fn top_root(client: &mut Client) -> Value {
    client.call("dev/top", json!({}))["roots"][0].clone()
}

#[test]
fn main_is_as_it_was_for_a_client_that_names_no_session() {
    let fixture = Fixture::new("s-main");
    let root = fixture.root();
    let mut client = fixture.client();
    let (response, notifications) = client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let told: Vec<&Value> = notifications
        .iter()
        .filter(|n| matches!(n["method"].as_str(), Some("dev/update" | "dev/permission")))
        .collect();
    assert!(told.iter().any(|n| n["method"] == "dev/permission"));
    assert!(told.iter().all(|n| n["params"]["session"] == "main"));
    // A context with no session but main tells no list of sessions.
    assert!(
        notifications
            .iter()
            .all(|n| n["method"] != "dev/sessions/changed")
    );

    let mut subscribed = client.call("dev/subscribe", json!({ "root": root }));
    // When its turn ended is a time.
    assert!(subscribed["sessions"][0]["ended"].as_u64().is_some());
    subscribed["sessions"][0]
        .as_object_mut()
        .unwrap()
        .remove("ended");
    assert_eq!(
        subscribed["sessions"],
        json!([{
            "name": "main", "id": "main", "agent": "custom", "state": "idle", "turns": 1,
            "queued": 0, "subagents": [], "tree": root, "unread": true,
        }])
    );
    let roots = client.call("dev/roots", json!({}));
    assert!(roots["roots"][0].get("sessions").is_none(), "{roots}");
    assert_eq!(names(&sessions(&mut client, root)), ["main"]);

    let refused = client.call_raw("dev/send", raw(root, "oak", "x"));
    assert!(error(&refused).contains("no session oak"), "{refused}");
}

#[test]
fn sessions_run_at_once_with_their_own_queues_permissions_and_cancels() {
    let fixture = Fixture::without_steering("s-concur");
    let root = fixture.root();
    let mut setup = fixture.client();
    let oak = create(&mut setup, root, json!({ "mode": "blank" }));
    assert_eq!(
        oak,
        json!({
            "name": "oak", "id": "1", "agent": null, "state": "idle", "turns": 0,
            "queued": 0, "subagents": [], "created": oak["created"],
            "origin": { "how": "blank" },
        })
    );
    let replay = setup.call("dev/subscribe", json!({ "root": root, "session": "oak" }));
    assert_eq!(replay["events"], json!([]), "a blank session starts empty");

    let (mut main, mut side) = (fixture.client(), fixture.client());
    let first = main.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "first" }),
    );
    let main_permission = main.permission();
    let second = side.send("dev/send", raw(root, "oak", "second"));
    let oak_permission = side.permission();
    assert_eq!(main_permission["session"], "main");
    assert_eq!(oak_permission["session"], "oak");
    // Each session counts its own permissions.
    assert_eq!(main_permission["id"], oak_permission["id"]);

    let third = side.send("dev/send", raw(root, "oak", "third"));
    let queued = side.find(|m| m["params"]["update"]["kind"] == "queued")["params"].clone();
    assert_eq!(queued["session"], "oak");
    let listed = sessions(&mut setup, root);
    let states: Vec<(&Value, &Value)> =
        listed.iter().map(|s| (&s["state"], &s["queued"])).collect();
    assert_eq!(
        states,
        [
            (&json!("waiting"), &json!(0)),
            (&json!("waiting"), &json!(1))
        ]
    );

    // Cancelling main cancels its permission only.
    let cancel = main.send("dev/cancel", json!({ "root": root }));
    main.response(cancel);
    assert_eq!(main.response(first)["result"]["stop_reason"], "end_turn");
    main.update(|u| u["text"] == "\nPERMISSION:cancelled");
    let listed = sessions(&mut setup, root);
    assert_eq!(session(&listed, "main")["state"], "idle");
    assert_eq!(session(&listed, "oak")["state"], "waiting");

    side.allow(&oak_permission);
    assert_eq!(side.response(second)["result"]["stop_reason"], "end_turn");
    let permission = side.permission();
    assert_eq!(permission["session"], "oak");
    side.allow(&permission);
    assert_eq!(side.response(third)["result"]["stop_reason"], "end_turn");
    let oak_events = setup.call("dev/subscribe", json!({ "root": root, "session": "oak" }));
    let notes: Vec<&Value> = oak_events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "turn_started")
        .map(|e| &e["note"])
        .collect();
    assert_eq!(notes, [&json!("second"), &json!("third")]);
    let listed = sessions(&mut setup, root);
    assert_eq!(session(&listed, "oak")["agent"], "custom");
    assert_eq!(session(&listed, "oak")["turns"], 2);
    assert_eq!(session(&listed, "main")["turns"], 1);
}

#[test]
fn a_session_not_started_has_the_options_its_agent_listed_elsewhere() {
    let fixture = Fixture::with_agent("s-options", " --config");
    let root = fixture.root();
    turn(&fixture, "main", "first");

    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank", "name": "oak" }));
    let params = json!({ "root": root, "session": "oak" });
    // It starts with the agent of the workspace's conversation.
    let listed = sessions(&mut client, root);
    assert_eq!(session(&listed, "oak")["agent"], "custom");
    let subscribed = client.call("dev/subscribe", params.clone());
    let config = match &subscribed["session"]["config"] {
        Value::Null => subscribed["config"].clone(),
        config => config.clone(),
    };
    let ids: Vec<&str> = config
        .as_array()
        .unwrap_or_else(|| panic!("{subscribed}"))
        .iter()
        .filter_map(|option| option["id"].as_str())
        .collect();
    assert_eq!(ids, ["model", "effort", "mode"]);

    // A directory only looked at shows them too, and keeps no conversation for it.
    let other = fixture.dir.join("elsewhere");
    std::fs::create_dir(&other).unwrap();
    let stored = || {
        std::fs::read_dir(fixture.dir.join("sessions"))
            .unwrap()
            .count()
    };
    let before = stored();
    let looked = client.call("dev/subscribe", json!({ "root": other }));
    assert_eq!(looked["config"][0]["id"], "model", "{looked}");
    assert_eq!(stored(), before, "nothing stored for it");

    // A value is taken among those listed, before any agent runs there.
    let set = |client: &mut Client, value: &str| {
        let id = client.send(
            "dev/setConfig",
            json!({ "root": root, "session": "oak", "id": "model", "value": value }),
        );
        client.response(id)
    };
    assert!(
        set(&mut client, "nope")["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown value")
    );
    assert_eq!(set(&mut client, "opus")["result"], json!({}));
    let subscribed = client.call("dev/subscribe", params);
    let config = match &subscribed["session"]["config"] {
        Value::Null => subscribed["config"].clone(),
        config => config.clone(),
    };
    assert_eq!(config[0]["value"], "opus", "{subscribed}");

    // Where no agent ran yet, they are those of the agent the client says its first prompt
    // goes to: one that listed none anywhere has none to show, and an agent the daemon does
    // not know is not heard.
    let config_of = |client: &mut Client, agent: &str| {
        client.call("dev/subscribe", json!({ "root": other, "agent": agent }))["config"].clone()
    };
    assert_eq!(config_of(&mut client, "nope")[0]["id"], "model");
    assert_eq!(config_of(&mut client, "opencode"), Value::Null);
    assert_eq!(config_of(&mut client, "custom")[0]["id"], "model");
}

#[test]
fn a_large_context_is_not_forked_whole() {
    let mut fixture = Fixture::with_agent("s-large", " --fork --resume");
    let config = "[compaction]\nfork_threshold = 500\n";
    std::fs::write(fixture.dir.join("config.toml"), config).unwrap();
    fixture.restart(false);
    let root = fixture.root().to_owned();
    turn(&fixture, "main", "first");

    let mut client = fixture.client();
    let oak = create(&mut client, &root, json!({}));
    assert_eq!(oak["origin"]["from"], "main");
    assert_eq!(oak["origin"]["how"], "as_is", "{oak}");
    let side = turn(&fixture, "oak", "side question");
    assert!(thought(&side).ends_with("(new)"), "{side:?}");
}

#[test]
fn a_fork_is_native_when_the_agent_forks() {
    let fixture = Fixture::with_agent("s-native", " --fork --resume");
    let root = fixture.root();
    let first = turn(&fixture, "main", "first");
    let source = thought(&first);
    let source = source
        .strip_prefix("thinking in ")
        .and_then(|rest| rest.strip_suffix(" (new)"))
        .unwrap_or_else(|| panic!("{source}"));

    let mut client = fixture.client();
    let oak = create(&mut client, root, json!({}));
    assert_eq!(oak["origin"], json!({ "from": "main", "how": "native" }));
    assert_eq!(oak["agent"], "custom");
    let replay = client.call("dev/subscribe", json!({ "root": root, "session": "oak" }));
    let events = replay["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{replay}");
    assert_eq!(events[0]["kind"], "note");
    assert_eq!(
        events[0]["fork"],
        json!({ "from": "main", "how": "native" })
    );

    let side = turn(&fixture, "oak", "side question");
    assert_eq!(echoed_prompt(&side), "side question", "no handover");
    let forked = thought(&side);
    assert!(forked.starts_with("thinking in fake-fork-"), "{forked}");
    assert!(
        forked.ends_with(&format!("(forked from {source})")),
        "{forked}"
    );

    let main = client.call("dev/subscribe", json!({ "root": root }));
    let kinds: Vec<&str> = main["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(!kinds.contains(&"note"), "{kinds:?}");
}

#[test]
fn a_fork_mid_turn_renders_the_source_and_leaves_it_be() {
    let fixture = Fixture::with_agent("s-mid", " --fork --no-steering");
    let root = fixture.root();
    let mut main = fixture.client();
    let first = main.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "look at the parser" }),
    );
    let permission = main.permission();
    let mut other = fixture.client();
    let pid = top_root(&mut other)["pid"].clone();
    assert!(pid.is_u64(), "{pid}");
    let before = other.call("dev/subscribe", json!({ "root": root }))["events"].clone();

    let oak = create(&mut other, root, json!({ "source": "main" }));
    assert_eq!(oak["agent"], "custom", "the source's agent");
    assert_eq!(oak["origin"]["from"], "main");
    assert_eq!(oak["origin"]["how"], "as_is");
    assert!(oak["origin"]["tokens"].as_u64().unwrap() > 0, "{oak}");
    let note =
        other.call("dev/subscribe", json!({ "root": root, "session": "oak" }))["events"][0].clone();
    assert_eq!(note["fork"], oak["origin"]);

    // The source goes on as it was: same agent, same permission, nothing logged.
    let source = other.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(source["session"]["state"], "working");
    assert_eq!(source["permissions"].as_array().unwrap().len(), 1);
    assert_eq!(source["events"], before);
    assert_eq!(top_root(&mut other)["pid"], pid);

    let side = turn(&fixture, "oak", "a side question");
    let prompt = echoed_prompt(&side);
    assert!(
        prompt.starts_with(
            "<conversation_so_far>\nThis conversation was forked from the session \"main\""
        ),
        "{prompt}"
    );
    assert!(prompt.contains("User: look at the parser"), "{prompt}");
    assert!(
        prompt.ends_with("</conversation_so_far>\n\na side question"),
        "{prompt}"
    );
    assert_eq!(echoed_prompt(&turn(&fixture, "oak", "again")), "again");

    main.allow(&permission);
    assert_eq!(main.response(first)["result"]["stop_reason"], "end_turn");
    assert_eq!(top_root(&mut other)["pid"], pid);
    let compacted = main
        .seen
        .iter()
        .any(|m| m["params"]["update"]["kind"] == "compaction");
    assert!(!compacted);
}

#[test]
fn sessions_are_renamed_closed_opened_and_deleted_by_the_rules() {
    let fixture = Fixture::without_steering("s-rules");
    let root = fixture.root();
    let mut client = fixture.client();
    let scratch = create(
        &mut client,
        root,
        json!({ "mode": "blank", "name": "scratch" }),
    );
    assert_eq!(scratch["name"], "scratch");
    assert_eq!(
        create(&mut client, root, json!({ "mode": "blank" }))["name"],
        "oak"
    );
    for (name, why) in [
        ("oak", "named oak already"),
        ("main", "main is the name"),
        ("a b", "no whitespace"),
        ("a/b", "no whitespace nor /"),
    ] {
        let params = json!({ "root": root, "mode": "blank", "name": name });
        let refused = client.call_raw("dev/session/create", params);
        assert!(error(&refused).contains(why), "{name}: {refused}");
    }
    let rename = |client: &mut Client, from: &str, to: &str| {
        client.call_raw(
            "dev/session/rename",
            json!({ "root": root, "session": from, "name": to }),
        )
    };
    assert!(error(&rename(&mut client, "main", "x")).contains("cannot be renamed"));
    assert!(error(&rename(&mut client, "oak", "scratch")).contains("already"));
    assert!(error(&rename(&mut client, "oak", "main")).contains("main is the name"));
    assert_eq!(rename(&mut client, "oak", "fir")["result"], json!({}));
    assert_eq!(
        names(&sessions(&mut client, root)),
        ["main", "scratch", "fir"]
    );
    let local = |client: &mut Client| {
        let contexts = client.call("dev/contexts", json!({}))["contexts"].clone();
        let local = contexts
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["path"] == root);
        local.cloned().unwrap_or_else(|| panic!("{contexts}"))
    };
    assert_eq!(local(&mut client)["sessions"], 3);

    turn(&fixture, "fir", "hi");
    let running = |client: &mut Client| {
        let top = top_root(client);
        let fir = session(top["sessions"].as_array().unwrap(), "fir").clone();
        fir["pid"].is_u64()
    };
    assert!(running(&mut client));
    let close = |client: &mut Client, session: &str, force: bool| {
        client.call_raw(
            "dev/session/close",
            json!({ "root": root, "session": session, "force": force }),
        )
    };
    assert!(error(&close(&mut client, "main", false)).contains("cannot be closed"));

    // A session at work is closed or deleted only by force.
    let mut busy = fixture.client();
    let send = busy.send("dev/send", raw(root, "fir", "busy"));
    busy.permission();
    assert!(error(&close(&mut client, "fir", false)).contains("turn is running"));
    let delete = json!({ "root": root, "session": "fir", "confirm": true });
    let refused = client.call_raw("dev/session/delete", delete.clone());
    assert!(error(&refused).contains("turn is running"), "{refused}");
    assert_eq!(close(&mut client, "fir", true)["result"], json!({}));
    busy.response(send);
    assert_eq!(
        session(&sessions(&mut client, root), "fir")["state"],
        "closed"
    );
    assert!(!running(&mut client));

    // Reading it does not open it; opening it or sending to it does.
    client.call("dev/subscribe", json!({ "root": root, "session": "fir" }));
    assert_eq!(
        session(&sessions(&mut client, root), "fir")["state"],
        "closed"
    );
    let opened = client.call(
        "dev/session/open",
        json!({ "root": root, "session": "fir" }),
    );
    assert_eq!(opened["state"], "idle");
    assert_eq!(close(&mut client, "fir", false)["result"], json!({}));
    turn(&fixture, "fir", "back");
    let fir = session(&sessions(&mut client, root), "fir").clone();
    assert_eq!((&fir["state"], &fir["turns"]), (&json!("idle"), &json!(2)));

    let unconfirmed = json!({ "root": root, "session": "fir" });
    let refused = client.call_raw("dev/session/delete", unconfirmed);
    assert!(error(&refused).contains("confirm: true"), "{refused}");
    let main = json!({ "root": root, "session": "main", "confirm": true });
    assert!(error(&client.call_raw("dev/session/delete", main)).contains("cannot be deleted"));
    assert_eq!(client.call("dev/session/delete", delete), json!({}));
    assert_eq!(names(&sessions(&mut client, root)), ["main", "scratch"]);
    let stored: Vec<std::path::PathBuf> = std::fs::read_dir(fixture.dir.join("sessions"))
        .unwrap()
        .flatten()
        .flat_map(|root| std::fs::read_dir(root.path().join("sessions")).unwrap())
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(stored.len(), 1, "only scratch is left: {stored:?}");
    // Its transcript is archived, under the id it had.
    // It is compressed after the answer: a `.tmp` beside the transcript until then.
    let archives = || -> Vec<String> {
        std::fs::read_dir(fixture.dir.join("archives"))
            .unwrap()
            .flatten()
            .flat_map(|root| std::fs::read_dir(root.path()).unwrap())
            .flatten()
            .flat_map(|session| std::fs::read_dir(session.path()).unwrap())
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut archived = archives();
    while (archived.len() != 1 || !archived[0].ends_with(".jsonl.gz"))
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
        archived = archives();
    }
    assert_eq!(archived.len(), 1, "{archived:?}");
    assert!(
        archived[0].starts_with("transcript-") && archived[0].ends_with(".jsonl.gz"),
        "{archived:?}"
    );
    assert_eq!(local(&mut client)["sessions"], 2);
    let refused = client.call_raw("dev/send", raw(root, "fir", "x"));
    assert!(error(&refused).contains("no session fir"));
}

#[test]
fn an_archived_conversation_is_listed_read_and_gone_on_from() {
    let fixture = Fixture::with_agent("s-archive", " --no-steering");
    let root = fixture.root();
    let mut client = fixture.client();
    let oak = create(&mut client, root, json!({ "mode": "blank", "name": "oak" }));
    let id = oak["id"].as_str().unwrap().to_owned();
    turn(&fixture, "oak", "look at the parser");
    let delete = json!({ "root": root, "session": "oak", "confirm": true });
    assert_eq!(client.call("dev/session/delete", delete), json!({}));
    // Main had two conversations, the first one reset.
    turn(&fixture, "main", "the first conversation");
    client.call("dev/reset", json!({ "root": root }));
    turn(&fixture, "main", "the second conversation");
    client.call("dev/reset", json!({ "root": root }));

    let listed = client.call("dev/archives", json!({}));
    let listed = listed["archives"].as_array().unwrap();
    let of = |session: &str| {
        listed
            .iter()
            .find(|archive| archive["session"] == session)
            .unwrap_or_else(|| panic!("no archive of {session}: {listed:?}"))
    };
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(of(&id)["root"], root);
    assert_eq!(of(&id)["title"], "look at the parser");
    assert_eq!(of(&id)["files"], 1);
    assert!(of(&id).get("live").is_none(), "{listed:?}");
    assert_eq!(of("main")["title"], "the first conversation");
    assert_eq!(of("main")["files"], 2);
    assert_eq!(of("main")["live"], "main");

    let read = client.call("dev/archive/read", json!({ "root": root, "session": id }));
    let prompts = |read: &Value| -> Vec<String> {
        read["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|update| update["kind"] == "turn_started")
            .map(|update| update["note"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(prompts(&read), ["look at the parser"]);
    assert_eq!(read["earlier"], false);
    let read = client.call("dev/archive/read", json!({ "root": root }));
    assert_eq!(
        prompts(&read),
        ["the first conversation", "the second conversation"]
    );
    let none = client.call_raw("dev/archive/read", json!({ "root": root, "session": "9" }));
    assert!(error(&none).contains("hold no conversation"), "{none}");
    let outside = json!({ "root": root, "session": "../main" });
    assert!(error(&client.call_raw("dev/archive/read", outside)).contains("hold no conversation"));

    // A new session goes on from the one that was deleted.
    let elm = create(
        &mut client,
        root,
        json!({ "mode": "archive", "from": root, "source": id, "name": "elm" }),
    );
    assert_eq!(elm["origin"]["archive"], true, "{elm}");
    assert_eq!(elm["origin"]["from"], id);
    let prompt = echoed_prompt(&turn(&fixture, "elm", "go on"));
    assert!(
        prompt.starts_with(
            "<conversation_so_far>\nThis conversation goes on from an earlier one of this user"
        ),
        "{prompt}"
    );
    assert!(prompt.contains("User: look at the parser"), "{prompt}");
    assert!(
        prompt.ends_with("</conversation_so_far>\n\ngo on"),
        "{prompt}"
    );
    // From main's archives, the latest conversation alone.
    let fir = create(
        &mut client,
        root,
        json!({ "mode": "archive", "from": root, "name": "fir" }),
    );
    assert_eq!(fir["origin"]["from"], "main");
    let prompt = echoed_prompt(&turn(&fixture, "fir", "go on"));
    assert!(prompt.contains("User: the second conversation"), "{prompt}");
    assert!(!prompt.contains("the first conversation"), "{prompt}");
    let none = json!({ "root": root, "mode": "archive", "from": root, "source": "9" });
    assert!(error(&client.call_raw("dev/session/create", none)).contains("hold no conversation"));
}

#[test]
fn edits_say_which_session_made_them() {
    let fixture = Fixture::new("s-attrib");
    let root = fixture.root();
    turn(&fixture, "main", "[edit a.rs] from main");
    let mut client = fixture.client();
    create(&mut client, root, json!({ "mode": "blank" }));
    turn(
        &fixture,
        "oak",
        "[edit b.rs] from oak\n[write c.rs] by a shell",
    );
    client.call("dev/review", json!({ "root": root }));
    let origin = |client: &mut Client, path: &str| {
        let file = client.call("dev/reviewFile", json!({ "root": root, "path": path }));
        assert_eq!(file["origins"].as_array().unwrap().len(), 1, "{file}");
        file["origins"][0].clone()
    };
    let main = origin(&mut client, "a.rs");
    assert_eq!(main["tool"], "edit-1-1");
    assert!(main.get("session").is_none(), "{main}");
    let oak = origin(&mut client, "b.rs");
    assert_eq!(
        (&oak["session"], &oak["tool"]),
        (&json!("oak"), &json!("edit-1-1"))
    );
    let shell = origin(&mut client, "c.rs");
    assert_eq!(
        (&shell["session"], &shell["turn"]),
        (&json!("oak"), &json!(1))
    );
    assert!(shell.get("tool").is_none(), "{shell}");
}

#[test]
fn editors_hear_when_the_sessions_change() {
    let fixture = Fixture::without_steering("s-change");
    let root = fixture.root();
    let mut watcher = fixture.client();
    watcher.call("dev/subscribe", json!({ "root": root }));
    let mut other = fixture.client();
    create(&mut other, root, json!({ "mode": "blank" }));
    let changed = |watcher: &mut Client, pred: &dyn Fn(&Value) -> bool| {
        watcher.find(|m| m["method"] == "dev/sessions/changed" && pred(&m["params"]))["params"]
            .clone()
    };
    let created = changed(&mut watcher, &|p| p["event"]["kind"] == "created");
    assert_eq!(
        created["event"],
        json!({ "kind": "created", "session": "oak", "id": "1" })
    );
    assert_eq!(created["root"], root);
    assert_eq!(
        names(created["sessions"].as_array().unwrap()),
        ["main", "oak"]
    );

    let send = other.send("dev/send", raw(root, "oak", "x"));
    let permission = other.permission();
    changed(&mut watcher, &|p| p["sessions"][1]["state"] == "waiting");
    other.allow(&permission);
    other.response(send);
    let idle = changed(&mut watcher, &|p| {
        p["sessions"][1]["state"] == "idle" && p["sessions"][1]["turns"] == 1
    });
    assert!(idle.get("event").is_none(), "{idle}");
    // The watcher is subscribed to main, and hears none of oak's updates.
    assert!(watcher.seen.iter().all(|m| m["method"] != "dev/update"));

    let renamed = json!({ "root": root, "session": "oak", "name": "fir" });
    other.call("dev/session/rename", renamed);
    let event = changed(&mut watcher, &|p| p["event"]["kind"] == "renamed")["event"].clone();
    assert_eq!(
        event,
        json!({ "kind": "renamed", "session": "fir", "id": "1", "from": "oak" })
    );
    other.call(
        "dev/session/close",
        json!({ "root": root, "session": "fir" }),
    );
    let closed = changed(&mut watcher, &|p| p["event"]["kind"] == "closed");
    assert_eq!(closed["sessions"][1]["state"], "closed");
    let delete = json!({ "root": root, "session": "fir", "confirm": true });
    other.call("dev/session/delete", delete);
    let deleted = changed(&mut watcher, &|p| p["event"]["kind"] == "deleted");
    assert_eq!(names(deleted["sessions"].as_array().unwrap()), ["main"]);
}

#[test]
fn a_restart_restores_every_session_without_starting_one() {
    let mut fixture = Fixture::with_agent("s-restar", " --resume");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    turn(&fixture, "main", "main's");
    create(&mut client, &root, json!({ "mode": "blank" }));
    assert!(thought(&turn(&fixture, "oak", "remember me")).ends_with("(new)"));
    create(&mut client, &root, json!({ "mode": "blank" }));
    client.call(
        "dev/session/close",
        json!({ "root": root, "session": "cedar" }),
    );
    drop(client);
    fixture.restart(false);

    let mut client = fixture.client();
    let listed = sessions(&mut client, &root);
    let states: Vec<(&str, &str, u64)> = listed
        .iter()
        .map(|s| {
            let state = s["state"].as_str().unwrap();
            (
                s["name"].as_str().unwrap(),
                state,
                s["turns"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("main", "idle", 1),
            ("oak", "idle", 1),
            ("cedar", "closed", 0)
        ]
    );
    let top = top_root(&mut client);
    assert!(top.get("pid").is_none(), "{top}");
    assert!(
        top["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s.get("pid").is_none())
    );

    // The main session is stored where it always was, as it always was.
    let stored = std::fs::read_dir(fixture.dir.join("sessions"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    let meta: Value =
        serde_json::from_slice(&std::fs::read(stored.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["turns"], 1);
    assert!(
        meta.get("name").is_none() && meta.get("closed").is_none(),
        "{meta}"
    );
    assert!(stored.join("transcript.jsonl").exists());
    assert!(stored.join("sessions/1/meta.json").exists());

    let replay = client.call("dev/subscribe", json!({ "root": root, "session": "oak" }));
    let started = replay["events"][0].clone();
    assert_eq!(started["note"], "remember me", "{replay}");
    assert!(thought(&turn(&fixture, "oak", "again")).ends_with("(resumed)"));
    assert_eq!(
        session(&sessions(&mut client, &root), "cedar")["state"],
        "closed"
    );
}

#[test]
fn a_session_switches_its_agent_on_its_own() {
    let mut fixture = Fixture::with_agent("s-switch", " --resume --no-steering");
    let bin = fixture.dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(fake_agent(), bin.join("pi-acp")).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    fixture.env = vec![
        ("PATH".into(), format!("{}:{path}", bin.display())),
        ("FAKE_AGENT_FLAGS".into(), "--resume --no-steering".into()),
    ];
    fixture.restart(false);
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    turn(&fixture, "main", "main's");
    create(&mut client, &root, json!({ "mode": "blank" }));
    turn(&fixture, "oak", "first");

    let switched = client.call(
        "dev/switch",
        json!({ "root": root, "session": "oak", "agent": "pi" }),
    );
    assert_eq!(
        (&switched["switched"], &switched["from"]),
        (&json!(true), &json!("custom"))
    );
    let second = turn(&fixture, "oak", "second");
    let note = second
        .iter()
        .find(|u| u["handover"]["tokens"].is_u64())
        .expect("no handover note");
    assert_eq!(note["handover"]["agent"], "pi");
    let prompt = echoed_prompt(&second);
    assert!(
        prompt.contains("User: first") && !prompt.contains("main's"),
        "{prompt}"
    );
    assert!(prompt.ends_with("second"), "{prompt}");

    let listed = sessions(&mut client, &root);
    assert_eq!(session(&listed, "oak")["agent"], "pi");
    assert_eq!(session(&listed, "main")["agent"], "custom");
    let main = turn(&fixture, "main", "still main");
    assert_eq!(echoed_prompt(&main), "still main");
}

#[test]
fn a_session_keeps_its_id_across_renames_deletions_and_restarts() {
    let mut fixture = Fixture::without_steering("s-ids");
    let root = fixture.root().to_owned();
    let mut watcher = fixture.client();
    watcher.call("dev/subscribe", json!({ "root": root }));
    let mut client = fixture.client();
    assert_eq!(
        create(&mut client, &root, json!({ "mode": "blank" }))["id"],
        "1"
    );
    let refused = client.call_raw(
        "dev/session/create",
        json!({ "root": root, "mode": "blank", "name": "2" }),
    );
    assert!(error(&refused).contains("not all digits"), "{refused}");
    let cedar = create(&mut client, &root, json!({ "mode": "blank" }));
    assert_eq!(
        (&cedar["name"], &cedar["id"]),
        (&json!("cedar"), &json!("2"))
    );

    // Any `session` param takes the id as well as the name.
    let renamed = json!({ "root": root, "session": "1", "name": "fir" });
    assert_eq!(client.call("dev/session/rename", renamed), json!({}));
    let event =
        watcher.find(|m| m["params"]["event"]["kind"] == "renamed")["params"]["event"].clone();
    assert_eq!(
        event,
        json!({ "kind": "renamed", "session": "fir", "id": "1", "from": "oak" })
    );
    let forked = create(&mut client, &root, json!({ "source": "1", "name": "pine" }));
    assert_eq!(forked["origin"]["from"], "fir");
    let replay = client.call("dev/subscribe", json!({ "root": root, "session": "1" }));
    let ids: Vec<(&Value, &Value)> = replay["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (&s["name"], &s["id"]))
        .collect();
    assert_eq!(
        ids,
        [
            (&json!("main"), &json!("main")),
            (&json!("fir"), &json!("1")),
            (&json!("cedar"), &json!("2")),
            (&json!("pine"), &json!("3")),
        ]
    );
    let delete = json!({ "root": root, "session": "2", "confirm": true });
    assert_eq!(client.call("dev/session/delete", delete), json!({}));
    let deleted = watcher.find(|m| m["params"]["event"]["kind"] == "deleted")["params"].clone();
    assert_eq!(
        deleted["event"],
        json!({ "kind": "deleted", "session": "cedar", "id": "2" })
    );
    // A deleted session's id is never given again, restart or not.
    drop((client, watcher));
    fixture.restart(false);
    let mut client = fixture.client();
    let oak = create(&mut client, &root, json!({ "mode": "blank" }));
    assert_eq!((&oak["name"], &oak["id"]), (&json!("oak"), &json!("4")));

    let listed = sessions(&mut client, &root);
    let ids: Vec<&Value> = listed.iter().map(|s| &s["id"]).collect();
    assert_eq!(ids, [&json!("main"), &json!("1"), &json!("3"), &json!("4")]);
    let roots = client.call("dev/roots", json!({}));
    assert_eq!(roots["roots"][0]["sessions"][1]["id"], "1", "{roots}");
    assert_eq!(top_root(&mut client)["sessions"][1]["id"], "1");
    let opened = client.call("dev/session/open", json!({ "root": root, "session": "1" }));
    assert_eq!(
        (&opened["name"], &opened["id"]),
        (&json!("fir"), &json!("1"))
    );
    let closed = json!({ "root": root, "session": "3" });
    assert_eq!(client.call("dev/session/close", closed), json!({}));
    assert_eq!(
        session(&sessions(&mut client, &root), "pine")["state"],
        "closed"
    );
}

#[test]
fn every_method_says_the_same_of_an_unknown_session() {
    let fixture = Fixture::new("s-unknown");
    let root = fixture.root();
    let mut client = fixture.client();
    let expected = format!("there is no session nope in {root}");
    for (method, extra) in [
        ("dev/session/rename", json!({ "name": "fir" })),
        ("dev/session/close", json!({})),
        ("dev/session/open", json!({})),
        ("dev/session/delete", json!({ "confirm": true })),
        ("dev/session/create", json!({ "source": "nope" })),
        ("dev/subscribe", json!({})),
        ("dev/send", json!({ "raw": true, "note": "x" })),
    ] {
        let mut params = extra;
        params["root"] = root.into();
        if method != "dev/session/create" {
            params["session"] = "nope".into();
        }
        assert_eq!(
            error(&client.call_raw(method, params)),
            expected,
            "{method}"
        );
    }
}

#[test]
fn the_subscribe_result_says_since_when_the_turn_runs() {
    let fixture = Fixture::without_steering("s-since");
    let root = fixture.root();
    let mut busy = fixture.client();
    let send = busy.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "x" }),
    );
    let permission = busy.permission();
    let mut client = fixture.client();
    let replay = client.call("dev/subscribe", json!({ "root": root }));
    let since = &replay["session"]["since"];
    assert!(since.is_u64(), "{replay}");
    assert_eq!(&replay["sessions"][0]["since"], since);
    busy.allow(&permission);
    busy.response(send);
    let replay = client.call("dev/subscribe", json!({ "root": root }));
    assert!(replay["session"].get("since").is_none(), "{replay}");
}

#[test]
fn edits_no_tool_call_accounts_for_name_every_turn_that_may_have_made_them() {
    let fixture = Fixture::without_steering("s-oneof");
    let root = fixture.root();
    let dir = std::path::Path::new(root);
    let mut setup = fixture.client();
    create(&mut setup, root, json!({ "mode": "blank" }));
    let mut oak = fixture.client();
    let oak_send = oak.send("dev/send", raw(root, "oak", "x"));
    let oak_permission = oak.permission();
    // Shell edits, as far as the daemon can tell: no tool call names them.
    std::fs::write(dir.join("alone.rs"), "while oak ran alone\n").unwrap();
    let mut main = fixture.client();
    let main_send = main.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "y" }),
    );
    let main_permission = main.permission();
    std::fs::write(dir.join("both.rs"), "while both ran\n").unwrap();

    let file = |client: &mut Client, path: &str, fresh: bool| {
        let params = json!({ "root": root, "path": path, "fresh": fresh });
        let file = client.call("dev/reviewFile", params);
        assert_eq!(file["origins"].as_array().unwrap().len(), 1, "{file}");
        file["origins"][0].clone()
    };
    let mut reader = fixture.client();
    let pending = file(&mut reader, "both.rs", true);
    let one_of = pending["one_of"]
        .as_array()
        .unwrap_or_else(|| panic!("{pending}"));
    let sessions: Vec<Option<&str>> = one_of.iter().map(|o| o["session"].as_str()).collect();
    assert_eq!(sessions, [None, Some("oak")]);
    assert!(pending.get("session").is_none(), "main first: {pending}");

    main.allow(&main_permission);
    main.response(main_send);
    oak.allow(&oak_permission);
    oak.response(oak_send);
    reader.call("dev/review", json!({ "root": root }));
    // What changed before main's turn started is oak's alone: main was not running.
    let alone = file(&mut reader, "alone.rs", false);
    assert_eq!(
        (&alone["author"], &alone["session"], &alone["turn"]),
        (&json!("agent"), &json!("oak"), &json!(1))
    );
    assert!(alone.get("one_of").is_none(), "{alone}");
    let both = file(&mut reader, "both.rs", false);
    assert!(
        both.get("session").is_none(),
        "main's turn ended first: {both}"
    );
    let one_of: Vec<(Option<&str>, &Value, &Value)> = both["one_of"]
        .as_array()
        .unwrap_or_else(|| panic!("{both}"))
        .iter()
        .map(|o| (o["session"].as_str(), &o["turn"], &o["agent"]))
        .collect();
    assert_eq!(
        one_of,
        [
            (None, &json!(1), &both["agent"]),
            (Some("oak"), &json!(1), &both["agent"])
        ]
    );
}
