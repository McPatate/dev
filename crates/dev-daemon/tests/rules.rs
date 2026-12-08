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
