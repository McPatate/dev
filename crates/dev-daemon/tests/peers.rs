//! Two daemons, one a peer of the other: the requests relayed to the peer,
//! what it sends back, and the peer going away.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::*;
use serde_json::{Value, json};

/// Runs the `dev` CLI against the daemon of `fixture`: whether it succeeded,
/// and what it printed.
fn dev(fixture: &Fixture, args: &[&str]) -> (bool, String) {
    let out = Command::new(dev_cli())
        .args(args)
        .env("DEV_SOCKET", &fixture.socket)
        .env("DEV_CONFIG", fixture.dir.join("config.toml"))
        .env_remove("DEV_REMOTE")
        .env_remove("DEV_REMOTE_TOKEN")
        .output()
        .unwrap();
    let printed = if out.status.success() {
        out.stdout
    } else {
        out.stderr
    };
    (out.status.success(), String::from_utf8(printed).unwrap())
}

const TOKEN: &str = "peer-token-0123456789abcdef";

/// `home`, whose remote control listens, and `mac`, which has it as a peer.
struct Pair {
    home: Fixture,
    mac: Fixture,
    /// The repo of `home` as `mac`'s clients name it.
    root: String,
}

impl Pair {
    fn new(tag: &str) -> Self {
        Self::with_mac_env(tag, &[])
    }

    /// A pair whose `mac` daemon runs with `env`.
    fn with_mac_env(tag: &str, env: &[(&str, &str)]) -> Self {
        // The port is the one `home` got for itself: one picked here and let go for it to take
        // can go to the `home` of another test meanwhile, whose `mac` then links to this one.
        let mut home = Fixture::with_env(
            &format!("{tag}-home"),
            "",
            &[
                ("DEV_REMOTE_BIND", "127.0.0.1:0"),
                ("DEV_REMOTE_TOKEN", TOKEN),
            ],
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let bind = loop {
            let status = home.client().call("dev/remote/status", json!({}));
            if let Some(listening) = status["listening"].as_str() {
                break listening.to_owned();
            }
            assert!(Instant::now() < deadline, "home never listened: {status}");
            std::thread::sleep(Duration::from_millis(20));
        };
        // Started again, it listens where its peer knows it.
        home.env[0].1.clone_from(&bind);
        let mac = Fixture::with_env(&format!("{tag}-mac"), "", env);
        let (added, out) = dev(
            &mac,
            &[
                "peer",
                "add",
                "home",
                &format!("http://{bind}/#t={TOKEN}"),
                "--prefer",
            ],
        );
        assert!(added, "{out}");
        assert_eq!(out, format!("home: ws://{bind}\n"));
        let repo = std::fs::canonicalize(&home.repo).unwrap();
        let root = format!("dev://home{}", repo.display());
        Self { home, mac, root }
    }

    /// Waits for `mac` to see `home` in the state `wanted`.
    fn linked(&self, wanted: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let peer = self.mac.client().call("dev/peers", json!({}))["peers"][0].clone();
            if peer["state"] == wanted {
                return peer;
            }
            assert!(Instant::now() < deadline, "home never got {wanted}: {peer}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn a_turn_runs_on_a_peer_as_on_this_daemon() {
    let pair = Pair::new("peer-turn");
    pair.linked("connected");
    let mut client = pair.mac.client();

    let subscribed = client.call("dev/subscribe", json!({ "root": pair.root }));
    assert_eq!(subscribed["events"], json!([]));

    let send = client.send(
        "dev/send",
        json!({ "root": pair.root, "raw": true, "note": "over to home" }),
    );
    let permission = client.permission();
    assert_eq!(permission["root"], pair.root.as_str());
    assert_eq!(permission["host"], "home");
    client.allow(&permission);
    let sent = client.response(send);
    assert!(sent.get("error").is_none(), "{sent}");

    let started = client.find(|m| m["params"]["update"]["kind"] == "turn_started");
    assert_eq!(started["params"]["root"], pair.root.as_str());
    assert_eq!(started["params"]["host"], "home");
    let echoed = client.update(|u| {
        u["kind"] == "message" && u["text"].as_str().is_some_and(|t| t.contains("ECHO:"))
    });
    assert!(echoed["text"].as_str().unwrap().contains("over to home"));
    client.update(|u| u["kind"] == "turn_ended");

    // The turn ran on home, in its repo, and nowhere on mac.
    assert!(pair.home.repo.join("agent_output.txt").exists());
    assert!(!pair.mac.repo.join("agent_output.txt").exists());
    let at_home = pair.home.client().call("dev/roots", json!({}));
    assert_eq!(at_home["roots"].as_array().unwrap().len(), 1);
    assert_eq!(
        pair.mac.client().call("dev/roots", json!({}))["roots"],
        json!([])
    );

    // A request without a root names its host; the roots come back qualified.
    let roots = client.call("dev/roots", json!({ "host": "home" }));
    assert_eq!(roots["roots"][0]["root"], pair.root.as_str());

    let unknown = client.call_raw("dev/roots", json!({ "host": "nowhere" }));
    assert_eq!(
        unknown["error"]["message"],
        "there is no peer named nowhere"
    );
}

#[test]
fn a_peer_that_goes_away_fails_its_requests_and_is_reached_again() {
    let mut pair = Pair::new("peer-lost");
    pair.linked("connected");
    let mut client = pair.mac.client();
    client.call("dev/subscribe", json!({ "root": pair.root }));

    // A turn that waits on its permission, then home dies under it.
    let send = client.send(
        "dev/send",
        json!({ "root": pair.root, "raw": true, "note": "never answered" }),
    );
    client.permission();
    pair.home.daemon.0.kill().unwrap();
    pair.home.daemon.0.wait().unwrap();

    let failed = client.response(send);
    let why = failed["error"]["message"].as_str().unwrap();
    assert!(why.starts_with("home is unreachable"), "{why}");
    let lost = client.find(|m| m["method"] == "dev/peer/lost");
    assert_eq!(lost["params"]["host"], "home");
    assert_eq!(pair.linked("unreachable")["name"], "home");

    // Asked while home is down: refused at once, mac itself unaffected.
    let down = client.call_raw("dev/roots", json!({ "host": "home" }));
    assert!(
        down["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("home is unreachable")
    );
    assert_eq!(client.call("dev/roots", json!({}))["roots"], json!([]));

    pair.home.daemon = spawn_daemon(&pair.home.socket, "", None, &pair.home.env);
    pair.linked("connected");
    let again = client.call("dev/subscribe", json!({ "root": pair.root }));
    let events = again["events"].as_array().unwrap();
    assert!(
        events.iter().any(|e| e["note"] == "never answered"),
        "{again}"
    );
}

/// The updates mirrored on `mac` for the main session of `home`'s repo, once
/// `done` holds of them.
fn mirrored(pair: &Pair, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let sessions = pair.mac.dir.join("mirrors/home/sessions");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let updates: Vec<Value> = std::fs::read_dir(&sessions)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|root| std::fs::read_to_string(root.path().join("transcript.jsonl")).ok())
            .flat_map(|transcript| {
                transcript
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect::<Vec<Value>>()
            })
            .collect();
        if done(&updates) {
            return updates;
        }
        assert!(Instant::now() < deadline, "not mirrored: {updates:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ended(updates: &[Value]) -> usize {
    updates.iter().filter(|u| u["kind"] == "turn_ended").count()
}

#[test]
fn a_peer_s_conversation_is_mirrored_and_outlives_it() {
    let mut pair = Pair::new("peer-mirror");
    pair.linked("connected");
    let home_root = std::fs::canonicalize(&pair.home.repo).unwrap();
    let home_root = home_root.to_str().unwrap();

    // A turn nobody on mac asked for or follows is mirrored all the same.
    let mut at_home = pair.home.client();
    at_home.call("dev/subscribe", json!({ "root": home_root }));
    at_home.turn(json!({ "root": home_root, "raw": true, "note": "first, at home" }));
    let first = mirrored(&pair, |updates| ended(updates) == 1);
    assert_eq!(first[0]["kind"], "turn_started");
    assert_eq!(first[0]["note"], "first, at home");
    assert!(first.iter().any(|u| {
        u["kind"] == "message"
            && u["text"]
                .as_str()
                .is_some_and(|t| t.contains("ECHO:first, at home"))
    }));
    let seqs: Vec<u64> = first.iter().map(|u| u["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");

    // Home dies: what was mirrored stays. Back, it is followed from there on.
    drop(at_home);
    pair.home.daemon.0.kill().unwrap();
    pair.home.daemon.0.wait().unwrap();
    pair.linked("unreachable");
    assert_eq!(mirrored(&pair, |_| true), first);

    pair.home.daemon = spawn_daemon(&pair.home.socket, "", None, &pair.home.env);
    let mut at_home = pair.home.client();
    at_home.call("dev/subscribe", json!({ "root": home_root }));
    at_home.turn(json!({ "root": home_root, "raw": true, "note": "second, after the outage" }));
    let both = mirrored(&pair, |updates| ended(updates) == 2);
    assert_eq!(both[..first.len()], first[..]);
    assert!(both.iter().any(|u| u["note"] == "second, after the outage"));
    let seqs: Vec<u64> = both.iter().map(|u| u["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
}

/// Every update mirrored on `mac`, of all the sessions, once `done` holds.
fn all_mirrored(pair: &Pair, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    fn read(dir: &std::path::Path, updates: &mut Vec<Value>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                read(&path, updates);
            } else if path
                .file_name()
                .is_some_and(|name| name == "transcript.jsonl")
            {
                let transcript = std::fs::read_to_string(&path).unwrap();
                updates.extend(
                    transcript
                        .lines()
                        .map(|line| serde_json::from_str::<Value>(line).unwrap()),
                );
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let mut updates = Vec::new();
        read(&pair.mac.dir.join("mirrors/home/sessions"), &mut updates);
        if done(&updates) {
            return updates;
        }
        assert!(Instant::now() < deadline, "not mirrored: {updates:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_session_here_takes_over_a_peer_s_which_is_told_and_stops() {
    let pair = Pair::new("peer-takeover");
    pair.linked("connected");
    let home_root = std::fs::canonicalize(&pair.home.repo).unwrap();
    let home_root = home_root.to_str().unwrap();

    // On home: a session with a turn done, and one stuck on its permission.
    let mut at_home = pair.home.client();
    let made = at_home.call(
        "dev/session/create",
        json!({ "root": home_root, "mode": "blank", "name": "oak" }),
    );
    at_home.call(
        "dev/subscribe",
        json!({ "root": home_root, "session": "oak" }),
    );
    at_home
        .turn(json!({ "root": home_root, "session": "oak", "raw": true, "note": "work in oak" }));
    at_home.send(
        "dev/send",
        json!({ "root": home_root, "session": "oak", "raw": true, "note": "and then got stuck" }),
    );
    at_home.permission();
    all_mirrored(&pair, |updates| {
        updates.iter().any(|u| u["note"] == "and then got stuck")
    });

    // Nothing of a session that is not mirrored, or of a peer that is not one.
    let mut client = pair.mac.client();
    let takeover = |source: &str, peer: &str| {
        json!({
            "root": pair.mac.root(), "mode": "takeover", "peer": peer, "from": home_root,
            "source": source, "name": "oak-here",
        })
    };
    let unknown = client.call_raw("dev/session/create", takeover("elm", "home"));
    let why = unknown["error"]["message"].as_str().unwrap();
    assert!(why.starts_with("no session elm of"), "{why}");
    let unknown = client.call_raw("dev/session/create", takeover("oak", "work"));
    let why = unknown["error"]["message"].as_str().unwrap();
    assert!(why.contains("on work is mirrored here"), "{why}");

    // What can be taken over is listed.
    let kept = client.call("dev/mirror/kept", json!({}));
    let oak = json!({ "peer": "home", "reached": true, "root": home_root, "name": "oak" });
    assert!(
        kept["sessions"].as_array().unwrap().contains(&oak),
        "{kept}"
    );

    let taken = client.call("dev/session/create", takeover("oak", "home"));
    assert_eq!(taken["name"], "oak-here");
    assert_eq!(taken["origin"]["peer"], "home");
    assert_eq!(taken["origin"]["from"], "oak");
    assert_eq!(taken["origin"]["root"], home_root);

    // Its first prompt carries the conversation of the session it took over.
    client.call(
        "dev/subscribe",
        json!({ "root": pair.mac.root(), "session": "oak-here" }),
    );
    let (_, updates) = client.turn(
        json!({ "root": pair.mac.root(), "session": "oak-here", "raw": true, "note": "carry on" }),
    );
    let prompt = echoed_prompt(&common::updates(&updates));
    assert!(
        prompt.contains("taken over from the session \"oak\" of this user on the host home"),
        "{prompt}"
    );
    assert!(prompt.contains("User: work in oak"), "{prompt}");
    assert!(prompt.contains("User: and then got stuck"), "{prompt}");
    assert!(prompt.ends_with("carry on"), "{prompt}");

    // Home is told: its transcript says why, its turn ends, it is closed.
    let told = at_home.update(|u| u["superseded"].is_object());
    assert!(
        told["text"]
            .as_str()
            .unwrap()
            .starts_with("taken over on another host by oak-here of "),
        "{told}"
    );
    at_home.update(|u| u["kind"] == "turn_ended");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let listed = pair
            .home
            .client()
            .call("dev/session/list", json!({ "root": home_root }));
        let oak = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == made["id"])
            .unwrap()
            .clone();
        if oak["state"] == "closed" && !pair.mac.dir.join("peers/home.fences.json").exists() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "not closed, or the fence is kept: {oak}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_files_of_a_peer_s_root_are_read_written_and_listed() {
    let pair = Pair::new("peer-files");
    pair.linked("connected");
    let mut client = pair.mac.client();
    std::fs::write(pair.home.repo.join("there.txt"), "on home\n").unwrap();

    let read = client.call(
        "dev/file/read",
        json!({ "root": pair.root, "path": "there.txt" }),
    );
    assert_eq!(read["text"], "on home\n");
    let missing = client.call(
        "dev/file/read",
        json!({ "root": pair.root, "path": "no.txt" }),
    );
    assert_eq!(missing["text"], Value::Null);

    client.call(
        "dev/file/write",
        json!({ "root": pair.root, "path": "made/new.txt", "text": "from mac\n" }),
    );
    let written = std::fs::read_to_string(pair.home.repo.join("made/new.txt")).unwrap();
    assert_eq!(written, "from mac\n");
    assert!(!pair.mac.repo.join("made").exists());

    let listed = client.call("dev/file/list", json!({ "root": pair.root }));
    let files: Vec<&str> = listed["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file.as_str().unwrap())
        .collect();
    assert!(files.contains(&"there.txt"), "{files:?}");
    assert!(files.contains(&"made/new.txt"), "{files:?}");

    // Nothing outside the root is reached.
    for path in ["../out.txt", "/etc/hosts", ""] {
        let refused = client.call_raw("dev/file/read", json!({ "root": pair.root, "path": path }));
        assert_eq!(
            refused["error"]["message"],
            "invalid params: path must be a file under the root"
        );
    }
}

#[test]
fn a_session_is_moved_to_a_peer_with_its_conversation() {
    let pair = Pair::new("peer-move");
    pair.linked("connected");
    let mut client = pair.mac.client();
    let here = pair.mac.root().to_owned();

    // Nothing to move yet.
    let empty = client.call_raw("dev/session/handover", json!({ "root": here }));
    assert_eq!(
        empty["error"]["message"],
        "main has no conversation yet: nothing to move"
    );

    client.call("dev/subscribe", json!({ "root": here }));
    client.turn(json!({ "root": here, "raw": true, "note": "work on the mac" }));
    let handed = client.call("dev/session/handover", json!({ "root": here }));
    assert_eq!(handed["session"], "main");
    assert_eq!(handed["from"], format!("main of {here}"));
    let seed = handed["seed"].as_str().unwrap();
    assert!(seed.contains("User: work on the mac"), "{seed}");

    // Home's main session holds nothing: the conversation goes on in it.
    let received = client.call(
        "dev/session/receive",
        json!({ "root": pair.root, "seed": seed, "from": handed["from"], "agent": handed["agent"] }),
    );
    assert_eq!(received["name"], "main");
    assert_eq!(received["origin"]["how"], "moved");
    let subscribed = client.call("dev/subscribe", json!({ "root": pair.root }));
    let events = subscribed["events"].to_string();
    let note = subscribed["events"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|event| {
            [&event["update"]["text"], &event["text"]]
                .into_iter()
                .find_map(Value::as_str)
        })
        .unwrap_or_else(|| panic!("{events}"));
    assert!(
        note.starts_with(&format!("moved here from main of {here} on another host")),
        "{note}"
    );
    let send = client.send(
        "dev/send",
        json!({ "root": pair.root, "raw": true, "note": "carry on at home" }),
    );
    let permission = client.permission();
    client.allow(&permission);
    client.response(send);
    let echoed = client.update(|u| {
        u["kind"] == "message" && u["text"].as_str().is_some_and(|t| t.contains("ECHO:"))
    });
    let prompt = echoed["text"].as_str().unwrap();
    assert!(
        prompt.contains("moved to this host from the session \"main\""),
        "{prompt}"
    );
    assert!(prompt.contains("User: work on the mac"), "{prompt}");
    assert!(prompt.trim_end().ends_with("carry on at home"), "{prompt}");
    client.update(|u| u["kind"] == "turn_ended");

    // The session moved says where it went; a second one arrives beside main.
    let moved = client.call(
        "dev/session/moved",
        json!({ "root": here, "to": "main of home" }),
    );
    assert_eq!(moved["closed"], false);
    let transcript = pair
        .mac
        .client()
        .call("dev/subscribe", json!({ "root": here }))["events"]
        .to_string();
    assert!(
        transcript.contains("moved to main of home: the conversation goes on there"),
        "{transcript}"
    );
    let again = client.call(
        "dev/session/receive",
        json!({ "root": pair.root, "seed": seed, "from": handed["from"] }),
    );
    assert_ne!(again["name"], "main");

    // A fork made on another host: the session it came from goes on there.
    let forked = client.call(
        "dev/session/receive",
        json!({ "root": pair.root, "seed": seed, "from": handed["from"], "fork": true }),
    );
    assert_eq!(forked["origin"]["how"], "fork");
}

#[test]
fn a_language_server_runs_on_a_peer_its_messages_carried_in_order() {
    let pair = Pair::new("peer-lsp");
    pair.linked("connected");
    let mut client = pair.mac.client();

    // `cat` answers every message with itself.
    let started = client.call(
        "dev/lsp/start",
        json!({ "root": pair.root, "command": ["cat"] }),
    );
    let id = started["id"].clone();
    let message = |n: u64| json!({ "jsonrpc": "2.0", "method": "said", "params": { "n": n } });
    // Not waited for: what the server answers may come ahead of the response.
    for n in [1, 0, 2] {
        client.send(
            "dev/lsp/send",
            json!({ "root": pair.root, "id": id, "n": n, "message": message(n).to_string() }),
        );
    }
    for n in 0..3 {
        let wanted = message(n).to_string();
        let told = client.find(|m| {
            m["method"] == "dev/lsp/message" && m["params"]["message"] == wanted.as_str()
        });
        assert_eq!(told["params"]["id"], id);
        assert_eq!(told["params"]["root"], pair.root.as_str());
        assert_eq!(told["params"]["host"], "home");
        let carried: Value =
            serde_json::from_str(told["params"]["message"].as_str().unwrap()).unwrap();
        assert_eq!(carried, message(n));
    }

    // In the order of their numbers, whatever the order they were sent in.
    let at = |n: u64| {
        let wanted = message(n).to_string();
        client.position(|m| m["params"]["message"] == wanted.as_str())
    };
    assert!(at(0) < at(1) && at(1) < at(2));

    client.send("dev/lsp/stop", json!({ "root": pair.root, "id": id }));
    let gone = client.find(|m| m["method"] == "dev/lsp/exit");
    assert_eq!(gone["params"]["id"], id);
    let after = client.call_raw(
        "dev/lsp/send",
        json!({ "root": pair.root, "id": id, "n": 3, "message": "{}" }),
    );
    assert_eq!(
        after["error"]["message"],
        "this language server is not running"
    );
    let unknown = client.call_raw(
        "dev/lsp/start",
        json!({ "root": pair.root, "command": ["no-such-language-server"] }),
    );
    assert!(
        unknown["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("cannot run no-such-language-server here"),
        "{unknown}"
    );
}

/// The message of the error `method` answers with.
fn error(client: &mut Client, method: &str, params: Value) -> String {
    let answer = client.call_raw(method, params);
    answer["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The tree at `path` as `fixture`'s daemon lists it, once `done` holds of it.
/// Its workspace is refreshed again every two seconds meanwhile: what a
/// refresh asks of the other host is asked once, and an answer on its way when
/// the test changed that host says what was true before.
fn tree_listed(fixture: &Fixture, path: &Path, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut refreshed = Instant::now();
    loop {
        let mut client = fixture.client();
        let listed = client.call("dev/workspaces", json!({}));
        let holds = |workspace: &&Value| {
            let mut trees = workspace["trees"].as_array().unwrap().iter();
            trees.any(|tree| tree["path"] == json!(path))
        };
        let workspace = listed["workspaces"].as_array().unwrap().iter().find(holds);
        let tree = workspace
            .and_then(|workspace| {
                let mut trees = workspace["trees"].as_array().unwrap().iter();
                trees.find(|tree| tree["path"] == json!(path)).cloned()
            })
            .unwrap_or_default();
        if done(&tree) {
            return tree;
        }
        if let Some(workspace) = workspace
            && refreshed.elapsed() > Duration::from_secs(2)
        {
            refreshed = Instant::now();
            client.call_raw(
                "dev/workspace/refresh",
                json!({ "workspace": workspace["home"] }),
            );
        }
        assert!(
            Instant::now() < deadline,
            "the tree never got there: {tree}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_tree_based_on_a_peer_s_branch_is_told_when_it_moves_and_rebased_onto_it() {
    let pair = Pair::new("p-base");
    pair.linked("connected");
    let commit = |dir: &Path, file: &str, text: &str, message: &str| {
        std::fs::write(dir.join(file), text).unwrap();
        git(dir, &["add", file]);
        let args = ["-c", "commit.gpgsign=false", "commit", "-q", "-m", message];
        git(dir, &args);
        git_out(dir, &["rev-parse", "HEAD"]).trim().to_owned()
    };
    let identify = |dir: &Path| {
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "test"]);
        // The rebase commits: not signed, whatever the user's own configuration says.
        git(dir, &["config", "commit.gpgsign", "false"]);
    };
    // The base, on `home`, and a tree of `mac` whose branch is cut from it.
    let base = std::fs::canonicalize(&pair.home.dir).unwrap().join("base");
    std::fs::create_dir(&base).unwrap();
    git(&base, &["init", "-q", "-b", "feature"]);
    identify(&base);
    let start = commit(&base, "a.txt", "a\n", "a");
    let child = std::fs::canonicalize(&pair.mac.dir).unwrap().join("child");
    let (from, to) = (base.to_str().unwrap(), child.to_str().unwrap());
    git(&pair.mac.dir, &["clone", "-q", from, to]);
    identify(&child);
    git(&child, &["checkout", "-q", "-b", "feature-mac"]);
    git(&child, &["remote", "remove", "origin"]);
    let mine = commit(&child, "mine.txt", "mine\n", "mine");

    let mut mac = pair.mac.client();
    let made = mac.call("dev/workspace/create", json!({ "name": "work" }));
    mac.call(
        "dev/workspace/addTree",
        json!({ "workspace": made["home"], "path": child }),
    );
    let id = pair.home.client().call("dev/host", json!({}))["id"].clone();
    assert_ne!(id, mac.call("dev/host", json!({}))["id"]);
    let follow = json!({
        "path": child,
        "from": { "host": id, "tree": base, "branch": "feature" },
        "start": start,
    });
    mac.call("dev/tree/follow", follow);
    let tree = tree_listed(&pair.mac, &child, |tree| tree["origin"]["host"] == "home");
    let origin = json!({ "host": "home", "branch": "feature", "start": start });
    assert_eq!(tree["origin"], origin);

    // The base moves: told once `home` says its trees changed, or when asked.
    commit(&base, "b.txt", "b\n", "b");
    let head = commit(&base, "c.txt", "c\n", "c");
    let mut home = pair.home.client();
    home.call("dev/subscribe", json!({ "root": base, "session": "main" }));
    home.call("dev/workspaces", json!({}));
    let tree = tree_listed(&pair.mac, &child, |tree| tree["origin"]["behind"] == 2);
    assert_eq!(tree["origin"]["rewritten"], false);

    std::fs::write(child.join("mine.txt"), "dirty\n").unwrap();
    let dirty = error(&mut mac, "dev/tree/rebase", json!({ "path": child }));
    assert!(dirty.contains("uncommitted changes"), "{dirty}");
    git(&child, &["checkout", "-q", "mine.txt"]);
    let rebased = mac.call("dev/tree/rebase", json!({ "path": child }));
    assert_eq!(rebased, json!({ "head": head, "rebased": 1 }));
    assert_eq!(git_out(&child, &["rev-parse", "HEAD^"]).trim(), head);
    assert_ne!(git_out(&child, &["rev-parse", "HEAD"]).trim(), mine);
    assert_eq!(std::fs::read_to_string(child.join("c.txt")).unwrap(), "c\n");
    let tree = tree_listed(&pair.mac, &child, |tree| tree["origin"]["start"] == head);
    assert!(tree["origin"].get("behind").is_none(), "{tree}");

    // Rewritten there, and a change that does not apply on top of it.
    std::fs::write(base.join("mine.txt"), "theirs\n").unwrap();
    git(&base, &["add", "mine.txt"]);
    let args = [
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--amend",
        "-m",
        "c2",
    ];
    git(&base, &args);
    mac.call(
        "dev/workspace/refresh",
        json!({ "workspace": made["home"] }),
    );
    let tree = tree_listed(&pair.mac, &child, |tree| {
        tree["origin"]["rewritten"] == true
    });
    assert_eq!(tree["origin"]["behind"], 1);
    let before = git_out(&child, &["rev-parse", "HEAD"]);
    let stopped = error(&mut mac, "dev/tree/rebase", json!({ "path": child }));
    assert!(stopped.contains("stopped and was undone"), "{stopped}");
    assert_eq!(git_out(&child, &["rev-parse", "HEAD"]), before);
    assert!(git_out(&child, &["status", "--porcelain"]).is_empty());

    // Rebased by hand onto what was fetched for it, it is on top again.
    git(&child, &["reset", "-q", "--hard", "HEAD^"]);
    let amended = git_out(&base, &["rev-parse", "HEAD"]).trim().to_owned();
    git(&child, &["reset", "-q", "--hard", &amended]);
    mac.call(
        "dev/workspace/refresh",
        json!({ "workspace": made["home"] }),
    );
    tree_listed(&pair.mac, &child, |tree| tree["origin"]["start"] == amended);

    git(&base, &["checkout", "-q", "-b", "other"]);
    git(&base, &["branch", "-q", "-D", "feature"]);
    mac.call(
        "dev/workspace/refresh",
        json!({ "workspace": made["home"] }),
    );
    tree_listed(&pair.mac, &child, |tree| tree["origin"]["gone"] == true);
}

#[test]
fn a_workspace_of_its_own_is_made_on_a_peer_and_prompted_there() {
    let pair = Pair::new("peer-scratch");
    pair.linked("connected");
    let mut client = pair.mac.client();
    // No folder, no tree: a home of the peer's own, with nothing of either host in it.
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "scratch", "host": "home" }),
    );
    let home = made["home"].as_str().unwrap();
    assert!(Path::new(home).is_dir(), "{made}");
    let at_mac = client.call("dev/workspaces", json!({}));
    assert_eq!(at_mac["workspaces"], json!([]), "none on mac");
    let at_home = client.call("dev/workspaces", json!({ "host": "home" }));
    assert_eq!(at_home["workspaces"][0]["name"], "scratch");
    assert_eq!(at_home["workspaces"][0]["trees"], json!([]));

    let root = format!("dev://home{home}");
    client.call("dev/subscribe", json!({ "root": root }));
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "from scratch" }),
    );
    let permission = client.permission();
    client.allow(&permission);
    let sent = client.response(send);
    assert!(sent.get("error").is_none(), "{sent}");
    client.update(|u| u["kind"] == "turn_ended");
    assert!(Path::new(home).join("agent_output.txt").exists());
}

#[test]
fn a_daemon_tells_its_build_and_that_of_a_peer() {
    let pair = Pair::new("peer-version");
    pair.linked("connected");
    let mut mac = pair.mac.client();
    for params in [json!({}), json!({ "host": "home" })] {
        let build = mac.call("dev/version", params.clone());
        assert_eq!(build["version"], env!("CARGO_PKG_VERSION"), "{params}");
        assert!(
            build["started"].as_u64().is_some_and(|at| at > 0),
            "{build}"
        );
        // The binary under test is the one each daemon started from.
        assert_eq!(build["replaced"], false, "{build}");
        assert!(build["commit"].is_null() || build["commit"].is_string());
    }
}

#[test]
fn a_link_an_editor_on_a_peer_opens_is_opened_where_the_user_is() {
    let dir = std::env::temp_dir().join(format!("dev-peer-open-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (opener, opened) = (dir.join("opener"), dir.join("opened"));
    std::fs::write(
        &opener,
        format!("#!/bin/sh\necho \"$1\" >> '{}'\n", opened.display()),
    )
    .unwrap();
    std::fs::set_permissions(&opener, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let pair = Pair::with_mac_env("peer-open", &[("DEV_OPEN_CMD", opener.to_str().unwrap())]);
    pair.linked("connected");
    let mut home = pair.home.client();
    // One connection follows `home`: a link that was made twice has let go of the first.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = home.call("dev/remote/status", json!({}));
        if status["connected_clients"] == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "more than one link: {status}");
        std::thread::sleep(Duration::from_millis(20));
    }
    for refused in ["file:///etc/passwd", "https://a.example/ b", "-x"] {
        let error = error(&mut home, "dev/open", json!({ "url": refused }));
        assert!(error.contains("http"), "{error}");
    }
    let told = home.call(
        "dev/open",
        json!({ "url": "https://example.com/pull/1", "from": "127.0.0.1" }),
    );
    assert_eq!(told["opened"], 1, "{told}");
    let started = std::time::Instant::now();
    while !opened.exists() {
        assert!(started.elapsed().as_secs() < 10, "not opened");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        std::fs::read_to_string(&opened).unwrap(),
        "https://example.com/pull/1\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_peer_that_refuses_the_token_is_unreachable() {
    let pair = Pair::new("peer-token");
    pair.linked("connected");
    std::fs::write(pair.mac.dir.join("peers/home.token"), "not-the-token\n").unwrap();
    pair.mac.client().call("dev/peers/reload", json!({}));
    let peer = pair.linked("unreachable");
    assert!(
        peer["error"]
            .as_str()
            .unwrap()
            .contains("refused the token"),
        "{peer}"
    );
}

#[test]
fn peers_are_declared_listed_and_removed_from_the_command_line() {
    let pair = Pair::new("peer-cli");
    pair.linked("connected");
    let token = pair.mac.dir.join("peers/home.token");
    assert_eq!(
        std::fs::read_to_string(&token).unwrap(),
        format!("{TOKEN}\n")
    );
    assert_eq!(
        token.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let config = std::fs::read_to_string(pair.mac.dir.join("config.toml")).unwrap();
    assert!(!config.contains(TOKEN), "{config}");

    let (listed, out) = dev(&pair.mac, &["peer"]);
    assert!(listed, "{out}");
    assert!(out.starts_with("home  ws://127.0.0.1:"), "{out}");
    assert!(out.ends_with("  connected, preferred\n"), "{out}");

    let (added, out) = dev(&pair.mac, &["peer", "add", "work", "ws://127.0.0.1:1"]);
    assert!(!added);
    assert!(out.contains("has no token"), "{out}");
    let (added, out) = dev(&pair.mac, &["peer", "add", "a/b", "ws://127.0.0.1:1/#t=x"]);
    assert!(!added);
    assert!(out.contains("a peer's name is"), "{out}");

    let (removed, out) = dev(&pair.mac, &["peer", "remove", "home"]);
    assert!(removed, "{out}");
    assert!(!token.exists());
    assert_eq!(
        pair.mac.client().call("dev/peers", json!({}))["peers"],
        json!([])
    );
    let (removed, out) = dev(&pair.mac, &["peer", "remove", "home"]);
    assert!(!removed);
    assert!(out.contains("there is no peer named home"), "{out}");
}
