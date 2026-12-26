//! `[flow]`: a Backlog card is a conversation with the planner, the plan has
//! phases, and the council comments on it before a person queues it.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harn::serve::App;
use serde_json::{json, Value};
use tiny_http::Method;

/// A question is answered in plain text; anything else gets a plan whose body
/// carries the secret, to show it is hidden from the council.
const AGENT: &str = r###"#!/bin/sh
D=$(dirname "$0")
printf '%s\n=== end of call ===\n' "$*" >> "$D/prompts"
emit() { printf '{"type":"result","is_error":false,"result":"%s","session_id":"s1","num_turns":1,"total_cost_usd":0.01,"usage":{"input_tokens":10,"output_tokens":5}}\n' "$1"; }
case "$*" in
  *"Review the change on this branch"*) emit '## Plano de teste manual\nVERDICT: {\"verdict\": \"approve\"}' ;;
  *"only this phase now: ## Phase 2"*) if [ -f "$D/fixed" ]; then echo ok > b.txt; else echo broken > b.txt; fi; emit ok ;;
  *"only this phase now: ## Phase 1"*) echo ok > a.txt; emit ok ;;
  *"why one phase"*) emit 'Because it is small.' ;;
  *) emit 'PLAN: {\"title\": \"Planned\", \"body\": \"## Phase 1: do it with s3cret-value-123\"}' ;;
esac
"###;

/// Keeps what it was given, then answers with one seat (or none).
const COUNCIL: &str = r#"#!/bin/sh
D=$(dirname "$0")
for a in "$@"; do case "$a" in --file=*) cp "${a#--file=}" "$D/council-saw" ;; esac; done
if [ -f "$D/council-down" ]; then
  echo '{"round1":{"kimi":{"status":"error","error":"no key"}}}'
else
  echo '{"round1":{"kimi":{"status":"success","model":"m1","response":"Add a test."}}}'
fi
"#;

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    app: Arc<App>,
}

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    script(&root.join("fake-agent"), AGENT);
    script(&root.join("council"), COUNCIL);
    std::fs::write(
        repo.join("harn.toml"),
        format!(
            "checks = [\"! grep -q broken b.txt\"]\nmax_attempts = 1\n[flow]\ncouncil = [\"{}\"]\n[agent]\ncommand = \"{}\"\n\
             [agent.env]\nAPI_TOKEN = \"s3cret-value-123\"\n",
            root.join("council").display(),
            root.join("fake-agent").display()
        ),
    )
    .unwrap();
    let status = Command::new("sh")
        .arg("-c")
        .arg(
            "git init -q -b main && git config user.email t@e.com && git config user.name t \
             && git config commit.gpgsign false && git add -A && git commit -qm init",
        )
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(status.success());
    let app = App::new(root.join("home"));
    call(
        &app,
        Method::Post,
        "/api/projects",
        json!({ "path": repo, "name": "p" }),
    );
    Env {
        _dir: dir,
        root,
        app,
    }
}

fn call(app: &App, method: Method, url: &str, body: Value) -> Value {
    let (code, v) = app.handle(&method, url, &body.to_string());
    assert_eq!(code, 200, "{method} {url}: {v}");
    v
}

/// A card in Backlog, planned once.
fn planned_card(e: &Env) -> (String, Value) {
    let t = call(
        &e.app,
        Method::Post,
        "/api/tasks",
        json!({ "project": "p", "title": "add a flag", "column": "backlog" }),
    );
    let url = format!("/api/tasks/{}", t["id"].as_str().unwrap());
    call(&e.app, Method::Post, &format!("{url}/plan"), json!(null));
    let t = idle(e, &url);
    (url, t)
}

/// Waits for the planner to finish.
fn idle(e: &Env, url: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let t = call(&e.app, Method::Get, url, json!(null));
        if t["planning"] == false {
            return t;
        }
        assert!(Instant::now() < deadline, "timed out: {t}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn chat(e: &Env, url: &str) -> Vec<Value> {
    call(&e.app, Method::Get, &format!("{url}/chat"), json!(null))
        .as_array()
        .unwrap()
        .clone()
}

fn read(e: &Env, name: &str) -> String {
    std::fs::read_to_string(e.root.join(name)).unwrap_or_default()
}

#[test]
fn a_plan_stays_in_backlog_with_the_councils_opinion() {
    let e = setup();
    let (url, t) = planned_card(&e);
    assert_eq!(t["column"], "backlog", "{t}");
    assert!(t["error"].is_null(), "{t}");
    let said = chat(&e, &url);
    let opinion = said.iter().find(|c| c["author"] == "council").unwrap();
    assert!(opinion["text"].as_str().unwrap().contains("Add a test."));
    assert!(opinion["text"].as_str().unwrap().contains("kimi"));
    assert!(
        read(&e, "prompts").contains("## Phase 1"),
        "phase format asked"
    );
    assert!(read(&e, "prompts").contains("dispatched worker"));
    let seen = read(&e, "council-saw");
    assert!(seen.contains("## Phase 1"), "{seen}");
    assert!(!seen.contains("s3cret-value-123"), "{seen}");
}

#[test]
fn a_question_is_answered_in_the_same_session_and_keeps_the_plan() {
    let e = setup();
    let (url, before) = planned_card(&e);
    call(
        &e.app,
        Method::Post,
        &format!("{url}/chat"),
        json!({ "text": "why one phase?" }),
    );
    let after = idle(&e, &url);
    assert_eq!(after["body"], before["body"], "{after}");
    assert!(after["error"].is_null(), "{after}");
    let said = chat(&e, &url);
    let last = said.last().unwrap();
    assert_eq!(last["author"], "planner", "{last}");
    assert_eq!(last["text"], "Because it is small.");
    let prompts = read(&e, "prompts");
    let second = prompts.split("=== end of call ===").nth(1).unwrap();
    assert!(second.contains("--resume s1"), "{second}");
    assert!(
        second.contains("Add a test."),
        "the planner sees the council"
    );
}

#[test]
fn a_silent_council_is_reported_and_the_plan_stands() {
    let e = setup();
    std::fs::write(e.root.join("council-down"), "").unwrap();
    let (url, t) = planned_card(&e);
    assert_eq!(t["title"], "Planned", "{t}");
    assert!(t["error"].is_null(), "{t}");
    assert!(chat(&e, &url)
        .iter()
        .any(|c| c["author"] == "council" && c["kind"] == "error"));
}

#[test]
fn a_retried_card_skips_the_phases_already_committed() {
    let e = setup();
    let t = call(
        &e.app,
        Method::Post,
        "/api/tasks",
        json!({
            "project": "p",
            "title": "two files",
            "body": "## Phase 1: a\n\n## Phase 2: b",
            "column": "ready",
        }),
    );
    let url = format!("/api/tasks/{}", t["id"].as_str().unwrap());
    drive(&e, &url, "failed");
    std::fs::write(e.root.join("fixed"), "").unwrap();
    call(
        &e.app,
        Method::Post,
        &format!("{url}/chat"),
        json!({ "text": "try again" }),
    );
    drive(&e, &url, "review");
    let review = chat(&e, &url)
        .into_iter()
        .rfind(|c| c["kind"] == "review")
        .unwrap();
    assert_eq!(review["text"], "## Plano de teste manual", "{review}");
    assert_eq!(review["meta"]["report"], true, "{review}");
    let prompts = read(&e, "prompts");
    let count = |n: u8| {
        prompts
            .matches(&format!("only this phase now: ## Phase {n}"))
            .count()
    };
    assert_eq!((count(1), count(2)), (1, 2), "{prompts}");
}

/// Ticks the worker until the card reaches `column`.
fn drive(e: &Env, url: &str, column: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        e.app.tick().unwrap();
        let t = call(&e.app, Method::Get, url, json!(null));
        if t["column"] == column {
            return;
        }
        assert!(Instant::now() < deadline, "timed out: {t}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

const GH: &str = r#"#!/bin/sh
D=$(dirname "$0")/..
case "$1 $2" in
  "pr create") printf '%s\n' "$@" >> "$D/gh-created"; echo https://github.com/o/r/pull/1 ;;
  *) echo '{"state":"OPEN"}' ;;
esac
"#;

fn sh(dir: &Path, cmd: &str) -> String {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{cmd}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A card in Review, with a bare `origin` and a fake `gh` on the PATH.
fn reviewed_card(e: &Env) -> String {
    let bin = e.root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(&bin.join("gh"), GH);
    let path = std::env::var("PATH").unwrap();
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));
    sh(
        &e.root.join("repo"),
        "git init -q --bare ../origin.git && git remote add origin \"$PWD/../origin.git\" \
         && git push -q origin main",
    );
    let t = call(
        &e.app,
        Method::Post,
        "/api/tasks",
        json!({
            "project": "p",
            "title": "one file",
            "body": "## Goal\nThe goal.\n\n## Phase 1: a",
            "column": "ready",
        }),
    );
    let url = format!("/api/tasks/{}", t["id"].as_str().unwrap());
    drive(e, &url, "review");
    url
}

/// One test, since the fake `gh` is found through the process's PATH.
#[test]
fn an_approved_card_is_rebased_opens_a_pull_request_and_updates_it() {
    let e = setup();
    let url = reviewed_card(&e);
    let repo = e.root.join("repo");

    // A conflicting commit on the target: reported, and nothing is pushed.
    sh(
        &repo,
        "echo other > a.txt && git add a.txt && git commit -qm other && git push -q origin main",
    );
    let (code, v) = e.app.handle(&Method::Post, &format!("{url}/pr"), "");
    assert_eq!(code, 409, "{v}");
    assert!(v.to_string().contains("a.txt"), "{v}");
    assert_eq!(sh(&repo, "git ls-remote origin 'refs/heads/feature/*'"), "");

    // Without the conflict: rebased, pushed, opened against the target.
    sh(
        &repo,
        "git reset -q --hard HEAD~1 && echo c > c.txt && git add c.txt && git commit -qm c \
         && git push -qf origin main",
    );
    let v = call(&e.app, Method::Post, &format!("{url}/pr"), json!(null));
    assert_eq!(v["url"], "https://github.com/o/r/pull/1", "{v}");
    sh(
        &repo,
        "git merge-base --is-ancestor origin/main origin/feature/one-file",
    );
    let created = read(&e, "gh-created");
    // In a fork `gh` would pick the parent repository on its own.
    let origin = sh(&repo, "git remote get-url origin");
    assert!(created.contains(&format!("--repo\n{origin}")), "{created}");
    assert!(created.contains("--base\nmain"), "{created}");
    assert!(created.contains("## Plano de teste manual"), "{created}");
    assert!(created.contains("The goal."), "{created}");
    assert!(!created.contains("## Phase 1"), "{created}");

    // Again, with a new commit: the same pull request gets it.
    let worktree = PathBuf::from(v["task"]["worktree"].as_str().unwrap());
    sh(
        &worktree,
        "echo d > d.txt && git add d.txt && git commit -qm d",
    );
    call(&e.app, Method::Post, &format!("{url}/pr"), json!(null));
    assert_eq!(
        sh(&repo, "git rev-parse origin/feature/one-file"),
        sh(&worktree, "git rev-parse HEAD")
    );
    assert_eq!(read(&e, "gh-created").matches("--head").count(), 1);
}
