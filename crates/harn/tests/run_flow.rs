//! `[flow]`: a plan's phases run one session each, with checks and a commit
//! per phase, and a stuck phase asks the council.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const PLAN: &str = "add two files\n\n## Goal\nBoth files.\n\n## Phase 1: first\nWrite a.\n\n## Phase 2: second\nWrite b.\n";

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

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Logs each call, then runs `act` (sh) and reports success.
fn setup(act: &str) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let agent = d.path().join("fake-agent");
    script(
        &agent,
        &format!(
            "#!/bin/sh\nD=$(dirname \"$0\")\nprintf '%s\\n=== end of call ===\\n' \"$*\" >> \"$D/prompts\"\n\
             case \"$*\" in *'Review the change on this branch'*)\n\
             v=$(cat \"$D/verdict\" 2>/dev/null || echo approve)\n\
             printf '{{\"type\":\"result\",\"is_error\":false,\"result\":\"## Plano de teste manual\\\\n- abrir o arquivo\\\\nVERDICT: {{\\\\\"verdict\\\\\": \\\\\"%s\\\\\", \\\\\"comments\\\\\": [\\\\\"fix it\\\\\"]}}\",\"session_id\":\"r1\",\"num_turns\":1,\"total_cost_usd\":0.01,\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\\n' \"$v\"; exit 0 ;; esac\n\
             {act}\n\
             r=$(cat \"$D/result\" 2>/dev/null || echo ok)\n\
             printf '{{\"type\":\"result\",\"is_error\":false,\"result\":\"%s\",\"session_id\":\"s1\",\"num_turns\":1,\"total_cost_usd\":0.01,\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\\n' \"$r\"\n"
        ),
    );
    let council = d.path().join("council");
    script(
        &council,
        "#!/bin/sh\nD=$(dirname \"$0\")\nfor a in \"$@\"; do case \"$a\" in --file=*) cat \"${a#--file=}\" >> \"$D/council-saw\" ;; esac; done\n\
         [ -f \"$D/council-down\" ] && exit 1\n\
         echo '{\"round1\":{\"kimi\":{\"status\":\"success\",\"model\":\"m\",\"response\":\"COUNCIL-ADVICE\"}}}'\n",
    );
    std::fs::write(
        repo.join("harn.toml"),
        format!(
            "checks = [\"! grep -rq broken --include='*.txt' .\"]\nfixes = []\n\
             [flow]\ncouncil = [\"{}\"]\n[agent]\ncommand = \"{}\"\n",
            council.display(),
            agent.display()
        ),
    )
    .unwrap();
    sh(
        &repo,
        "git init -q -b main && git config user.email t@e.com && git config user.name t \
         && git config commit.gpgsign false && git add -A && git commit -qm init",
    );
    (d, repo)
}

fn run(repo: &Path, task: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_harn"))
        .args(["run", task])
        .current_dir(repo)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The implementer's calls.
fn calls(d: &tempfile::TempDir) -> Vec<String> {
    all_calls(d)
        .into_iter()
        .filter(|c| !c.contains("Review the change on this branch"))
        .collect()
}

fn all_calls(d: &tempfile::TempDir) -> Vec<String> {
    std::fs::read_to_string(d.path().join("prompts"))
        .unwrap()
        .split("=== end of call ===\n")
        .filter(|c| !c.trim().is_empty())
        .map(String::from)
        .collect()
}

#[test]
fn each_phase_gets_its_own_session_and_commit() {
    let (d, repo) = setup(
        "case \"$*\" in *'only this phase now: ## Phase 2'*) echo b > b.txt ;; *) echo a > a.txt ;; esac",
    );
    let out = run(&repo, PLAN);
    assert!(out.contains("status:   passed"), "{out}");
    let calls = calls(&d);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].contains("only this phase now: ## Phase 1: first"));
    assert!(calls[1].contains("only this phase now: ## Phase 2: second"));
    assert!(
        !calls[1].contains("--resume"),
        "a new session: {}",
        calls[1]
    );
    let log = sh(&repo, "git log --all --reverse --format=%B");
    assert!(log.contains("Harn-Phase: 1"), "{log}");
    assert!(log.contains("Harn-Phase: 2"), "{log}");
}

#[test]
fn a_phase_that_fails_twice_asks_the_council() {
    let (d, repo) =
        setup("case \"$*\" in *COUNCIL-ADVICE*) echo a > a.txt ;; *) echo broken > a.txt ;; esac");
    let out = run(&repo, "one file\n\n## Phase 1: only\nWrite a.\n");
    assert!(out.contains("status:   passed"), "{out}");
    let calls = calls(&d);
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(!calls[1].contains("COUNCIL-ADVICE"));
    assert!(calls[2].contains("COUNCIL-ADVICE"));
    let seen = std::fs::read_to_string(d.path().join("council-saw")).unwrap();
    assert!(seen.contains("+broken"), "the diff goes along: {seen}");
}

const ONE: &str = "one file\n\n## Phase 1: only\nWrite a.\n";

fn reviews(d: &tempfile::TempDir) -> Vec<String> {
    all_calls(d)
        .into_iter()
        .filter(|c| c.contains("Review the change on this branch"))
        .collect()
}

#[test]
fn the_final_review_hears_the_council_and_writes_a_test_plan() {
    let (d, repo) = setup("echo a > a.txt");
    let out = run(&repo, ONE);
    assert!(out.contains("status:   passed"), "{out}");
    let reviews = reviews(&d);
    assert_eq!(reviews.len(), 1, "{reviews:?}");
    assert!(reviews[0].contains("COUNCIL-ADVICE"), "{}", reviews[0]);
    assert!(reviews[0].contains("## Plano de teste manual"));
    for call in all_calls(&d) {
        assert!(call.contains("dispatched worker"), "{call}");
    }
    let seen = std::fs::read_to_string(d.path().join("council-saw")).unwrap();
    assert!(seen.contains("+a") && seen.contains("## Phase 1"), "{seen}");
    let log = sh(&repo, "cat .harn/runs/*.jsonl");
    assert!(
        log.contains(r###""report":"## Plano de teste manual"###),
        "{log}"
    );
}

#[test]
fn a_rejected_change_goes_back_twice_then_reaches_the_person() {
    let (d, repo) = setup("echo a >> a.txt");
    std::fs::write(d.path().join("verdict"), "changes").unwrap();
    let out = run(&repo, ONE);
    assert!(out.contains("status:   passed"), "{out}");
    assert_eq!(calls(&d).len(), 3);
    assert_eq!(reviews(&d).len(), 3, "the last version is reviewed too");
}

#[test]
fn a_silent_council_stops_the_card_at_the_final_review() {
    let (d, repo) = setup("echo a > a.txt");
    std::fs::write(d.path().join("council-down"), "").unwrap();
    let out = run(&repo, ONE);
    assert!(out.contains("council unavailable"), "{out}");
    assert!(reviews(&d).is_empty());
}

#[test]
fn commits_follow_the_convention_on_a_feature_branch() {
    let (d, repo) = setup("echo a > a.txt");
    std::fs::write(
        d.path().join("result"),
        "Done.\\nCOMMIT: fix: corrigir a leitura",
    )
    .unwrap();
    let out = run(&repo, ONE);
    assert!(out.contains("status:   passed"), "{out}");
    let branch = sh(
        &repo,
        "git branch --list 'feature/*' --format='%(refname:short)'",
    );
    assert_eq!(branch, "feature/one-file");
    let message = sh(&repo, "git log -1 --format=%B feature/one-file");
    assert_eq!(message, "fix: corrigir a leitura\n\nHarn-Phase: 1");
}

#[test]
fn a_commit_without_a_message_line_uses_the_task_title() {
    let (_d, repo) = setup("echo a > a.txt");
    run(&repo, ONE);
    let subject = sh(&repo, "git log -1 --format=%s feature/one-file");
    assert_eq!(subject, "feat: one file");
}
