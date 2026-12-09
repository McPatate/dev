//! Isolated sessions: a worktree and branch of their own, made at creation or
//! by promoting a shared session, landed back into the tree they came from,
//! and deleted only when that loses nothing.

use std::path::{Path, PathBuf};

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

fn error(response: &Value) -> String {
    response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error: {response}"))
        .to_owned()
}

/// Runs a raw turn in `session`, allowing its permission; returns its updates.
fn turn(fixture: &Fixture, session: &str, note: &str) -> Vec<Value> {
    let (response, notifications) = fixture.client().turn(raw(fixture.root(), session, note));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    updates(&notifications)
}

fn chunks(updates: &[Value]) -> String {
    updates
        .iter()
        .filter(|u| u["kind"] == "message")
        .filter_map(|u| u["text"].as_str())
        .collect()
}

/// The cwd the fake agent (with `--dirs`) says it runs in.
fn place(updates: &[Value]) -> String {
    let text = chunks(updates);
    let place = text
        .lines()
        .find_map(|line| line.strip_prefix("PLACE:"))
        .unwrap_or_else(|| panic!("no PLACE in {text}"));
    place.split(' ').next().unwrap().to_owned()
}

fn thought(updates: &[Value]) -> String {
    updates
        .iter()
        .find(|u| u["kind"] == "thought")
        .and_then(|u| u["text"].as_str())
        .expect("no thought")
        .to_owned()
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

fn workspace(client: &mut Client, home: &str) -> Value {
    let all = client.call("dev/workspaces", json!({}));
    all["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["home"] == home)
        .cloned()
        .unwrap_or_else(|| panic!("no workspace at {home} in {all}"))
}

fn review(client: &mut Client, tree: &str) -> Vec<String> {
    let review = client.call("dev/review", json!({ "root": tree }));
    let mut files: Vec<String> = review["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_owned())
        .collect();
    files.sort();
    files
}

/// The origin of the first lines of `path` in the review of `tree`.
fn origin(client: &mut Client, tree: &str, path: &str) -> Value {
    let file = client.call(
        "dev/reviewFile",
        json!({ "root": tree, "path": path, "fresh": true }),
    );
    let index = file["lines"][0]["origin"]
        .as_u64()
        .unwrap_or_else(|| panic!("{file}")) as usize;
    file["origins"][index].clone()
}

fn head(repo: &Path, name: &str) -> String {
    git_out(repo, &["rev-parse", name]).trim().to_owned()
}

/// Commits `file` with `text` in the tree `dir`, without hooks or signing.
fn commit(dir: &Path, file: &str, text: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git_out(dir, &["add", file]);
    git_out(
        dir,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", file],
    );
    head(dir, "HEAD")
}

/// That no commit reachable from `rev` has two parents.
fn assert_linear(repo: &Path, rev: &str) {
    let merges = git_out(repo, &["rev-list", "--min-parents=2", rev]);
    assert_eq!(merges, "", "merge commits in {rev}");
}

fn isolated_tree(entry: &Value) -> PathBuf {
    PathBuf::from(entry["isolated"]["tree"].as_str().unwrap())
}

#[test]
fn an_isolated_session_works_in_its_own_worktree_and_review() {
    let mut fixture = Fixture::with_agent("i-create", " --dirs --resume");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let branch = git_out(&repo, &["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_owned();
    let commit = head(&repo, "HEAD");
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    assert_eq!(oak["isolated"]["branch"], "dev/oak");
    assert_eq!(
        oak["isolated"]["from"],
        json!({ "tree": root, "branch": branch, "commit": commit })
    );
    assert!(
        tree.starts_with(fixture.dir.join("data/workspaces/repo")),
        "{tree:?}"
    );
    assert_eq!(
        git_out(&tree, &["branch", "--show-current"]).trim(),
        "dev/oak"
    );
    // The origin's uncommitted edit stays there.
    assert_eq!(
        std::fs::read_to_string(tree.join("main.rs")).unwrap(),
        "fn main() {}\n"
    );
    assert!(
        std::fs::read_to_string(repo.join("main.rs"))
            .unwrap()
            .contains("dev: print")
    );
    let events =
        client.call("dev/subscribe", json!({ "root": root, "session": "oak" }))["events"].clone();
    let note = &events[0];
    assert_eq!(note["kind"], "note");
    assert_eq!(note["isolated"]["dirty"], true);
    let text = note["text"].as_str().unwrap();
    assert!(
        text.contains("its uncommitted changes were not carried over"),
        "{text}"
    );
    assert!(text.contains(&commit[..12]), "{text}");

    // The workspace was adopted to hold it; the tree says whose it is.
    let listed = workspace(&mut client, &root);
    assert_eq!(listed["name"], "repo");
    let trees = listed["trees"].as_array().unwrap();
    let held = trees.iter().find(|t| t["path"] == json!(tree)).unwrap();
    assert_eq!(held["session"], json!({ "id": "1", "name": "oak" }));
    assert_eq!(held["from"], json!({ "tree": root, "branch": branch }));
    assert_eq!(
        held["stack"][0],
        json!({ "branch": "dev/oak", "base": branch })
    );
    assert_eq!(held["branch"], "dev/oak");

    let updates = turn(&fixture, "oak", "[edit notes.txt] from oak");
    assert_eq!(place(&updates), tree.to_str().unwrap());
    assert!(tree.join("notes.txt").exists() && !repo.join("notes.txt").exists());
    let mut files = review(&mut client, tree.to_str().unwrap());
    files.retain(|f| f != "agent_output.txt");
    assert_eq!(files, ["notes.txt"]);
    assert!(!review(&mut client, &root).contains(&"notes.txt".to_owned()));
    let main = turn(&fixture, "main", "hi");
    assert_eq!(place(&main), root, "main stays in the origin");

    // Kept across a restart, and the agent resumes where it was.
    drop(client);
    fixture.restart(false);
    let mut client = fixture.client();
    assert_eq!(isolated_tree(&entry(&mut client, &root, "oak")), tree);
    let again = turn(&fixture, "oak", "again");
    assert_eq!(place(&again), tree.to_str().unwrap());
    assert!(
        thought(&again).ends_with("(resumed)"),
        "{}",
        thought(&again)
    );
}

#[test]
fn shared_sessions_mix_their_edits_isolated_ones_do_not() {
    let fixture = Fixture::with_agent("i-mix", " --no-steering");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    create(
        &mut client,
        &root,
        json!({ "mode": "blank", "name": "shared" }),
    );
    turn(&fixture, "main", "[edit f.txt] from main");
    turn(&fixture, "shared", "[edit f.txt] from shared");
    // One file, last written by the other session: main's edit is gone.
    let text = std::fs::read_to_string(fixture.repo.join("f.txt")).unwrap();
    assert_eq!(text, "from shared");
    assert_eq!(origin(&mut client, &root, "f.txt")["session"], "shared");

    let own = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "name": "own", "isolated": true }),
    );
    let tree = isolated_tree(&own);
    turn(&fixture, "main", "[edit g.txt] from main");
    turn(&fixture, "own", "[edit g.txt] from own");
    assert_eq!(
        std::fs::read_to_string(fixture.repo.join("g.txt")).unwrap(),
        "from main"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("g.txt")).unwrap(),
        "from own"
    );
    let mains = origin(&mut client, &root, "g.txt");
    assert!(mains.get("session").is_none(), "{mains}");
    let owns = origin(&mut client, tree.to_str().unwrap(), "g.txt");
    assert_eq!(owns["session"], "own");
    assert!(!review(&mut client, tree.to_str().unwrap()).contains(&"f.txt".to_owned()));
}

#[test]
fn a_shared_session_is_promoted_and_goes_on_in_its_worktree() {
    let fixture = Fixture::with_agent("i-promote", " --dirs --resume --no-steering");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    create(&mut client, &root, json!({ "mode": "blank" }));
    let first = turn(&fixture, "oak", "first");
    let session = thought(&first);
    assert!(session.ends_with("(new)"), "{session}");
    let session = session.trim_end_matches(" (new)").to_owned();

    let mut busy = fixture.client();
    let running = busy.send("dev/send", raw(&root, "oak", "slow"));
    let permission = busy.permission();
    let isolate = json!({ "root": root, "session": "oak" });
    let refused = client.call_raw("dev/session/isolate", isolate.clone());
    assert!(error(&refused).contains("a turn is running"), "{refused}");
    busy.allow(&permission);
    busy.response(running);

    let refused = client.call_raw(
        "dev/session/isolate",
        json!({ "root": root, "session": "main" }),
    );
    assert!(
        error(&refused).contains("the main session is not isolated"),
        "{refused}"
    );
    let promoted = client.call("dev/session/isolate", isolate.clone());
    let tree = isolated_tree(&promoted);
    assert_eq!(promoted["isolated"]["branch"], "dev/oak");
    let refused = client.call_raw("dev/session/isolate", isolate);
    assert!(
        error(&refused).contains("has its own worktree already"),
        "{refused}"
    );

    let next = turn(&fixture, "oak", "where now");
    assert_eq!(place(&next), tree.to_str().unwrap());
    assert_eq!(
        thought(&next),
        format!("{session} (resumed)"),
        "the same native session"
    );
    assert_eq!(echoed_prompt(&next).lines().last(), Some("where now"));
    let events =
        client.call("dev/subscribe", json!({ "root": root, "session": "oak" }))["events"].clone();
    let notes: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "note")
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert!(
        notes
            .iter()
            .any(|n| n.starts_with("moved into its own worktree")),
        "{notes:?}"
    );
    assert!(
        notes.iter().any(|n| n.starts_with("the agent runs in")),
        "{notes:?}"
    );
}

#[test]
fn a_promoted_session_whose_agent_cannot_resume_is_handed_over() {
    let fixture = Fixture::with_agent("i-handover", " --no-steering");
    let root = fixture.root().to_owned();
    let mut client = fixture.client();
    create(&mut client, &root, json!({ "mode": "blank" }));
    turn(&fixture, "oak", "remember the parser");
    client.call(
        "dev/session/isolate",
        json!({ "root": root, "session": "oak" }),
    );
    let next = turn(&fixture, "oak", "go on");
    let prompt = echoed_prompt(&next);
    assert!(prompt.contains("remember the parser"), "{prompt}");
    assert!(prompt.ends_with("go on"), "{prompt}");
    let notes: Vec<&str> = next
        .iter()
        .filter(|u| u["kind"] == "note")
        .map(|u| u["text"].as_str().unwrap())
        .collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("could not resume its session")),
        "{notes:?}"
    );
    assert!(next.iter().all(|u| u["kind"] != "error"), "{next:?}");
}

#[test]
fn landing_fast_forwards_or_rebases_and_refuses_what_it_cannot_do_cleanly() {
    let fixture = Fixture::with_agent("i-land", " --no-steering");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let branch = git_out(&repo, &["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_owned();
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let land = |client: &mut Client, confirm: bool| {
        client.call_raw(
            "dev/session/land",
            json!({ "root": root, "session": "oak", "confirm": confirm }),
        )
    };
    assert!(error(&land(&mut client, true)).contains("nothing to land"));

    let tip = commit(&tree, "a.txt", "a\n");
    assert!(error(&land(&mut client, false)).contains("send confirm: true"));
    assert_eq!(head(&repo, "HEAD"), head(&repo, "HEAD"), "nothing moved");
    let landed = land(&mut client, true)["result"].clone();
    assert_eq!(landed["how"], "fast-forward", "{landed}");
    assert_eq!(landed["commit"], tip);
    assert_eq!(landed["into"], branch);
    assert_eq!(head(&repo, "HEAD"), tip);
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "a\n");
    // What it landed waits for review in the origin, as `dev/roots` tells per tree.
    let roots = client.call("dev/roots", json!({}));
    let origin = roots["roots"][0]["trees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["path"] == json!(repo.canonicalize().unwrap()))
        .cloned()
        .unwrap_or_else(|| panic!("{roots}"));
    assert_eq!(origin["review_files"], 1, "{roots}");
    let by = self::origin(&mut client, &root, "a.txt");
    assert_eq!(by, json!({ "author": "user", "landed": "dev/oak" }));
    let main_rs = std::fs::read_to_string(repo.join("main.rs")).unwrap();
    assert!(
        main_rs.contains("dev: print"),
        "the origin's own edit stays"
    );

    // Both moved on: the session's commits are replayed onto the origin's.
    std::fs::write(tree.join("b.txt"), "b\n").unwrap();
    git_out(&tree, &["add", "b.txt"]);
    git_out(
        &tree,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Ada",
            "-c",
            "user.email=ada@example.com",
            "commit",
            "-q",
            "--date=2001-02-03T04:05:06+0100",
            "-m",
            "add b\n\nwith a body",
        ],
    );
    let source = head(&tree, "HEAD");
    commit(&tree, "b2.txt", "b2\n");
    let theirs = commit(&repo, "c.txt", "c\n");
    let landed = land(&mut client, true)["result"].clone();
    assert_eq!(landed["how"], "rebase", "{landed}");
    assert_eq!(landed["commits"], 2, "{landed}");
    let landed_at = head(&repo, "HEAD");
    assert_eq!(landed["commit"], landed_at);
    assert_linear(&repo, "HEAD");
    assert_eq!(
        head(&repo, "HEAD~2"),
        theirs,
        "on top of the origin's commit"
    );
    let kept = |dir: &Path, commit: &str| {
        git_out(
            dir,
            &[
                "log",
                "-1",
                "--date=raw",
                "--format=%an <%ae> %ad%n%B",
                commit,
            ],
        )
    };
    assert_eq!(kept(&repo, "HEAD~1"), kept(&tree, &source));
    assert_eq!(
        kept(&repo, "HEAD~1"),
        "Ada <ada@example.com> 981169506 +0100\nadd b\n\nwith a body\n\n"
    );
    assert_eq!(
        git_out(&repo, &["log", "-1", "--format=%cn", "HEAD~1"]),
        "test\n"
    );
    assert!(repo.join("b.txt").exists() && repo.join("c.txt").exists());
    // The session's branch follows, its worktree with it.
    assert_eq!(landed["branch_commit"], landed_at);
    assert_eq!(head(&repo, "refs/heads/dev/oak"), landed_at);
    assert_eq!(head(&tree, "HEAD"), landed_at);
    assert!(tree.join("c.txt").exists());
    assert_eq!(git_out(&tree, &["status", "--porcelain"]), "");

    // A commit touching the file the origin has uncommitted changes to.
    commit(&tree, "main.rs", "fn main() { println!(\"oak\"); }\n");
    let refused = land(&mut client, true);
    assert!(
        error(&refused).contains("uncommitted changes in"),
        "{refused}"
    );
    assert!(
        std::fs::read_to_string(repo.join("main.rs"))
            .unwrap()
            .contains("dev: print")
    );
    git_out(&tree, &["reset", "-q", "--hard", "HEAD~1"]);

    // A conflict.
    commit(&tree, "d.txt", "from oak\n");
    commit(&repo, "d.txt", "from main\n");
    let before = head(&repo, "HEAD");
    let session = head(&tree, "HEAD");
    let refused = land(&mut client, true);
    let message = error(&refused);
    assert!(message.contains("conflicts in d.txt"), "{message}");
    assert!(message.contains("nothing moved"), "{message}");
    let by_hand = format!("`git -C {} rebase {branch}`", tree.display());
    assert!(message.contains(&by_hand), "{message}");
    assert_eq!(head(&repo, "HEAD"), before);
    assert_eq!(head(&repo, "refs/heads/dev/oak"), session);
    assert_eq!(
        std::fs::read_to_string(repo.join("d.txt")).unwrap(),
        "from main\n"
    );
    assert_eq!(git_out(&tree, &["status", "--porcelain"]), "");

    // Uncommitted work in its worktree, and a turn of a session sharing the origin.
    git_out(&tree, &["reset", "-q", "--hard", "HEAD~1"]);
    std::fs::write(tree.join("e.txt"), "e\n").unwrap();
    assert!(error(&land(&mut client, true)).contains("uncommitted changes, which landing"));
    std::fs::remove_file(tree.join("e.txt")).unwrap();
    commit(&tree, "e.txt", "e\n");
    let mut busy = fixture.client();
    let running = busy.send("dev/send", raw(&root, "main", "busy"));
    let permission = busy.permission();
    assert!(error(&land(&mut client, true)).contains("a turn of the session main runs"));
    busy.allow(&permission);
    busy.response(running);
    assert_eq!(land(&mut client, true)["result"]["how"], "rebase");
    assert_linear(&repo, "HEAD");
}

#[test]
fn deleting_an_isolated_session_never_loses_work_unless_forced() {
    let fixture = Fixture::with_agent("i-delete", " --no-steering");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let delete = |client: &mut Client, session: &str, force: bool| {
        client.call_raw(
            "dev/session/delete",
            json!({ "root": root, "session": session, "confirm": true, "force": force }),
        )
    };
    let refused = client.call_raw("dev/workspace/removeTree", json!({ "path": tree }));
    assert!(
        error(&refused).contains("is the worktree of the session oak"),
        "{refused}"
    );

    std::fs::write(tree.join("draft.txt"), "x\n").unwrap();
    assert!(error(&delete(&mut client, "oak", false)).contains("has uncommitted changes"));
    std::fs::remove_file(tree.join("draft.txt")).unwrap();
    commit(&tree, "work.txt", "work\n");
    let refused = delete(&mut client, "oak", false);
    assert!(
        error(&refused).contains("has 1 commit neither in"),
        "{refused}"
    );

    // Closed, it keeps its worktree.
    client.call(
        "dev/session/close",
        json!({ "root": root, "session": "oak" }),
    );
    assert!(tree.is_dir());
    assert!(delete(&mut client, "oak", true).get("error").is_none());
    assert!(!tree.exists());
    assert_eq!(git_out(&repo, &["branch", "--list", "dev/oak"]), "");
    assert!(!git_out(&repo, &["worktree", "list"]).contains(tree.to_str().unwrap()));
    let listed = workspace(&mut client, &root);
    assert!(
        listed["trees"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["path"] != json!(tree))
    );

    // A clean one goes without force.
    let cedar = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true, "name": "cedar" }),
    );
    let tree = isolated_tree(&cedar);
    assert!(delete(&mut client, "cedar", false).get("error").is_none());
    assert!(!tree.exists());
}

#[test]
fn a_fork_is_isolated_with_its_source_conversation() {
    let fixture = Fixture::with_agent("i-fork", " --fork --resume --dirs");
    let root = fixture.root().to_owned();
    turn(&fixture, "main", "the parser is slow");
    let mut client = fixture.client();
    let oak = create(&mut client, &root, json!({ "isolated": true }));
    assert_eq!(oak["origin"]["from"], "main");
    let tree = isolated_tree(&oak);
    let events =
        client.call("dev/subscribe", json!({ "root": root, "session": "oak" }))["events"].clone();
    assert!(
        events[0]["isolated"].is_object(),
        "the first note: {events}"
    );
    let side = turn(&fixture, "oak", "speed it up");
    assert_eq!(place(&side), tree.to_str().unwrap());
    let refused = client.call_raw(
        "dev/session/create",
        json!({ "root": root, "tree": "/elsewhere" }),
    );
    assert!(error(&refused).contains("give isolated: true"), "{refused}");
    let refused = client.call_raw(
        "dev/session/create",
        json!({ "root": root, "isolated": true, "tree": tree }),
    );
    assert!(
        error(&refused).contains("no tree of this workspace"),
        "{refused}"
    );
}

#[test]
fn a_dry_run_tells_what_landing_would_do_and_changes_nothing() {
    let fixture = Fixture::with_agent("i-dry", " --no-steering");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let branch = git_out(&repo, &["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_owned();
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let dry = |client: &mut Client| {
        client.call_raw(
            "dev/session/land",
            json!({ "root": root, "session": "oak", "dry_run": true }),
        )
    };
    let squash = |client: &mut Client| {
        client.call_raw(
            "dev/session/land",
            json!({ "root": root, "session": "oak", "dry_run": true, "squash": true }),
        )
    };
    assert!(error(&dry(&mut client)).contains("nothing to land"));
    commit(&tree, "a.txt", "a\n");
    commit(&tree, "b.txt", "b\n");
    let before = head(&repo, "HEAD");
    let told = dry(&mut client)["result"].clone();
    assert_eq!(
        told,
        json!({
            "dry_run": true, "how": "fast-forward", "branch": "dev/oak", "into": branch,
            "tree": repo.canonicalize().unwrap(), "commits": 2, "conflicts": [],
        })
    );
    assert_eq!(head(&repo, "HEAD"), before, "nothing moved");
    assert!(!repo.join("a.txt").exists());

    commit(&repo, "c.txt", "c\n");
    let told = dry(&mut client)["result"].clone();
    assert_eq!(told["how"], "rebase", "{told}");
    assert_eq!(told["commits"], 2);
    assert_eq!(told["conflicts"], json!([]));
    let told = squash(&mut client)["result"].clone();
    assert_eq!(told["how"], "squash", "{told}");
    assert_eq!(told["commits"], 2);
    let before = head(&repo, "HEAD");
    // The same refusals as a landing.
    commit(&tree, "main.rs", "fn main() { println!(\"oak\"); }\n");
    assert!(error(&dry(&mut client)).contains("uncommitted changes in"));
    git_out(&tree, &["reset", "-q", "--hard", "HEAD~1"]);
    std::fs::write(tree.join("e.txt"), "e\n").unwrap();
    assert!(error(&dry(&mut client)).contains("uncommitted changes, which landing"));
    std::fs::remove_file(tree.join("e.txt")).unwrap();
    assert_eq!(head(&repo, "HEAD"), before);
    assert_eq!(dry(&mut client)["result"]["how"], "rebase");

    // A conflict is told, not refused.
    commit(&tree, "d.txt", "from oak\n");
    commit(&repo, "d.txt", "from main\n");
    let before = head(&repo, "HEAD");
    for told in [dry(&mut client), squash(&mut client)] {
        let told = told["result"].clone();
        assert_eq!(told["conflicts"], json!(["d.txt"]), "{told}");
    }
    assert_eq!(head(&repo, "HEAD"), before);
    assert_eq!(
        std::fs::read_to_string(repo.join("d.txt")).unwrap(),
        "from main\n"
    );
}

#[test]
fn landed_changes_keep_their_authors_and_approvals() {
    let fixture = Fixture::with_agent("i-carry", " --no-steering");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let worktree = tree.to_str().unwrap().to_owned();
    turn(&fixture, "oak", "[edit agent.txt] by oak\\nmore");
    turn(
        &fixture,
        "oak",
        "[edit part.txt] one\\ntwo\\nthree\\nfour\\nfive",
    );
    turn(&fixture, "oak", "[edit done.txt] approved");
    std::fs::write(tree.join("user.txt"), "by the user\n").unwrap();
    assert_eq!(
        review(&mut client, &worktree),
        [
            "agent.txt",
            "agent_output.txt",
            "done.txt",
            "part.txt",
            "user.txt"
        ]
    );
    // done.txt is approved, part.txt partly: its first lines alone.
    client.call(
        "dev/approve",
        json!({ "root": worktree, "files": [
            { "path": "done.txt", "content": "approved" },
            { "path": "part.txt", "content": "one\ntwo" },
        ] }),
    );
    git_out(&tree, &["add", "-A"]);
    git_out(
        &tree,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "oak's work",
        ],
    );

    let landed = client.call(
        "dev/session/land",
        json!({ "root": root, "session": "oak", "confirm": true }),
    );
    assert_eq!(landed["how"], "fast-forward", "{landed}");
    assert_eq!(landed["commits"], 1);
    assert_eq!(
        landed["review"],
        json!({
            "approved": ["done.txt"],
            "partly": ["part.txt"],
            "to_review": ["agent.txt", "agent_output.txt", "user.txt"],
        })
    );
    assert_eq!(
        review(&mut client, &root),
        ["agent.txt", "agent_output.txt", "part.txt", "user.txt"]
    );
    let agent = origin(&mut client, &root, "agent.txt");
    assert_eq!(agent["author"], "agent", "{agent}");
    assert_eq!(agent["session"], "oak");
    assert_eq!(agent["turn"], 1);
    assert_eq!(agent["landed"], "dev/oak");
    assert!(agent["tool"].is_string(), "{agent}");
    let user = origin(&mut client, &root, "user.txt");
    assert_eq!(user, json!({ "author": "user", "landed": "dev/oak" }));
    let part = client.call(
        "dev/reviewFile",
        json!({ "root": root, "path": "part.txt", "fresh": true }),
    );
    assert_eq!(part["before"], "one\ntwo", "{part}");
    assert_eq!(part["lines"][0]["start"], 2, "{part}");
    assert_eq!(part["origins"][0]["session"], "oak");
    // A carried approval is given back as any other.
    let back = client.call(
        "dev/unapprove",
        json!({ "root": root, "files": ["done.txt"] }),
    );
    assert_eq!(back["unapproved"], json!(["done.txt"]), "{back}");
}

#[test]
fn a_squash_lands_the_sessions_work_as_one_commit() {
    let fixture = Fixture::with_agent("i-squash", " --no-steering");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let land = |client: &mut Client, extra: Value| {
        let mut params = json!({ "root": root, "session": "oak", "confirm": true });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        client.call_raw("dev/session/land", params)
    };
    commit(&tree, "a.txt", "a\n");
    commit(&tree, "b.txt", "b\n");
    let old = commit(&repo, "c.txt", "c\n");
    let refused = land(&mut client, json!({ "message": "x" }));
    assert!(
        error(&refused).contains("message goes with squash"),
        "{refused}"
    );
    assert_eq!(head(&repo, "HEAD"), old);

    let landed = land(&mut client, json!({ "squash": true }))["result"].clone();
    assert_eq!(landed["how"], "squash", "{landed}");
    assert_eq!(landed["commits"], 2);
    let squashed = head(&repo, "HEAD");
    assert_eq!(landed["commit"], squashed);
    assert_eq!(head(&repo, "HEAD~1"), old, "one commit on top");
    assert_linear(&repo, "HEAD");
    let message = git_out(&repo, &["log", "-1", "--format=%an <%ae>%n%B"]);
    assert_eq!(
        message.trim_end(),
        "test <test@example.com>\na.txt\n\n* a.txt\n* b.txt"
    );
    for file in ["a.txt", "b.txt", "c.txt"] {
        assert!(repo.join(file).exists(), "{file}");
    }
    assert_eq!(head(&repo, "refs/heads/dev/oak"), squashed);
    assert_eq!(head(&tree, "HEAD"), squashed);
    assert!(tree.join("c.txt").exists());

    // With a message, and the origin not moved: still one commit.
    commit(&tree, "d.txt", "d\n");
    commit(&tree, "e.txt", "e\n");
    let landed = land(
        &mut client,
        json!({ "squash": true, "message": "Add d and e" }),
    )["result"]
        .clone();
    assert_eq!(landed["how"], "squash", "{landed}");
    assert_eq!(head(&repo, "HEAD~1"), squashed);
    assert_eq!(
        git_out(&repo, &["log", "-1", "--format=%B"]).trim_end(),
        "Add d and e"
    );
    assert!(repo.join("e.txt").exists());
    let refused = land(&mut client, json!({ "squash": true }));
    assert!(error(&refused).contains("nothing to land"), "{refused}");
}

#[test]
fn the_review_is_carried_over_a_rebase_and_a_squash() {
    let fixture = Fixture::with_agent("i-carry-rebase", " --no-steering");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let worktree = tree.to_str().unwrap().to_owned();
    let commit_all = |message: &str| {
        git_out(&tree, &["add", "-A"]);
        git_out(
            &tree,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", message],
        );
    };
    turn(&fixture, "oak", "[edit agent.txt] by oak");
    turn(&fixture, "oak", "[edit done.txt] approved");
    client.call(
        "dev/approve",
        json!({ "root": worktree, "files": [{ "path": "done.txt", "content": "approved" }] }),
    );
    commit_all("oak's work");
    commit(&repo, "c.txt", "c\n");

    let landed = client.call(
        "dev/session/land",
        json!({ "root": root, "session": "oak", "confirm": true }),
    );
    assert_eq!(landed["how"], "rebase", "{landed}");
    assert_eq!(
        landed["review"]["approved"],
        json!(["done.txt"]),
        "{landed}"
    );
    let to_review = landed["review"]["to_review"].clone();
    assert_eq!(
        to_review,
        json!(["agent.txt", "agent_output.txt"]),
        "{landed}"
    );
    let agent = origin(&mut client, &root, "agent.txt");
    assert_eq!(agent["author"], "agent", "{agent}");
    assert_eq!(agent["session"], "oak");
    assert_eq!(agent["landed"], "dev/oak");
    assert!(!review(&mut client, &root).contains(&"done.txt".to_owned()));
    // The worktree followed: what the origin brought in waits for no review there.
    assert!(tree.join("c.txt").exists());
    assert_eq!(
        review(&mut client, &worktree),
        ["agent.txt", "agent_output.txt"]
    );

    turn(&fixture, "oak", "[edit more.txt] more");
    client.call(
        "dev/approve",
        json!({ "root": worktree, "files": [{ "path": "more.txt", "content": "more" }] }),
    );
    commit_all("wip");
    commit(&repo, "d.txt", "d\n");
    let landed = client.call(
        "dev/session/land",
        json!({ "root": root, "session": "oak", "confirm": true, "squash": true }),
    );
    assert_eq!(landed["how"], "squash", "{landed}");
    assert_eq!(
        landed["review"]["approved"],
        json!(["more.txt"]),
        "{landed}"
    );
    assert!(!review(&mut client, &root).contains(&"more.txt".to_owned()));
    assert!(!review(&mut client, &worktree).contains(&"d.txt".to_owned()));
}

#[test]
fn a_landing_whose_commits_cannot_be_signed_is_refused() {
    let fixture = Fixture::with_agent("i-sign", " --no-steering");
    let root = fixture.root().to_owned();
    let repo = fixture.repo.clone();
    // The fixture's repo signs its commits with `gpg.program = false`.
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let land = |client: &mut Client, extra: Value| {
        let mut params = json!({ "root": root, "session": "oak", "confirm": true });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        client.call_raw("dev/session/land", params)
    };
    // A fast-forward writes no commit.
    commit(&tree, "a.txt", "a\n");
    let landed = land(&mut client, json!({}))["result"].clone();
    assert_eq!(landed["how"], "fast-forward", "{landed}");

    commit(&tree, "b.txt", "b\n");
    let before = commit(&repo, "c.txt", "c\n");
    let session = head(&tree, "HEAD");
    for extra in [
        json!({}),
        json!({ "squash": true }),
        json!({ "dry_run": true }),
    ] {
        let refused = land(&mut client, extra.clone());
        let message = error(&refused);
        assert!(
            message.contains("unlock your signing key, then land again"),
            "{extra}: {message}"
        );
        assert_eq!(head(&repo, "HEAD"), before);
        assert_eq!(head(&repo, "refs/heads/dev/oak"), session);
        assert!(!repo.join("b.txt").exists());
    }

    // A signer that works signs the replayed commits, as `git rebase` would.
    let signer = fixture.dir.join("gpg-ok");
    std::fs::write(
        &signer,
        "#!/bin/sh\ncat >/dev/null\nprintf '\\n[GNUPG:] SIG_CREATED D 1 8 00 0 FP\\n' >&2\nprintf '%s\\n' '-----BEGIN PGP SIGNATURE-----' 'dGVzdA==' '-----END PGP SIGNATURE-----'\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&signer, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&repo, &["config", "gpg.program", signer.to_str().unwrap()]);
    let landed = land(&mut client, json!({}))["result"].clone();
    assert_eq!(landed["how"], "rebase", "{landed}");
    let raw = git_out(&repo, &["cat-file", "commit", "HEAD"]);
    assert!(raw.contains("\ngpgsig "), "{raw}");
    assert_linear(&repo, "HEAD");
}

#[test]
fn an_isolated_sessions_edits_are_counted_while_its_turn_runs() {
    let fixture = Fixture::with_agent("i-live", " --dirs --resume");
    let root = fixture.root().to_owned();
    let mut watcher = fixture.client();
    watcher.call("dev/watch", json!({}));
    let mut client = fixture.client();
    let oak = create(
        &mut client,
        &root,
        json!({ "name": "oak", "mode": "blank", "isolated": true }),
    );
    let tree = isolated_tree(&oak);
    let send = client.send("dev/send", raw(&root, "oak", "[edit w.txt] w\\n\n[ask]"));
    let permission = client.permission();
    client.allow(&permission);
    let ask = client.permission();
    let path = json!(tree);
    let counted = |m: &Value| -> bool {
        m["method"] == "dev/roots"
            && m["params"]["roots"][0]["trees"]
                .as_array()
                .is_some_and(|trees| {
                    trees
                        .iter()
                        .any(|t| t["path"] == path && t["review_files"] == 1)
                })
    };
    watcher.find(counted);
    let listed = client.call("dev/workspaces", json!({}));
    let entry = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|w| w["trees"].as_array().unwrap())
        .find(|t| t["path"] == path)
        .cloned()
        .unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(entry["review_files"], 1, "{entry}");
    client.allow(&ask);
    assert_eq!(client.response(send)["result"]["stop_reason"], "end_turn");
}
