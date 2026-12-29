//! The daemon's own "always allow" option and the rules it makes.

use serde_json::{Value, json};

mod common;

use common::*;

/// A `[perm …]` line of the fake agent.
fn perm(id: &str, tool: &str, kind: &str, input: Value, options: &[&str]) -> String {
    let spec = json!({ "id": id, "tool": tool, "kind": kind, "input": input, "options": options });
    format!("[perm {spec}]")
}

fn bash(id: &str, command: &str, options: &[&str]) -> String {
    perm(
        id,
        "Bash",
        "execute",
        json!({ "command": command }),
        options,
    )
}

const ASK: &[&str] = &["allow_once", "reject_once"];

/// Runs a raw turn of `lines`, answering each `[perm]` permission with what
/// `pick` says of it (the fake agent's own with allow); returns the
/// permissions asked and the turn's updates.
fn run(
    fixture: &Fixture,
    lines: &[String],
    pick: impl Fn(&Value) -> String,
) -> (Vec<Value>, Vec<Value>) {
    let mut client = fixture.client();
    let note = lines.join("\n");
    let send = client.send(
        "dev/send",
        json!({ "root": fixture.root(), "raw": true, "note": note }),
    );
    let mut asked = Vec::new();
    let mut seen = Vec::new();
    loop {
        let message = client.read();
        if message["id"] == send && message.get("method").is_none() {
            assert_eq!(message["result"]["stop_reason"], "end_turn", "{message}");
            return (asked, updates(&seen));
        }
        if message["method"] == "dev/permission" {
            let permission = message["params"].clone();
            let option = if permission["tool_call_id"] == "call-1" {
                "allow".to_owned()
            } else {
                asked.push(permission.clone());
                pick(&permission)
            };
            client.send(
                "dev/permissionReply",
                json!({
                    "root": permission["root"], "id": permission["id"], "option_id": option,
                }),
            );
        }
        seen.push(message);
    }
}

fn answers(updates: &[Value]) -> Vec<String> {
    let text: String = updates
        .iter()
        .filter(|u| u["kind"] == "message")
        .filter_map(|u| u["text"].as_str())
        .collect();
    text.lines()
        .filter_map(|l| l.strip_prefix("PERM:"))
        .map(str::to_owned)
        .collect()
}

fn notes(updates: &[Value]) -> Vec<String> {
    updates
        .iter()
        .filter(|u| u["kind"] == "note")
        .map(|u| u["text"].as_str().unwrap().to_owned())
        .collect()
}

fn ids(permission: &Value) -> Vec<&str> {
    permission["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect()
}

#[test]
fn always_allow_is_offered_when_missing_and_its_rule_answers_the_same_request() {
    let mut fixture = Fixture::with_agent("r-rules", " --no-steering");
    let root = fixture.root().to_owned();
    let edit = |id: &str, path: &str| perm(id, "Edit", "edit", json!({ "file_path": path }), ASK);
    let (asked, updates) = run(
        &fixture,
        &[
            bash("a", "cargo test", ASK),
            bash(
                "b",
                "cargo test",
                &["allow_once", "allow_always", "reject_once"],
            ),
            edit("c", "/x/a.rs"),
        ],
        |p| match p["tool_call_id"].as_str() {
            Some("b") => "once".into(),
            _ => "dev:always".into(),
        },
    );
    assert_eq!(ids(&asked[0]), ["once", "reject", "dev:always"]);
    assert_eq!(
        asked[0]["options"][2],
        json!({
            "id": "dev:always",
            "name": "Always allow Bash: cargo test (in this workspace, for custom)",
            "kind": "allow_always",
            "dev_rule": { "tool": "Bash", "command": "cargo test" },
        })
    );
    assert_eq!(
        ids(&asked[1]),
        ["once", "always", "reject"],
        "the agent's own is kept"
    );
    assert_eq!(answers(&updates), ["a:once", "b:once", "c:once"]);
    assert_eq!(
        notes(&updates),
        [
            "always allowed from now on: Bash: cargo test",
            "always allowed from now on: Edit: /x/a.rs",
        ]
    );

    // The same requests are answered; another command or path, or a request
    // without an allow option, is asked.
    let lines = [
        bash("a2", "cargo test", ASK),
        bash("d", "cargo test --release", ASK),
        edit("e", "/x/a.rs"),
        edit("f", "/x/b.rs"),
        bash("g", "cargo test", &["reject_once"]),
    ];
    let (asked, updates) = run(&fixture, &lines, |_| "reject".into());
    let titles: Vec<&str> = asked
        .iter()
        .map(|p| p["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["d", "f", "g"]);
    assert_eq!(
        ids(&asked[2]),
        ["reject"],
        "nothing offered without allow once"
    );
    assert_eq!(
        answers(&updates),
        ["a2:once", "d:reject", "e:once", "f:reject", "g:reject"]
    );
    assert_eq!(
        notes(&updates),
        [
            "allowed by rule: Bash: cargo test",
            "allowed by rule: Edit: /x/a.rs",
        ]
    );

    let mut client = fixture.client();
    let rules = client.call("dev/rules", json!({ "root": root }))["rules"].clone();
    assert_eq!(rules.as_array().unwrap().len(), 2, "{rules}");
    assert_eq!(rules[0]["description"], "Bash: cargo test");
    assert_eq!(rules[0]["agent"], "custom");
    assert_eq!(rules[1]["path"], "/x/a.rs");

    // Kept across a restart; removed, the request is asked again.
    drop(client);
    fixture.restart(false);
    let (asked, _) = run(&fixture, &[bash("h", "cargo test", ASK)], |_| "once".into());
    assert!(asked.is_empty());
    let mut client = fixture.client();
    let id = rules[0]["id"].clone();
    client.call("dev/rules/remove", json!({ "root": root, "id": id }));
    let missing = client.call_raw("dev/rules/remove", json!({ "root": root, "id": id }));
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no rule")
    );
    let (asked, _) = run(&fixture, &[bash("i", "cargo test", ASK)], |_| "once".into());
    assert_eq!(asked.len(), 1);
    let refused = client.call_raw("dev/rules/clear", json!({ "root": root }));
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("confirm")
    );
    let cleared = client.call("dev/rules/clear", json!({ "root": root, "confirm": true }));
    assert_eq!(cleared["removed"], 1);
    assert_eq!(
        client.call("dev/rules", json!({ "root": root }))["rules"],
        json!([])
    );
}

/// A request as Antigravity (`agy acp` 1.5.26) sends it: no tool name in
/// `_meta`, its own input keys, options `allow` / `deny` of the ACP kinds
/// `allow_once` / `reject_once` and no always-allow of its own.
fn agy(id: &str, kind: &str, input: Value, locations: &[&str]) -> String {
    let spec = json!({
        "id": id, "kind": kind, "input": input, "locations": locations,
        "options": ["allow_once", "reject_once"],
        "ids": { "allow_once": "allow", "reject_once": "deny" },
    });
    format!("[perm {spec}]")
}

#[test]
fn antigravity_requests_get_the_daemons_always_allow() {
    let fixture = Fixture::with_agent("r-agy", " --no-steering");
    let run_command = |id: &str, command: &str| {
        let input = json!({ "CommandLine": command, "WaitMsBeforeAsync": 5000, "toolSummary": "Echo greeting output" });
        agy(id, "execute", input, &[])
    };
    let write_file = |id: &str, path: &str| {
        let input = json!({ "Content": "hi\n", "Overwrite": true, "Path": path });
        agy(id, "edit", input, &[path])
    };
    let (asked, updates) = run(
        &fixture,
        &[run_command("a", "echo hi"), write_file("b", "/r/a.txt")],
        |_| "dev:always".into(),
    );
    assert_eq!(ids(&asked[0]), ["allow", "deny", "dev:always"]);
    assert_eq!(
        asked[0]["options"][2]["dev_rule"],
        json!({ "tool": "execute", "command": "echo hi" })
    );
    assert_eq!(asked[0]["command"], "echo hi");
    assert_eq!(asked[0]["kind"], "execute");
    assert_eq!(asked[0]["description"], Value::Null, "agy says toolSummary");
    assert_eq!(asked[0]["input"]["CommandLine"], "echo hi");
    assert_eq!(ids(&asked[1]), ["allow", "deny", "dev:always"]);
    assert_eq!(asked[1]["path"], "/r/a.txt");
    // Answered with the request's own allow-once option, whatever its id.
    assert_eq!(answers(&updates), ["a:allow", "b:allow"]);

    let (asked, updates) = run(
        &fixture,
        &[
            run_command("c", "echo hi"),
            run_command("d", "echo bye"),
            write_file("e", "/r/a.txt"),
        ],
        |_| "deny".into(),
    );
    let asked: Vec<&str> = asked
        .iter()
        .map(|p| p["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(asked, ["d"]);
    assert_eq!(answers(&updates), ["c:allow", "d:deny", "e:allow"]);
    let allowed: Vec<(Value, Value)> = updates
        .iter()
        .filter(|u| u["kind"] == "note")
        .map(|u| (u["rule"].clone(), u["description"].clone()))
        .collect();
    assert_eq!(
        allowed,
        [
            (json!(1), json!("execute: echo hi")),
            (json!(2), json!("edit: /r/a.txt")),
        ]
    );
}

#[test]
fn a_permission_request_carries_what_a_faithful_prompt_shows_bounded() {
    let fixture = Fixture::with_agent("r-payload", " --no-steering");
    let big = "x".repeat(20_000);
    let spec = json!({
        "id": "a", "tool": "Bash", "kind": "execute",
        "input": { "command": "ls -la", "description": "List the files", "blob": big },
        "content": "Runs ls", "locations": ["/r/src"],
        "options": ["allow_once", "reject_once"],
    });
    // A shell call whose command is no string: never a rule.
    let unnarrowed = perm(
        "b",
        "Terminal",
        "execute",
        json!({ "script": "rm -rf /tmp/x" }),
        ASK,
    );
    let (asked, _) = run(&fixture, &[format!("[perm {spec}]"), unnarrowed], |_| {
        "reject".into()
    });
    let asked_a = &asked[0];
    assert_eq!(asked_a["tool_name"], "Bash");
    assert_eq!(asked_a["kind"], "execute");
    assert_eq!(asked_a["command"], "ls -la");
    assert_eq!(asked_a["description"], "List the files");
    assert_eq!(asked_a["locations"], json!([{ "path": "/r/src" }]));
    assert_eq!(
        asked_a["content"],
        json!([{ "type": "content", "content": { "type": "text", "text": "Runs ls" } }])
    );
    assert_eq!(asked_a["input"]["command"], "ls -la");
    let blob = asked_a["input"]["blob"].as_str().unwrap();
    assert!(
        blob.ends_with("…[truncated 16000 chars]"),
        "{}",
        &blob[3990..]
    );
    assert_eq!(asked_a["truncated"], true);
    assert!(asked_a.to_string().len() < 8_000);
    assert_eq!(ids(&asked[1]), ["once", "reject"], "nothing to narrow to");
    assert_eq!(asked[1].get("command"), None);
}

#[test]
fn form_replays_and_only_an_explicit_answer_resumes_the_turn() {
    let fixture = Fixture::with_env("r-form", " --config", &[("DEV_AGENT_APPROVALS", "1")]);
    let mut client = fixture.client();
    let root = fixture.root();
    client.turn(json!({"root":root,"raw":true,"note":"start"}));
    client.call(
        "dev/setConfig",
        json!({"root":root,"id":"approvals","value":"all"}),
    );
    let send = client.send(
        "dev/send",
        json!({"root":root,"raw":true,"note":"[question]"}),
    );
    let mut seen = Vec::new();
    let mut answered = false;
    loop {
        let msg = client.read();
        if msg["id"] == send && msg.get("method").is_none() {
            assert!(answered, "{msg}");
            break;
        }
        if msg["method"] == "dev/permission" {
            let p = &msg["params"];
            let mut reply = json!({"root":root,"id":p["id"],"option_id":"allow"});
            if let Some(form) = p.get("form") {
                assert_eq!(
                    form["properties"]["question_0"]["oneOf"][0]["const"],
                    "peach"
                );
                let mut other = fixture.client();
                assert!(other.call_raw("dev/permissionReply", reply)["error"].is_object());
                let replay = other.call_raw("dev/subscribe", json!({"root":root}));
                assert_eq!(replay["result"]["permissions"][0], *p);
                reply = json!({"root":root,"id":p["id"],"answer":{"action":"accept","content":{"question_0":"mint"}}});
                other.call("dev/permissionReply", reply.clone());
                assert!(other.call_raw("dev/permissionReply", reply)["error"].is_object());
                answered = true;
                continue;
            }
            client.send("dev/permissionReply", reply);
        }
        seen.push(msg);
    }
    assert!(seen.iter().any(|m| m["method"] == "dev/questionDone"));
    assert!(updates(&seen).iter().any(|u| {
        u["text"]
            .as_str()
            .is_some_and(|s| s.contains("ANSWER:") && s.contains("mint"))
    }));
}
