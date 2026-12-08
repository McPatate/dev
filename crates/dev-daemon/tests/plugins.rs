//! Plugins declared in dev's config file: their states per harness, the
//! offer to connect one, the connect and the restart it makes, what the user
//! answered kept across daemon restarts.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;

use common::*;

/// A plugin that knows the harnesses `fake` (dev's `custom`, connected once
/// `connect fake` ran) and `claude`; `mode` in its directory makes `list`
/// fail as old hippo binaries do (`usage`), hang (`hang`) or take a second
/// (`slow`).
const PLUGIN: &str = r#"#!/bin/sh
d="$(dirname "$0")"
case "$1" in
list)
  case "$(cat "$d/mode" 2>/dev/null)" in
    hang) echo $$ > "$d/hang.pid"; sleep 60; exit 0;;
    usage) echo "error: unexpected argument '--list' found" >&2; exit 2;;
    slow) sleep 1;;
  esac
  if [ -e "$d/connected" ]; then c=true; else c=false; fi
  printf '{"ok":true,"harnesses":[{"harness":"fake","connected":%s},{"harness":"claude","connected":true}]}\n' "$c"
  ;;
connect)
  shift
  echo "$*" >> "$d/connects"
  if [ "$1" != fake ]; then
    echo '{"ok":false,"error":"no such harness","hint":"try fake"}'
    exit 1
  fi
  touch "$d/connected"
  echo '{"ok":true,"changed":["fake.json"]}'
  ;;
esac
"#;

/// A plugin that supports `claude` alone.
const OTHER: &str = r#"#!/bin/sh
echo '{"ok":true,"harnesses":[{"harness":"claude","connected":false}]}'
"#;

const RESTARTED: &str = "Custom ($DEV_AGENT_CMD) restarted to load fake";

struct Plugins {
    dir: PathBuf,
}

impl Plugins {
    /// Declares `fake` and `other` in the fixture's config file.
    fn declare(fixture: &Fixture) -> Self {
        let dir = fixture.dir.join("plugin");
        std::fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let fake = script("fake", PLUGIN);
        let other = script("other", OTHER);
        let config = format!(
            r#"# kept by `dev plugins`
[plugins.other]
list = "{other}"
connect = "{other}"

[plugins.fake]
list = ["{fake}", "list"]
connect = "{fake} connect {{harness}}"
statusline = "{fake} statusline"
statusline_env = {{ FAKE_PIXEL = "1" }}
statusline_interval = 2.5
connect_args = {{ custom = ["--quiet"] }}
harness_names = {{ custom = "fake" }}
"#,
            fake = fake.display(),
            other = other.display(),
        );
        std::fs::write(fixture.socket.with_file_name("config.toml"), config).unwrap();
        Self { dir }
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.dir.join("mode"), mode).unwrap();
    }

    fn connects(&self) -> String {
        std::fs::read_to_string(self.dir.join("connects")).unwrap_or_default()
    }
}

fn plugin<'a>(plugins: &'a Value, name: &str) -> &'a Value {
    plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .unwrap_or_else(|| panic!("no plugin {name} in {plugins}"))
}

fn harness<'a>(plugins: &'a Value, name: &str, harness: &str) -> &'a Value {
    plugin(plugins, name)["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["harness"] == harness)
        .unwrap_or_else(|| panic!("no harness {harness} in {plugins}"))
}

/// Every message the client read: kept notifications and those `find` saw.
fn heard(client: &Client) -> Vec<Value> {
    client
        .notifications
        .iter()
        .chain(&client.seen)
        .cloned()
        .collect()
}

fn offers(client: &Client) -> Vec<Value> {
    heard(client)
        .into_iter()
        .filter(|m| m["method"] == "dev/plugin/offer")
        .map(|m| m["params"].clone())
        .collect()
}

fn notes(client: &Client) -> Vec<String> {
    updates(&heard(client))
        .iter()
        .filter(|u| u["kind"] == "note")
        .filter_map(|u| u["text"].as_str().map(str::to_owned))
        .collect()
}

/// The first message heard that `pred` holds of, reading more if none does.
fn heard_or_read(client: &mut Client, pred: impl Fn(&Value) -> bool) -> Value {
    if let Some(found) = heard(client).into_iter().find(|m| pred(m)) {
        return found;
    }
    client.find(pred)
}

/// Lets the background check of the agent just started end, then reads
/// what it sent this client before a response.
fn settle(client: &mut Client) {
    std::thread::sleep(Duration::from_millis(300));
    client.call("dev/plugins", json!({}));
}

fn turn(client: &mut Client, root: &str) {
    let (response, updates) = client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    client.notifications = updates;
}

fn agent_pid(client: &mut Client, root: &str) -> Value {
    let top = client.call("dev/top", json!({}));
    let roots = top["roots"].as_array().unwrap();
    let entry = roots.iter().find(|r| r["root"] == root).unwrap();
    entry["pid"].clone()
}

#[test]
fn an_offer_accepted_connects_and_restarts_the_agent() {
    let fixture = Fixture::new("plugins-offer");
    let plugins = Plugins::declare(&fixture);
    let root = fixture.root();
    let mut client = fixture.client();

    let listed = client.call("dev/plugins", json!({ "refresh": true }));
    assert_eq!(listed["error"], Value::Null, "{listed}");
    assert_eq!(listed["checking"], false);
    let names: Vec<&Value> = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["name"])
        .collect();
    assert_eq!(names, ["other", "fake"], "as the file declares them");
    let fake = plugin(&listed, "fake");
    assert_eq!(fake["statusline"]["command"][1], "statusline");
    assert_eq!(fake["statusline"]["env"], json!({ "FAKE_PIXEL": "1" }));
    assert_eq!(fake["statusline"]["interval"], 2.5);
    assert!(plugin(&listed, "other")["statusline"].is_null());
    let custom = harness(&listed, "fake", "custom");
    assert_eq!(custom["state"], "not_connected");
    assert_eq!(custom["plugin_harness"], "fake");
    assert_eq!(custom["offer"], true);
    assert_eq!(harness(&listed, "fake", "claude")["state"], "connected");
    assert_eq!(harness(&listed, "fake", "opencode")["state"], "unsupported");
    assert_eq!(harness(&listed, "other", "custom")["state"], "unsupported");

    turn(&mut client, root);
    let offer = heard_or_read(&mut client, |m| m["method"] == "dev/plugin/offer");
    assert_eq!(
        offer["params"],
        json!({ "root": root, "session": "main", "plugin": "fake", "harness": "custom" })
    );
    settle(&mut client);
    assert_eq!(offers(&client).len(), 1, "one offer per daemon run");
    assert_eq!(notes(&client), ["other unsupported for custom"]);
    let first = agent_pid(&mut client, root);

    let refused = client.call_raw(
        "dev/plugin/connect",
        json!({ "plugin": "fake", "harness": "custom" }),
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("confirm: true"),
        "{refused}"
    );
    assert_eq!(plugins.connects(), "");

    let connected = client.call(
        "dev/plugin/connect",
        json!({ "plugin": "fake", "harness": "custom", "confirm": true }),
    );
    assert_eq!(connected["ok"], true, "{connected}");
    assert_eq!(connected["state"], "connected");
    assert_eq!(connected["outcome"]["changed"], json!(["fake.json"]));
    assert_eq!(plugins.connects(), "fake --quiet\n");
    let changed = heard_or_read(&mut client, |m| {
        m["method"] == "dev/plugins/changed"
            && harness(&m["params"], "fake", "custom")["state"] == "connected"
    });
    assert_eq!(
        harness(&changed["params"], "fake", "custom")["offer"],
        false
    );

    client.notifications.clear();
    client.seen.clear();
    turn(&mut client, root);
    let restarted = notes(&client);
    assert_eq!(restarted, [RESTARTED], "{restarted:?}");
    assert_ne!(agent_pid(&mut client, root), first, "the agent restarted");
    let second = agent_pid(&mut client, root);
    client.notifications.clear();
    turn(&mut client, root);
    assert!(notes(&client).is_empty());
    assert_eq!(agent_pid(&mut client, root), second);

    // Connected already: nothing runs and nothing restarts, unless forced.
    let again = client.call(
        "dev/plugin/connect",
        json!({ "plugin": "fake", "harness": "custom", "confirm": true }),
    );
    assert_eq!(
        again,
        json!({
            "plugin": "fake", "harness": "custom", "ok": true, "state": "connected",
            "restart": false, "already": true,
        })
    );
    assert_eq!(plugins.connects(), "fake --quiet\n");
    client.call(
        "dev/plugin/decline",
        json!({ "plugin": "fake", "harness": "custom" }),
    );
    let listed = client.call("dev/plugins", json!({}));
    assert_eq!(harness(&listed, "fake", "custom")["declined"], false);
    client.notifications.clear();
    turn(&mut client, root);
    assert!(notes(&client).is_empty());
    assert_eq!(agent_pid(&mut client, root), second);
    let forced = client.call(
        "dev/plugin/connect",
        json!({ "plugin": "fake", "harness": "custom", "confirm": true, "force": true }),
    );
    assert_eq!(forced["restart"], true, "{forced}");
    assert!(forced.get("already").is_none());
    assert_eq!(plugins.connects(), "fake --quiet\nfake --quiet\n");
    client.notifications.clear();
    turn(&mut client, root);
    assert_eq!(notes(&client), [RESTARTED]);

    // `list` says claude is connected: forced, its connect runs and fails.
    let failed = client.call(
        "dev/plugin/connect",
        json!({ "plugin": "fake", "harness": "claude", "confirm": true, "force": true }),
    );
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["outcome"]["hint"], "try fake");
    let unknown = client.call_raw(
        "dev/plugin/connect",
        json!({ "plugin": "nope", "harness": "custom", "confirm": true }),
    );
    assert!(unknown.get("error").is_some());
}

#[test]
fn declines_and_unsupported_lines_are_remembered() {
    let mut fixture = Fixture::new("plugins-kept");
    let plugins = Plugins::declare(&fixture);
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    client.call("dev/plugins", json!({ "refresh": true }));
    client.call(
        "dev/plugin/decline",
        json!({ "plugin": "fake", "harness": "custom" }),
    );
    turn(&mut client, &root);
    settle(&mut client);
    assert!(offers(&client).is_empty(), "declined");
    assert_eq!(notes(&client), ["other unsupported for custom"]);

    drop(client);
    fixture.restart(false);
    let mut client = fixture.client();
    turn(&mut client, &root);
    settle(&mut client);
    assert!(offers(&client).is_empty(), "declined, across restarts");
    assert!(notes(&client).is_empty(), "unsupported is said once ever");
    let listed = client.call("dev/plugins", json!({}));
    let custom = harness(&listed, "fake", "custom");
    assert_eq!(custom["declined"], true);
    assert_eq!(custom["offer"], false);
    assert_eq!(
        harness(&listed, "other", "custom")["unsupported_shown"],
        true
    );

    client.call(
        "dev/plugin/forget",
        json!({ "plugin": "fake", "harness": "custom" }),
    );
    let listed = client.call("dev/plugins", json!({}));
    assert_eq!(harness(&listed, "fake", "custom")["declined"], false);
    drop(client);
    fixture.restart(false);
    let mut client = fixture.client();
    turn(&mut client, &root);
    heard_or_read(&mut client, |m| m["method"] == "dev/plugin/offer");
    assert_eq!(plugins.connects(), "");
}

#[test]
fn a_failing_or_hanging_list_is_unknown() {
    let mut fixture = Fixture::new("plugins-unknown");
    let plugins = Plugins::declare(&fixture);
    let root = fixture.root().to_owned();
    plugins.mode("usage");
    let mut client = fixture.client();
    let listed = client.call("dev/plugins", json!({ "refresh": true }));
    let error = plugin(&listed, "fake")["error"].as_str().unwrap();
    assert!(
        error.starts_with("exit 2: error: unexpected argument"),
        "{error}"
    );
    for entry in plugin(&listed, "fake")["harnesses"].as_array().unwrap() {
        assert_eq!(entry["state"], "unknown", "{entry}");
        assert_eq!(entry["offer"], false);
    }
    turn(&mut client, &root);
    settle(&mut client);
    assert!(offers(&client).is_empty());
    assert_eq!(notes(&client), ["other unsupported for custom"]);

    // A connect asked for by hand runs whatever list says.
    let connected = client.call(
        "dev/plugin/connect",
        json!({ "plugin": "fake", "harness": "custom", "confirm": true }),
    );
    assert_eq!(connected["ok"], true, "{connected}");
    assert_eq!(connected["state"], "unknown");

    drop(client);
    plugins.mode("hang");
    fixture
        .env
        .push(("DEV_PLUGIN_TIMEOUT_MS".into(), "300".into()));
    fixture.restart(false);
    let mut client = fixture.client();
    let start = Instant::now();
    turn(&mut client, &root);
    let listed = checked(&mut client);
    assert!(start.elapsed() < Duration::from_secs(20));
    let error = plugin(&listed, "fake")["error"].as_str().unwrap();
    assert!(error.contains("did not answer within 300 ms"), "{error}");
    assert_eq!(harness(&listed, "fake", "custom")["state"], "unknown");
    let pid = std::fs::read_to_string(plugins.dir.join("hang.pid")).unwrap();
    let gone = || {
        !std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gone() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gone(), "the hanging command was killed");
}

/// `dev/plugins` once its check is done: from its answer, else from the
/// `dev/plugins/changed` that follows.
fn checked(client: &mut Client) -> Value {
    let listed = client.call("dev/plugins", json!({}));
    if listed["checking"] != true {
        return listed;
    }
    client.find(|m| m["method"] == "dev/plugins/changed" && m["params"]["checking"] == false)
        ["params"]
        .clone()
}

#[test]
fn the_first_list_answers_at_once_and_tells_the_check_later() {
    let fixture = Fixture::new("plugins-checking");
    let plugins = Plugins::declare(&fixture);
    plugins.mode("slow");
    let mut client = fixture.client();
    let start = Instant::now();
    let listed = client.call("dev/plugins", json!({}));
    assert!(start.elapsed() < Duration::from_millis(800));
    assert_eq!(listed["checking"], true, "{listed}");
    for entry in plugin(&listed, "fake")["harnesses"].as_array().unwrap() {
        assert_eq!(entry["state"], "unknown", "{entry}");
    }
    let changed = client.find(|m| m["method"] == "dev/plugins/changed")["params"].clone();
    assert_eq!(changed["checking"], false);
    assert_eq!(
        harness(&changed, "fake", "custom")["state"],
        "not_connected"
    );
    let listed = client.call("dev/plugins", json!({}));
    assert_eq!(listed["checking"], false, "kept");
    // A refresh waits for the commands.
    let listed = client.call("dev/plugins", json!({ "refresh": true }));
    assert_eq!(listed["checking"], false);
    assert_eq!(harness(&listed, "fake", "custom")["state"], "not_connected");
}

#[test]
fn a_config_that_cannot_be_used_says_why() {
    let fixture = Fixture::new("plugins-bad");
    let config: &Path = &fixture.socket.with_file_name("config.toml");
    let mut client = fixture.client();
    let listed = client.call("dev/plugins", json!({}));
    assert_eq!(listed["plugins"], json!([]));
    assert_eq!(listed["error"], Value::Null);
    assert_eq!(listed["checking"], false);
    std::fs::write(config, "[plugins.x]\nlist = 'a'\n").unwrap();
    let listed = client.call("dev/plugins", json!({}));
    assert_eq!(listed["error"], Value::Null, "read again on refresh only");
    let listed = client.call("dev/plugins", json!({ "refresh": true }));
    assert!(
        listed["error"].as_str().unwrap().contains("connect"),
        "{listed}"
    );
    assert_eq!(listed["plugins"], json!([]));
}
