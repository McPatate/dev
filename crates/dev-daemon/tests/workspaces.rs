//! Workspaces: their trees, what their agents make joining them, their
//! sessions across trees, and the wire of old still answered for a home that
//! is its own one tree.

mod common;

use std::path::{Path, PathBuf};

use common::{Client, Fixture, git, git_out, updates};
use serde_json::{Value, json};

/// A repository with one commit on `main` and `origin` pointing at
/// `https://github.com/acme/<name>.git`, at `dir/name`, as an agent would clone it.
fn clone_at(dir: &Path, name: &str) -> PathBuf {
    let url = format!("https://github.com/acme/{name}.git");
    repo_at(dir, name, Some(&url))
}

/// A repository with one commit on `main` at `dir/name`, its `origin` at
/// `remote` if any.
fn repo_at(dir: &Path, name: &str, remote: Option<&str>) -> PathBuf {
    let repo = dir.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "test"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    if let Some(url) = remote {
        git(&repo, &["remote", "add", "origin", url]);
    }
    std::fs::write(repo.join("README"), format!("{name}\n")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    repo.canonicalize().unwrap()
}

fn tree<'a>(workspace: &'a Value, path: &Path) -> &'a Value {
    workspace["trees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["path"] == json!(path))
        .unwrap_or_else(|| panic!("no tree {} in {workspace}", path.display()))
}

fn commit(repo: &Path, file: &str) {
    std::fs::write(repo.join(file), format!("{file}\n")).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "-q", "-m", file]);
}

fn listed(client: &mut Client, home: &Path) -> Value {
    let all = client.call("dev/workspaces", json!({}));
    all["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["home"] == json!(home))
        .cloned()
        .unwrap_or(Value::Null)
}

fn tree_paths(workspace: &Value) -> Vec<String> {
    workspace["trees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["path"].as_str().unwrap().to_owned())
        .collect()
}

fn reviewed_files(client: &mut Client, root: &Path) -> Vec<String> {
    let review = client.call("dev/review", json!({ "root": root }));
    review["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{} {}",
                f["status"].as_str().unwrap(),
                f["path"].as_str().unwrap()
            )
        })
        .collect()
}

/// The origin of the first range of lines of `path` in the tree at `root`.
fn origin(client: &mut Client, root: &Path, path: &str) -> Value {
    let file = client.call("dev/reviewFile", json!({ "root": root, "path": path }));
    let index = file["lines"][0]["origin"].as_u64().unwrap() as usize;
    file["origins"][index].clone()
}

/// The agent's text in the notifications of a turn.
fn chunks(notifications: &[Value]) -> String {
    updates(notifications)
        .iter()
        .filter(|u| u["kind"] == "message")
        .filter_map(|u| u["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_workspace_for_one_of_another_host_is_found_by_it_and_not_by_its_name() {
    let fixture = Fixture::new("ws-satellite");
    let mut client = fixture.client();
    // A workspace of this host that happens to have the name.
    let own = client.call("dev/workspace/create", json!({ "name": "gadget" }));
    let of = json!({ "host": "host-b", "home": "/srv/ws/gadget", "name": "gadget" });
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "gadget", "of": of }),
    );
    assert_eq!(
        made["name"], "gadget-2",
        "the name taken here gets a number"
    );
    assert_ne!(made["home"], own["home"]);
    assert_eq!(made["of"], of);
    // Asked for again, whatever it is called there now: the same one.
    let again = client.call(
        "dev/workspace/create",
        json!({ "name": "renamed", "of": { "host": "host-b", "home": "/srv/ws/gadget", "name": "renamed" } }),
    );
    assert_eq!(again["name"], "gadget-2");
    assert_eq!(again["home"], made["home"]);
    // That of another host is another one.
    let other = client.call(
        "dev/workspace/create",
        json!({ "name": "gadget", "of": { "host": "host-c", "home": "/srv/ws/gadget", "name": "gadget" } }),
    );
    assert_eq!(other["name"], "gadget-3");

    // The workspace it is for is told where its sessions on other hosts are, once.
    let satellite =
        json!({ "workspace": "gadget", "satellite": { "host": "host-d", "home": "/data/gadget" } });
    client.call("dev/workspace/satellite", satellite.clone());
    client.call("dev/workspace/satellite", satellite);
    let all = client.call("dev/workspaces", json!({}));
    let by_name = |name: &str| {
        all["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        by_name("gadget")["satellites"],
        json!([{ "host": "host-d", "home": "/data/gadget" }])
    );
    assert!(by_name("gadget").get("of").is_none());
    assert_eq!(by_name("gadget-2")["of"], of);
}

#[test]
fn a_session_edits_two_trees_of_two_repositories_in_one_turn() {
    let fixture = Fixture::with_agent("ws-two", " --dirs --resume");
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));
    let mut client = fixture.client();
    let created = client.call("dev/workspace/create", json!({ "name": "safetensors 0.9" }));
    let home = PathBuf::from(created["home"].as_str().unwrap());
    assert_eq!(created["kind"], "made");
    assert_eq!(created["name"], "safetensors 0.9");
    assert!(
        home.ends_with("data/workspaces/safetensors-0.9"),
        "{home:?}"
    );
    assert_eq!(created["trees"], json!([]));
    let told = watcher.find(|m| {
        m["method"] == "dev/workspaces/changed"
            && m["params"]["workspaces"]
                .as_array()
                .is_some_and(|all| all.iter().any(|w| w["name"] == "safetensors 0.9"))
    });
    assert_eq!(told["params"]["workspaces"][0]["home"], json!(home));

    // Repositories an agent clones into the home join the workspace once its turn ends.
    let alpha = clone_at(&home, "alpha");
    let beta = clone_at(&home, "beta");
    let root = home.to_str().unwrap();
    let (response, _) = client.turn(json!({ "root": root, "raw": true, "note": "clone them" }));
    assert!(response.get("error").is_none(), "{response}");
    let workspace = listed(&mut client, &home);
    let mut trees = tree_paths(&workspace);
    trees.sort();
    assert_eq!(trees, [alpha.to_str().unwrap(), beta.to_str().unwrap()]);
    let first = &workspace["trees"][0];
    assert_eq!(first["auto"], true);
    assert_eq!(first["kind"], "clone");
    assert!(first["repo"] == "acme/alpha" || first["repo"] == "acme/beta");
    // The default branch is no work: no link of the stack.
    assert_eq!(first["stack"], json!([]));
    assert_eq!(first["branch"], "main");
    assert_eq!(first["dirty"], false);

    // One turn edits both trees: each tree's change set has its own edit.
    let note = format!(
        "[edit {}] from alpha\n[edit {}] from beta",
        alpha.join("a.txt").display(),
        beta.join("b.txt").display()
    );
    let (response, updates) = client.turn(json!({ "root": root, "raw": true, "note": note }));
    assert!(response.get("error").is_none(), "{response}");
    let said = chunks(&updates);
    // The agent goes on in its home, with the trees as additional directories,
    // and is told of them once.
    let place = said
        .split("PLACE:")
        .nth(1)
        .and_then(|rest| rest.lines().next())
        .unwrap()
        .to_owned();
    let (cwd, dirs) = place.split_once(' ').unwrap();
    assert_eq!(cwd, root);
    let mut dirs: Vec<&str> = dirs.split(',').collect();
    dirs.sort();
    assert_eq!(dirs, [alpha.to_str().unwrap(), beta.to_str().unwrap()]);
    assert!(said.contains("<workspace>"), "{said}");
    assert!(said.contains(&format!("- {}", alpha.display())), "{said}");
    assert_eq!(reviewed_files(&mut client, &alpha), ["A a.txt"]);
    assert_eq!(reviewed_files(&mut client, &beta), ["A b.txt"]);
    let from_alpha = origin(&mut client, &alpha, "a.txt");
    assert_eq!(from_alpha["author"], "agent");
    // The agent was started again for its new directories: its own count of
    // turns, which names its calls, starts over.
    assert_eq!(from_alpha["tool"], "edit-1-1");
    assert_eq!(from_alpha["turn"], 2);
    let from_beta = origin(&mut client, &beta, "b.txt");
    assert_eq!(from_beta["tool"], "edit-1-2");
    assert_eq!(from_beta["turn"], 2);
    // The home, no tree, has no review of its own.
    assert!(client.call_raw("dev/review", json!({ "root": root }))["error"].is_object());

    // The workspace's sessions are its, whichever of its paths names it.
    let send = client.send(
        "dev/send",
        json!({ "root": alpha, "raw": true, "note": "again" }),
    );
    let mut seen = Vec::new();
    loop {
        let message = client.read();
        if message["id"] == send {
            assert!(message.get("error").is_none(), "{message}");
            break;
        }
        if message["method"] == "dev/permission" {
            assert_eq!(message["params"]["root"], json!(home));
            client.allow(&message["params"]);
        }
        seen.push(message);
    }
    assert!(!chunks(&seen).contains("<workspace>"));
    let roots = client.call("dev/roots", json!({}));
    let entry = &roots["roots"][0];
    assert_eq!(entry["root"], json!(home));
    assert_eq!(entry["workspace"], "safetensors 0.9");
    assert_eq!(entry["turns"], 3);
    assert_eq!(entry["review_files"], 2);

    // A sketch turn diffs each tree against its own baseline.
    std::fs::write(beta.join("README"), "beta, edited\n").unwrap();
    let (response, updates) = client.turn(json!({ "root": root, "note": "look" }));
    assert!(response.get("error").is_none(), "{response}");
    let started = updates
        .iter()
        .filter(|n| n["method"] == "dev/update")
        .map(|n| &n["params"]["update"])
        .find(|u| u["kind"] == "turn_started")
        .unwrap()
        .clone();
    let stat = started["diff_stat"].as_str().unwrap();
    assert!(stat.contains(&format!("{}:", beta.display())), "{stat}");
    assert!(!stat.contains(&format!("{}:", alpha.display())), "{stat}");
}

#[test]
fn a_tree_added_later_moves_no_running_agent_and_new_branches_join_stacks() {
    let fixture = Fixture::with_agent("ws-branch", " --dirs --resume");
    let mut client = fixture.client();
    let created = client.call("dev/workspace/create", json!({ "name": "w" }));
    let home = PathBuf::from(created["home"].as_str().unwrap());
    let alpha = clone_at(&home, "alpha");
    let refreshed = client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    assert_eq!(tree_paths(&refreshed), [alpha.to_str().unwrap()]);
    assert_eq!(refreshed["cwd"], json!(alpha));

    // An agent's first turn starts in the first tree, the home given besides.
    let root = home.to_str().unwrap();
    let (_, updates) = client.turn(json!({ "root": root, "raw": true, "note": "go" }));
    let said = chunks(&updates);
    assert!(
        said.contains(&format!("PLACE:{} {}", alpha.display(), home.display())),
        "{said}"
    );
    assert!(alpha.join("agent_output.txt").exists());

    // A branch made on the default branch joins the stack once it has a
    // commit; one that does not build on it does not.
    git(&alpha, &["checkout", "-q", "-b", "feat"]);
    std::fs::write(alpha.join("f.txt"), "f\n").unwrap();
    git(&alpha, &["add", "f.txt"]);
    git(&alpha, &["commit", "-q", "-m", "feat"]);
    git(&alpha, &["checkout", "-q", "--orphan", "elsewhere"]);
    git(&alpha, &["rm", "-rq", "--cached", "."]);
    git(
        &alpha,
        &["commit", "-q", "--allow-empty", "-m", "unrelated"],
    );
    // Nor one with work of its own that nothing here builds on: fetched to
    // look at, or another tree's.
    git(&alpha, &["checkout", "-q", "-f", "-b", "fetched", "main"]);
    git(&alpha, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
    git(&alpha, &["checkout", "-q", "-f", "feat"]);
    let (_, _) = client.turn(json!({ "root": root, "raw": true, "note": "branch" }));
    let workspace = listed(&mut client, &home);
    let stack: Vec<(Value, Value, Value)> = workspace["trees"][0]["stack"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["branch"].clone(), l["base"].clone(), l["auto"].clone()))
        .collect();
    assert_eq!(stack, [(json!("feat"), json!("main"), json!(true))]);
    assert_eq!(workspace["trees"][0]["branch"], "feat");

    // A second repository: the agent that runs is given it with its next turn.
    let beta = clone_at(&home, "beta");
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    let (_, updates) = client.turn(json!({ "root": root, "raw": true, "note": "more" }));
    let said = chunks(&updates);
    let expected = format!(
        "PLACE:{} {},{}",
        alpha.display(),
        home.display(),
        beta.display()
    );
    assert!(said.contains(&expected), "{said}");
    assert!(said.contains("<workspace>"), "{said}");
}

#[test]
fn trees_and_workspaces_are_removed_without_losing_work() {
    let fixture = Fixture::new("ws-remove");
    let mut client = fixture.client();
    let created = client.call("dev/workspace/create", json!({ "name": "w" }));
    let home = PathBuf::from(created["home"].as_str().unwrap());
    let alpha = clone_at(&home, "alpha");
    let beta = clone_at(&home, "beta");
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));

    std::fs::write(alpha.join("README"), "dirty\n").unwrap();
    let refused = client.call_raw("dev/workspace/removeTree", json!({ "path": alpha }));
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("uncommitted changes"), "{message}");
    assert!(alpha.exists());
    client.call(
        "dev/workspace/removeTree",
        json!({ "path": alpha, "force": true }),
    );
    assert!(!alpha.exists());
    assert_eq!(
        tree_paths(&listed(&mut client, &home)),
        [beta.to_str().unwrap()]
    );

    // A stored conversation, or a tree's unpushed commit, keeps the workspace.
    let root = home.to_str().unwrap();
    client.turn(json!({ "root": root, "raw": true, "note": "hi" }));
    let refused = client.call_raw("dev/workspace/delete", json!({ "workspace": "w" }));
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("confirm")
    );
    let refused = client.call_raw(
        "dev/workspace/delete",
        json!({ "workspace": "w", "confirm": true }),
    );
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("stored conversation"), "{message}");
    assert!(home.exists());
    client.call(
        "dev/workspace/delete",
        json!({ "workspace": "w", "confirm": true, "force": true }),
    );
    assert!(!home.exists());
    assert_eq!(listed(&mut client, &home), Value::Null);
    let roots = client.call("dev/roots", json!({}));
    assert_eq!(roots["roots"], json!([]));
}

#[test]
fn a_workspace_adopts_a_folder_made_for_it() {
    let fixture = Fixture::new("ws-make");
    let mut client = fixture.client();
    let folder = fixture.dir.join("new/place");
    let folder = folder.to_str().unwrap();
    let refused = client.call_raw(
        "dev/workspace/create",
        json!({ "name": "place", "adopt": folder }),
    );
    let error = refused["error"]["message"].as_str().unwrap();
    assert!(
        error.contains("not an absolute path to a folder"),
        "{error}"
    );
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "place", "adopt": folder, "make": true }),
    );
    assert_eq!(made["kind"], "adopted", "{made}");
    assert!(std::path::Path::new(made["home"].as_str().unwrap()).is_dir());
}

#[test]
fn an_adopted_folder_keeps_its_conversation_and_the_old_wire() {
    let mut fixture = Fixture::new("ws-adopt");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.canonicalize().unwrap();
    let mut client = fixture.client();
    client.turn(json!({ "root": root, "raw": true, "note": "before" }));

    // Without a name, it is listed as a folder of its own.
    let folder = listed(&mut client, &repo);
    assert_eq!(folder["kind"], "folder");
    assert_eq!(folder["name"], "repo");
    assert_eq!(folder["sessions"]["stored"], true);
    assert_eq!(tree_paths(&folder), [root.as_str()]);

    let adopted = client.call(
        "dev/workspace/create",
        json!({ "name": "dev", "adopt": root }),
    );
    assert_eq!(adopted["kind"], "adopted");
    assert_eq!(adopted["home"], json!(repo));
    assert_eq!(adopted["cwd"], json!(repo));
    let taken = client.call_raw(
        "dev/workspace/create",
        json!({ "name": "dev", "adopt": root }),
    );
    assert!(taken["error"].is_object());
    let renamed = client.call(
        "dev/workspace/rename",
        json!({ "workspace": "dev", "name": "the dev tool" }),
    );
    assert_eq!(renamed["name"], "the dev tool");

    // What the plugin of today calls answers as before.
    fixture.restart(false);
    let mut client = fixture.client();
    let subscribed = client.call("dev/subscribe", json!({ "root": root }));
    let events = subscribed["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "turn_started" && e["note"] == "before")
    );
    let contexts = client.call("dev/contexts", json!({}));
    assert!(
        contexts["contexts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["kind"] == "local" && c["path"] == json!(repo))
    );
    let (response, _) = client.turn(json!({ "root": root, "raw": true, "note": "after" }));
    assert!(response.get("error").is_none(), "{response}");
    assert!(reviewed_files(&mut client, &repo).contains(&"A agent_output.txt".to_owned()));
    let workspace = listed(&mut client, &repo);
    assert_eq!(workspace["name"], "the dev tool");
    assert_eq!(workspace["trees"][0]["kind"], "home");
    let roots = client.call("dev/roots", json!({}));
    assert_eq!(roots["roots"][0]["workspace"], "the dev tool");
    // Its conversation is stored for its path, as before.
    let stored = fixture.dir.join("sessions");
    let stored: Vec<String> = std::fs::read_dir(stored)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(stored, [repo.to_str().unwrap().replace('/', "%2F")]);
    let meta: Value = serde_json::from_slice(
        &std::fs::read(
            fixture
                .dir
                .join("sessions")
                .join(&stored[0])
                .join("meta.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(meta.get("cwd").is_none(), "{meta}");
    assert!(git_out(&repo, &["status", "--porcelain"]).contains("agent_output.txt"));
}

#[test]
fn a_turn_at_work_in_one_tree_keeps_that_tree_alone() {
    let fixture = Fixture::with_agent("ws-at-work", " --dirs --resume");
    let mut client = fixture.client();
    let created = client.call("dev/workspace/create", json!({ "name": "w" }));
    let home = PathBuf::from(created["home"].as_str().unwrap());
    let alpha = clone_at(&home, "alpha");
    let beta = clone_at(&home, "beta");
    // Their one commit is on their remote: nothing of theirs is lost with them.
    for tree in [&alpha, &beta] {
        git(tree, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    // The agent writes a file of alpha as it was, then waits: alpha has nothing to lose.
    let note = format!("[edit {}] alpha\\n\n[ask]", alpha.join("README").display());
    let send = client.send(
        "dev/send",
        json!({ "root": home, "raw": true, "note": note }),
    );
    let permission = client.permission();
    client.allow(&permission);
    let ask = client.permission();

    client.call("dev/workspace/removeTree", json!({ "path": beta }));
    assert_eq!(
        tree_paths(&listed(&mut client, &home)),
        [alpha.to_str().unwrap()]
    );
    let refused = client.call_raw("dev/workspace/removeTree", json!({ "path": alpha }));
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("an agent turn is at work in it"),
        "{message}"
    );

    client.allow(&ask);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
}

#[test]
fn trees_carry_a_github_repo_only_when_their_remote_is_on_github() {
    let mut fixture = Fixture::new("ws-remotes");
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));
    let mut client = fixture.client();
    let created = client.call("dev/workspace/create", json!({ "name": "w" }));
    let home = PathBuf::from(created["home"].as_str().unwrap());
    let alpha = clone_at(&home, "alpha");
    let elsewhere = fixture.dir.join("remotes/beta");
    let beta = repo_at(&home, "beta", Some(elsewhere.to_str().unwrap()));
    let gamma = repo_at(
        &home,
        "gamma",
        Some("https://me:glpat-secret@gitlab.example.com/team/gamma.git"),
    );
    let delta = repo_at(&home, "delta", None);
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));

    let workspace = listed(&mut client, &home);
    let alpha_tree = tree(&workspace, &alpha);
    assert_eq!(alpha_tree["repo"], "acme/alpha");
    assert_eq!(alpha_tree["remote"], "https://github.com/acme/alpha.git");
    let beta_tree = tree(&workspace, &beta);
    assert_eq!(beta_tree.get("repo"), None, "{beta_tree}");
    assert_eq!(beta_tree["remote"], elsewhere.to_str().unwrap());
    let gamma_tree = tree(&workspace, &gamma);
    assert_eq!(gamma_tree.get("repo"), None);
    assert_eq!(
        gamma_tree["remote"],
        "https://gitlab.example.com/team/gamma.git"
    );
    let delta_tree = tree(&workspace, &delta);
    assert_eq!(
        (delta_tree.get("repo"), delta_tree.get("remote")),
        (None, None)
    );
    // Each sits on its default branch: no stack.
    for path in [&alpha, &beta, &gamma, &delta] {
        assert_eq!(tree(&workspace, path)["stack"], json!([]));
    }
    // What the watchers are told has each tree's branch, with no git run.
    let told = watcher.find(|m| {
        m["method"] == "dev/workspaces/changed"
            && m["params"]["workspaces"][0]["trees"]
                .as_array()
                .is_some_and(|trees| trees.len() == 4)
    });
    let told = &told["params"]["workspaces"][0];
    assert_eq!(tree(told, &delta)["branch"], "main");
    assert_eq!(tree(told, &alpha)["repo"], "acme/alpha");

    // No GitHub side: refused before any gh run.
    for method in ["dev/pr/threads", "dev/pr/submit", "dev/pr/resolve"] {
        let refused = client.call_raw(
            method,
            json!({ "root": beta, "event": "COMMENT", "thread": "T1", "resolved": true }),
        );
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("has no GitHub side: its remote") && message.contains("remotes/beta"),
            "{method}: {message}"
        );
    }
    let refused = client.call_raw("dev/pr/threads", json!({ "root": delta }));
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("it has no remote"), "{message}");

    // A branch with no commit of its own joins once it has one.
    git(&delta, &["checkout", "-q", "-b", "topic"]);
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    assert_eq!(
        tree(&listed(&mut client, &home), &delta)["stack"],
        json!([])
    );
    commit(&delta, "t.txt");
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    assert_eq!(
        tree(&listed(&mut client, &home), &delta)["stack"],
        json!([{ "branch": "topic", "base": "main", "auto": true }])
    );

    // What an older daemon kept is set right: a repository guessed from a
    // path, the default branch in a stack.
    drop(client);
    drop(watcher);
    fixture.restart(false);
    let state = fixture.dir.join("workspaces.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    for held in kept["workspaces"][0]["trees"].as_array_mut().unwrap() {
        if held["path"] == json!(beta) {
            held["repo"] = "remotes/beta".into();
            held["stack"] = json!([{ "branch": "main", "auto": true }]);
        }
    }
    fixture.client().call("dev/shutdown", json!({}));
    fixture.daemon.0.wait().unwrap();
    std::fs::write(&state, serde_json::to_vec(&kept).unwrap()).unwrap();
    fixture.daemon = common::spawn_daemon(&fixture.socket, &fixture.args, None, &[]);
    let mut client = fixture.client();
    assert_eq!(
        tree(&listed(&mut client, &home), &beta)["repo"],
        "remotes/beta"
    );
    let refreshed = client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    let beta_tree = tree(&refreshed, &beta);
    assert_eq!(beta_tree.get("repo"), None, "{beta_tree}");
    assert_eq!(beta_tree["stack"], json!([]));
}

#[test]
fn local_clones_are_linked_where_they_are_and_only_unlinked() {
    let fixture = Fixture::new("ws-link");
    let repo = fixture.repo.canonicalize().unwrap();
    let mut client = fixture.client();
    client.call("dev/workspace/create", json!({ "name": "w" }));
    client.call("dev/workspace/create", json!({ "name": "v" }));
    let home = PathBuf::from(listed_named(&mut client, "w")["home"].as_str().unwrap());

    // A conversation of a folder inside it, which unlinking must not touch.
    let sub = repo.join("sub");
    std::fs::create_dir(&sub).unwrap();
    client.turn(json!({ "root": sub, "raw": true, "note": "inside" }));

    let added = client.call(
        "dev/workspace/addTree",
        json!({ "workspace": "w", "path": repo }),
    );
    assert_eq!(added["attached"], false);
    assert_eq!(added["tree"], json!(repo));
    let again = client.call(
        "dev/workspace/addTree",
        json!({ "workspace": "w", "path": repo }),
    );
    assert_eq!(again["attached"], true);
    let workspace = listed(&mut client, &home);
    let linked = tree(&workspace, &repo);
    assert_eq!(linked["linked"], true);
    assert_eq!(linked["kind"], "clone");
    assert_eq!(linked.get("repo"), None);
    assert_eq!(tree_paths(&workspace), [repo.to_str().unwrap()]);

    let error = |client: &mut Client, workspace: &str, path: &Path| {
        let refused = client.call_raw(
            "dev/workspace/addTree",
            json!({ "workspace": workspace, "path": path }),
        );
        refused["error"]["message"].as_str().unwrap().to_owned()
    };
    assert!(error(&mut client, "v", &repo).contains("belongs to the workspace w"));
    let plain = fixture.dir.join("plain");
    std::fs::create_dir(&plain).unwrap();
    assert!(error(&mut client, "v", &plain).contains("is not a git working tree"));
    assert!(error(&mut client, "v", &sub).contains("is inside the git working tree"));
    let nested = repo_at(&repo, "vendored", None);
    assert!(error(&mut client, "v", &nested).contains("is inside the tree"));
    let refused = client.call_raw(
        "dev/workspace/addTree",
        json!({ "workspace": "v", "path": "relative/path" }),
    );
    assert_eq!(refused["error"]["code"], -32602);
    let talked = repo_at(&fixture.dir, "talked", None);
    client.turn(json!({ "root": talked, "raw": true, "note": "mine" }));
    assert!(error(&mut client, "v", &talked).contains("a conversation of its own"));

    // Removing it unlinks it, its uncommitted work and the conversation
    // inside it left alone, no force needed.
    std::fs::write(repo.join("wip.txt"), "wip\n").unwrap();
    client.call("dev/workspace/removeTree", json!({ "path": repo }));
    assert!(repo.join("wip.txt").exists() && repo.join(".git").exists());
    assert_eq!(
        tree_paths(&listed(&mut client, &home)),
        Vec::<String>::new()
    );
    let folder = listed(&mut client, &sub);
    assert_eq!(folder["kind"], "folder");
    assert_eq!(folder["sessions"]["stored"], true);

    // Linked again, deleting the workspace leaves it too.
    client.call(
        "dev/workspace/addTree",
        json!({ "workspace": "w", "path": repo }),
    );
    client.call(
        "dev/workspace/delete",
        json!({ "workspace": "w", "confirm": true }),
    );
    assert!(repo.join("wip.txt").exists() && repo.join("main.rs").exists());
}

#[test]
fn a_folder_of_clones_is_adopted_with_its_children() {
    let fixture = Fixture::new("ws-children");
    let mut client = fixture.client();
    let folder = fixture.dir.join("clones");
    let a = clone_at(&folder, "a");
    let b = repo_at(&folder, "b", None);
    std::fs::create_dir_all(folder.join("notes")).unwrap();
    let c = repo_at(&folder, "c", None);
    client.call("dev/workspace/create", json!({ "name": "other" }));
    client.call(
        "dev/workspace/addTree",
        json!({ "workspace": "other", "path": c }),
    );
    let folder = folder.canonicalize().unwrap();

    let refused = client.call_raw(
        "dev/workspace/create",
        json!({ "name": "x", "adopt_children": true }),
    );
    assert_eq!(refused["error"]["code"], -32602);
    let refused = client.call_raw(
        "dev/workspace/create",
        json!({ "name": "x", "adopt": a, "adopt_children": true }),
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is in a git repository")
    );

    let adopted = client.call(
        "dev/workspace/create",
        json!({ "name": "clones", "adopt": folder, "adopt_children": true }),
    );
    assert_eq!(adopted["kind"], "adopted");
    assert_eq!(adopted["home"], json!(folder));
    assert_eq!(adopted["cwd"], json!(folder));
    assert_eq!(
        tree_paths(&adopted),
        [a.to_str().unwrap(), b.to_str().unwrap()]
    );
    assert_eq!(adopted["skipped"][0]["path"], json!(c));
    assert_eq!(tree(&adopted, &a)["repo"], "acme/a");

    // A clone that appears later joins it.
    let d = repo_at(&folder, "d", None);
    let refreshed = client.call("dev/workspace/refresh", json!({ "workspace": "clones" }));
    assert_eq!(tree(&refreshed, &d)["auto"], true);

    // Removing one only unlinks it; so does deleting the workspace.
    std::fs::write(a.join("wip.txt"), "wip\n").unwrap();
    client.call("dev/workspace/removeTree", json!({ "path": a }));
    assert!(a.join("wip.txt").exists());
    client.call(
        "dev/workspace/delete",
        json!({ "workspace": "clones", "confirm": true }),
    );
    for kept in [&a, &b, &d] {
        assert!(kept.join("README").exists(), "{}", kept.display());
    }
}

#[test]
fn review_counts_per_tree_reach_the_watchers_of_roots() {
    let fixture = Fixture::with_agent("ws-counts", " --dirs --resume");
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));
    let mut client = fixture.client();
    let created = client.call("dev/workspace/create", json!({ "name": "w" }));
    let home = PathBuf::from(created["home"].as_str().unwrap());
    let alpha = clone_at(&home, "alpha");
    let beta = clone_at(&home, "beta");
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    let note = format!(
        "[edit {}] from alpha\n[edit {}] from beta",
        alpha.join("a.txt").display(),
        beta.join("b.txt").display()
    );
    let root = home.to_str().unwrap();
    client.turn(json!({ "root": root, "raw": true, "note": note }));

    let counts = |message: &Value| -> Option<Vec<(String, u64, u64)>> {
        if message["method"] != "dev/roots" {
            return None;
        }
        let entry = &message["params"]["roots"][0];
        let mut trees: Vec<(String, u64, u64)> = entry["trees"]
            .as_array()?
            .iter()
            .map(|t| {
                (
                    t["path"].as_str().unwrap().to_owned(),
                    t["review"].as_u64().unwrap(),
                    t["review_files"].as_u64().unwrap(),
                )
            })
            .collect();
        trees.sort();
        Some(trees)
    };
    let (a, b) = (
        alpha.to_str().unwrap().to_owned(),
        beta.to_str().unwrap().to_owned(),
    );
    let expect = |alpha: u64, beta: u64| vec![(a.clone(), alpha, alpha), (b.clone(), beta, beta)];
    // The turn's edits: a.txt and the agent's own output in alpha, its cwd.
    let both = expect(2, 1);
    watcher.find(|m| counts(m).as_ref() == Some(&both));
    let roots = client.call("dev/roots", json!({}));
    assert_eq!(
        counts(&json!({ "method": "dev/roots", "params": roots })),
        Some(both)
    );

    client.call("dev/approve", json!({ "root": alpha, "all": true }));
    let approved = expect(0, 1);
    watcher.find(|m| counts(m).as_ref() == Some(&approved));
    let seen = watcher.position(|m| counts(m).as_ref() == Some(&approved));
    client.call(
        "dev/unapprove",
        json!({ "root": alpha, "files": ["a.txt"] }),
    );
    let back = expect(1, 1);
    watcher.find(|m| counts(m).as_ref() == Some(&back));
    assert!(watcher.position(|m| counts(m).as_ref() == Some(&back)) > seen);
}

fn listed_named(client: &mut Client, name: &str) -> Value {
    let all = client.call("dev/workspaces", json!({}));
    all["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .cloned()
        .unwrap()
}

#[test]
fn a_background_subagents_edit_in_another_tree_is_counted_while_the_turn_runs() {
    let fixture = Fixture::with_agent("ws-live", " --dirs --resume");
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));
    let mut client = fixture.client();
    let created = client.call("dev/workspace/create", json!({ "name": "w" }));
    let home = PathBuf::from(created["home"].as_str().unwrap());
    let alpha = clone_at(&home, "alpha");
    let beta = clone_at(&home, "beta");
    client.call("dev/workspace/refresh", json!({ "workspace": "w" }));
    let note = format!(
        "[background] look around\n[subedit {}] from the subagent\n[ask]",
        beta.join("b.txt").display()
    );
    let root = home.to_str().unwrap();
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": note }),
    );
    let permission = client.permission();
    client.allow(&permission);
    let ask = client.permission();
    let (a, b) = (json!(alpha), json!(beta));
    watcher.find(|m| {
        let trees = &m["params"]["roots"][0]["trees"];
        m["method"] == "dev/roots"
            && trees.as_array().is_some_and(|trees| {
                trees
                    .iter()
                    .any(|t| t["path"] == b && t["review_files"] == 1)
                    && trees
                        .iter()
                        .any(|t| t["path"] == a && t["review_files"] == 0)
            })
    });
    client.allow(&ask);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
}
