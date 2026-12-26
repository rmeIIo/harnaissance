//! Landing a card's branch on the base without touching the user's checkout
//! first. The merge happens in a scratch worktree (checks run there when it is
//! a real merge), the base branch moves with a compare-and-swap `update-ref`,
//! and only then is the checkout brought along, file by file, skipping any
//! file the user has local changes in. Local changes never block a merge and
//! are never overwritten.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};

use crate::checks;
use crate::config::{DevContainer, EnvConfig};
use crate::container;
use crate::git::{exclude_harn_dir, git, HARN_DIR};

/// Refuses a worktree whose `.git` no longer points into `root`'s own git
/// directory. The card's container can write it, and git on the host would
/// then take config and hooks from wherever it points.
fn check_git_link(root: &Path, wt: &Path) -> Result<()> {
    let common = git(root, &["rev-parse", "--git-common-dir"])?;
    let ours = root.join(common).join("worktrees").canonicalize()?;
    let linked = std::fs::read_to_string(wt.join(".git"))
        .ok()
        .and_then(|t| t.trim().strip_prefix("gitdir: ").map(|p| wt.join(p)))
        .and_then(|p| p.canonicalize().ok());
    if linked.is_some_and(|p| p.starts_with(&ours)) {
        return Ok(());
    }
    bail!(
        "{}/.git no longer points at this repository; nothing was run or pushed from it",
        wt.display()
    )
}

/// Refuses to start a container from files the branch itself changed: a
/// compose or devcontainer file can mount anything of the host.
fn check_container_setup(root: &Path, env: &EnvConfig, upstream: &str, head: &str) -> Result<()> {
    let devcontainer = match &env.devcontainer {
        Some(DevContainer::Path(p)) => Some(p.as_str()),
        _ => None,
    };
    if env.services.is_none() && env.devcontainer.is_none() {
        return Ok(());
    }
    let range = format!("{upstream}...{head}");
    let changed = git(root, &["diff", "--name-only", &range])?;
    let setup = |f: &&str| {
        let name = f.rsplit('/').next().unwrap_or(f);
        env.services.as_deref() == Some(*f)
            || devcontainer == Some(*f)
            || f.contains(".devcontainer")
            || name.contains("compose")
            || name.contains("Dockerfile")
    };
    if let Some(f) = changed.lines().find(setup) {
        bail!("the branch changes {f}, which sets up the container: review it and push by hand");
    }
    Ok(())
}

/// Rebases a card's branch on the remote's `develop`, or on the branch checked
/// out at `root` when there is none, runs the checks and pushes it. Returns the
/// target branch and the commit the card now sits on. On any failure the
/// branch is left as it was.
pub fn push_rebased(
    root: &Path,
    wt: &Path,
    branch: &str,
    checks_: &[String],
    env: Option<&EnvConfig>,
) -> Result<(String, String)> {
    // A second click must not abort the first one's rebase.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let develop = ["ls-remote", "--exit-code", "--heads", "origin", "develop"];
    let target = match git(root, &develop) {
        Ok(_) => "develop".to_string(),
        Err(_) => git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?,
    };
    git(root, &["fetch", "-q", "origin", &target])?;
    let upstream = format!("origin/{target}");
    check_git_link(root, wt)?;
    if crate::git::has_changes(wt)? {
        bail!("{} has uncommitted changes", wt.display());
    }
    let before = git(wt, &["rev-parse", "HEAD"])?;
    if let Err(e) = git(wt, &["rebase", "-q", &upstream]) {
        let files = git(wt, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
        let _ = git(wt, &["rebase", "--abort"]);
        if files.is_empty() {
            return Err(e.context(format!("could not rebase {branch} on {upstream}")));
        }
        return Err(LandError::Conflict {
            base: target,
            files: files.lines().map(String::from).collect(),
        }
        .into());
    }
    // What gets pushed is fixed here, before the card's code runs.
    let rebased = git(wt, &["rev-parse", "HEAD"])?;
    let pushed = (|| {
        if let Some(env) = env {
            check_container_setup(root, env, &upstream, &rebased)?;
        }
        // The checks run the card's code: in its container when the project has
        // one, never on the host instead.
        let card = env
            .map(|env| {
                container::available().and_then(|()| {
                    let (project, name) =
                        (container::project_key(root), container::name_for(branch));
                    container::start(env, &project, branch, &name, wt)
                })
            })
            .transpose()
            .context("could not start the card's container for the checks")?;
        let results = checks::run_all(wt, checks_, card.as_ref());
        if let Some(c) = &card {
            container::stop(c);
        }
        let results = results?;
        if !results.iter().all(|r| r.ok) {
            bail!(
                "rebased on {upstream}, the checks fail:\n{}",
                checks::feedback(&results)
            );
        }
        check_git_link(root, wt)?;
        // From the user's own repository: nothing the card could rewrite.
        let refspec = format!("{rebased}:refs/heads/{branch}");
        git(
            root,
            &["push", "-q", "--force-with-lease", "origin", &refspec],
        )
    })();
    if let Err(e) = pushed {
        check_git_link(root, wt).context(format!("{e:#}"))?;
        git(wt, &["reset", "-q", "--hard", &before])?;
        return Err(e);
    }
    let base = git(root, &["rev-parse", &upstream])?;
    Ok((target, base))
}

/// A merge failure a caller can tell apart from the rest: a real conflict,
/// recoverable only by rebasing the branch, as opposed to a transient
/// failure (a lost race, a flaky check) worth retrying as is.
#[derive(Debug, Clone, PartialEq)]
pub enum LandError {
    Conflict { base: String, files: Vec<String> },
}

impl std::fmt::Display for LandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LandError::Conflict { base, files } => write!(
                f,
                "conflicts with {base} in {}; send it back to the agent or merge by hand",
                files.join(", ")
            ),
        }
    }
}

impl std::error::Error for LandError {}

#[derive(Debug, Clone, PartialEq)]
pub struct Landed {
    /// The base branch that moved.
    pub base: String,
    /// Its new tip.
    pub head: String,
    /// Files changed by the merge that the checkout still has the user's own
    /// version of. Empty when the checkout was brought fully up to date.
    pub kept: Vec<String>,
}

impl Landed {
    /// What to tell the board about the checkout, if anything.
    pub fn checkout_note(&self) -> Option<String> {
        if self.kept.is_empty() {
            return None;
        }
        let n = self.kept.len();
        let shown: Vec<&str> = self.kept.iter().take(5).map(String::as_str).collect();
        let more = if n > 5 {
            format!(" and {} more", n - 5)
        } else {
            String::new()
        };
        Some(format!(
            "The checkout has local changes in {}{more}, so those were left as they are. \
             {} moved anyway; your copy of {} predates the merge. Compare with \
             `git diff HEAD -- <file>` and keep what you need before committing.",
            shown.join(", "),
            self.base,
            if n == 1 { "that file" } else { "those files" },
        ))
    }
}

fn lines(s: String) -> impl Iterator<Item = String> {
    s.lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
}

/// Merges `branch` into the checked-out branch of `root`. A fast-forward
/// needs no checks (the branch already passed them); a real merge runs
/// `checks_` in a scratch worktree and lands only if they pass.
pub fn land(root: &Path, branch: &str, checks_: &[String]) -> Result<Landed> {
    let base = git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map_err(|_| anyhow!("HEAD is detached: no branch to merge into"))?;
    let base_ref = format!("refs/heads/{base}");
    let old = git(root, &["rev-parse", &base_ref])?;
    let tip = git(root, &["rev-parse", &format!("{branch}^{{commit}}")])
        .with_context(|| format!("no branch {branch}"))?;

    let new = if git(root, &["merge-base", "--is-ancestor", &old, &tip]).is_ok() {
        tip
    } else {
        merge_in_scratch(root, &base, &old, branch, checks_)?
    };

    // Moves only if the base is still where we merged from.
    git(
        root,
        &[
            "update-ref",
            "-m",
            &format!("harn: merge {branch}"),
            &base_ref,
            &new,
            &old,
        ],
    )
    .with_context(|| format!("{base} moved while merging {branch}; try again"))?;

    let kept = bring_checkout(root, &old, &new)?;
    Ok(Landed {
        base,
        head: new,
        kept,
    })
}

fn merge_in_scratch(
    root: &Path,
    base: &str,
    old: &str,
    branch: &str,
    checks_: &[String],
) -> Result<String> {
    exclude_harn_dir(root)?;
    let wt = root.join(HARN_DIR).join("worktrees").join("land-merge");
    let wt_s = wt.to_string_lossy().into_owned();
    if wt.exists() {
        let _ = git(root, &["worktree", "remove", "--force", &wt_s]);
        let _ = std::fs::remove_dir_all(&wt);
    }
    let _ = git(root, &["worktree", "prune"]);
    git(
        root,
        &["worktree", "add", "--quiet", "--detach", &wt_s, old],
    )?;
    let merged = (|| -> Result<String> {
        let msg = format!("harn: merge {branch}");
        if git(&wt, &["merge", "--no-ff", "--quiet", "-m", &msg, branch]).is_err() {
            let files = git(&wt, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            let _ = git(&wt, &["merge", "--abort"]);
            let files: Vec<String> = files.lines().map(String::from).collect();
            if files.is_empty() {
                bail!("could not merge {branch} into {base}");
            }
            return Err(LandError::Conflict {
                base: base.to_string(),
                files,
            }
            .into());
        }
        let results = checks::run_all(&wt, checks_, None)?;
        if !results.iter().all(|r| r.ok) {
            bail!(
                "merged with {base}, the checks fail:\n{}",
                checks::feedback(&results)
            );
        }
        git(&wt, &["rev-parse", "HEAD"])
    })();
    let _ = git(root, &["worktree", "remove", "--force", &wt_s]);
    merged
}

/// The base already points at `new`; moves the index and the files from
/// `old` to `new`, except files the user has local changes in. Returns those.
fn bring_checkout(root: &Path, old: &str, new: &str) -> Result<Vec<String>> {
    let changed: Vec<String> = lines(git(
        root,
        &["diff", "--name-only", "--no-renames", old, new],
    )?)
    .collect();
    // HEAD is `new` now, but the checkout still holds `old`: compare to that.
    let unstaged: HashSet<String> = lines(git(root, &["diff", "--name-only"])?).collect();
    let staged: HashSet<String> =
        lines(git(root, &["diff", "--name-only", "--cached", old])?).collect();
    let untracked: HashSet<String> =
        lines(git(root, &["ls-files", "--others", "--exclude-standard"])?).collect();
    let local = |p: &String| unstaged.contains(p) || staged.contains(p) || untracked.contains(p);
    let mut kept: Vec<String> = changed.iter().filter(|p| local(p)).cloned().collect();
    kept.sort();

    if kept.is_empty() {
        // Two-tree merge: keeps unrelated staged and unstaged work.
        if git(root, &["read-tree", "-m", "-u", old, new]).is_ok() {
            return Ok(kept);
        }
    }
    for p in &changed {
        let in_new = git(root, &["cat-file", "-e", &format!("{new}:{p}")]).is_ok();
        if !local(p) {
            if in_new {
                git(root, &["checkout", new, "--", p])?;
            } else {
                let _ = std::fs::remove_file(root.join(p));
                let _ = git(
                    root,
                    &["rm", "--cached", "--quiet", "--ignore-unmatch", "--", p],
                );
            }
        } else if !staged.contains(p) && !untracked.contains(p) {
            // Index to the new tip, the user's file untouched: `git diff`
            // then shows exactly how their copy differs from the merge.
            git(root, &["reset", "--quiet", new, "--", p])?;
        }
        // Staged by the user: their index entry stays as it is.
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{commit_all, tests::temp_repo};

    /// A card branch off main that changes `file`.
    fn card(root: &Path, name: &str, file: &str, text: &str) {
        git(root, &["checkout", "-q", "-b", name]).unwrap();
        std::fs::write(root.join(file), text).unwrap();
        commit_all(root, &format!("card {name}")).unwrap();
        git(root, &["checkout", "-q", "main"]).unwrap();
    }

    fn read(root: &Path, file: &str) -> String {
        std::fs::read_to_string(root.join(file)).unwrap()
    }

    #[test]
    fn fast_forward_with_a_clean_checkout() {
        let repo = temp_repo();
        let r = repo.path();
        card(r, "harn/a", "a.txt", "card\n");
        let l = land(r, "harn/a", &["exit 1".into()]).unwrap();
        // A fast-forward skips the checks: the branch already passed them.
        assert_eq!(l.head, git(r, &["rev-parse", "harn/a"]).unwrap());
        assert_eq!(read(r, "a.txt"), "card\n");
        assert_eq!(git(r, &["status", "--porcelain"]).unwrap(), "");
        assert!(l.checkout_note().is_none());
    }

    #[test]
    fn local_changes_in_an_untouched_file_stay_and_the_checkout_moves() {
        let repo = temp_repo();
        let r = repo.path();
        card(r, "harn/a", "a.txt", "card\n");
        std::fs::write(r.join("README.md"), "mine\n").unwrap();
        std::fs::write(r.join("scratch.txt"), "untracked\n").unwrap();
        let l = land(r, "harn/a", &[]).unwrap();
        assert!(l.kept.is_empty());
        assert_eq!(read(r, "a.txt"), "card\n");
        assert_eq!(read(r, "README.md"), "mine\n");
        assert_eq!(read(r, "scratch.txt"), "untracked\n");
        let st = git(r, &["status", "--porcelain"]).unwrap();
        assert_eq!(st, "M README.md\n?? scratch.txt");
    }

    #[test]
    fn local_changes_in_a_touched_file_are_kept_and_the_ref_moves_anyway() {
        let repo = temp_repo();
        let r = repo.path();
        card(r, "harn/a", "README.md", "card\n");
        // A second file the card touches, clean here: it still updates.
        git(r, &["checkout", "-q", "harn/a"]).unwrap();
        std::fs::write(r.join("b.txt"), "card b\n").unwrap();
        commit_all(r, "card b").unwrap();
        git(r, &["checkout", "-q", "main"]).unwrap();
        std::fs::write(r.join("README.md"), "mine\n").unwrap();

        let l = land(r, "harn/a", &[]).unwrap();
        assert_eq!(git(r, &["rev-parse", "main"]).unwrap(), l.head);
        assert_eq!(l.kept, vec!["README.md".to_string()]);
        assert_eq!(read(r, "README.md"), "mine\n");
        assert_eq!(read(r, "b.txt"), "card b\n");
        let note = l.checkout_note().unwrap();
        assert!(
            note.contains("README.md") && note.contains("main moved"),
            "{note}"
        );
        // Only the user's file differs from the new tip.
        assert_eq!(git(r, &["status", "--porcelain"]).unwrap(), "M README.md");
    }

    #[test]
    fn a_real_merge_runs_the_checks_in_a_scratch_worktree() {
        let repo = temp_repo();
        let r = repo.path();
        card(r, "harn/a", "a.txt", "card\n");
        std::fs::write(r.join("base.txt"), "base\n").unwrap();
        commit_all(r, "base moved").unwrap();
        let before = git(r, &["rev-parse", "main"]).unwrap();

        let e = land(r, "harn/a", &["exit 1".into()]).unwrap_err();
        assert!(format!("{e:#}").contains("checks fail"), "{e:#}");
        assert_eq!(git(r, &["rev-parse", "main"]).unwrap(), before);

        let l = land(r, "harn/a", &["test -f a.txt && test -f base.txt".into()]).unwrap();
        assert!(git(r, &["log", "-1", "--format=%s", "main"])
            .unwrap()
            .starts_with("harn: merge harn/a"));
        assert_eq!(read(r, "a.txt"), "card\n");
        assert!(l.kept.is_empty());
        assert_eq!(git(r, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(
            git(r, &["worktree", "list", "--porcelain"])
                .unwrap()
                .matches("worktree ")
                .count(),
            1
        );
    }

    #[test]
    fn a_conflict_leaves_everything_as_it_was() {
        let repo = temp_repo();
        let r = repo.path();
        card(r, "harn/a", "README.md", "card\n");
        std::fs::write(r.join("README.md"), "base\n").unwrap();
        commit_all(r, "base").unwrap();
        let before = git(r, &["rev-parse", "main"]).unwrap();
        let e = land(r, "harn/a", &[]).unwrap_err();
        assert!(
            format!("{e:#}").contains("conflicts with main in README.md"),
            "{e:#}"
        );
        match e.downcast_ref::<LandError>() {
            Some(LandError::Conflict { base, files }) => {
                assert_eq!(base, "main");
                assert_eq!(files, &["README.md".to_string()]);
            }
            other => panic!("expected a Conflict, got {other:?}"),
        }
        assert_eq!(git(r, &["rev-parse", "main"]).unwrap(), before);
        assert_eq!(git(r, &["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn checks_never_fall_back_to_the_host_when_the_container_cannot_start() {
        let repo = temp_repo();
        let r = repo.path();
        let origin = tempfile::tempdir().unwrap();
        git(origin.path(), &["init", "-q", "--bare"]).unwrap();
        let url = origin.path().to_str().unwrap();
        git(r, &["remote", "add", "origin", url]).unwrap();
        git(r, &["push", "-q", "origin", "HEAD"]).unwrap();
        let base = crate::git::head(r).unwrap();
        let wt = crate::git::create_worktree(r, "card", &base).unwrap();
        let cfg: crate::config::Config =
            toml::from_str("[env]\nimage = \"x\"\nagent_home = \"/nonexistent\"").unwrap();
        let checks = vec!["touch ran-on-host".to_string()];
        let e = push_rebased(r, &wt.path, &wt.branch, &checks, cfg.env.as_ref()).unwrap_err();
        assert!(format!("{e:#}").contains("container"), "{e:#}");
        assert!(!wt.path.join("ran-on-host").exists());
        assert_eq!(
            git(r, &["ls-remote", "origin", "refs/heads/harn/*"]).unwrap(),
            ""
        );
    }

    /// A repo with a bare `origin` and a card worktree with one commit.
    fn card_with_origin() -> (tempfile::TempDir, tempfile::TempDir, crate::git::Worktree) {
        let repo = temp_repo();
        let origin = tempfile::tempdir().unwrap();
        git(origin.path(), &["init", "-q", "--bare"]).unwrap();
        let url = origin.path().to_str().unwrap();
        git(repo.path(), &["remote", "add", "origin", url]).unwrap();
        git(repo.path(), &["push", "-q", "origin", "HEAD"]).unwrap();
        let base = crate::git::head(repo.path()).unwrap();
        let wt = crate::git::create_worktree(repo.path(), "card", &base).unwrap();
        (repo, origin, wt)
    }

    fn pushed(root: &Path) -> String {
        git(root, &["ls-remote", "origin", "refs/heads/harn/*"]).unwrap()
    }

    #[test]
    fn a_worktree_pointing_at_another_git_dir_is_never_used() {
        let (repo, _origin, wt) = card_with_origin();
        let swap = vec!["rm .git && git init -q .".to_string()];
        let e = push_rebased(repo.path(), &wt.path, &wt.branch, &swap, None).unwrap_err();
        assert!(format!("{e:#}").contains(".git"), "{e:#}");
        assert_eq!(pushed(repo.path()), "");
        // Nor on the next attempt, before any git command runs in it.
        let e = push_rebased(repo.path(), &wt.path, &wt.branch, &[], None).unwrap_err();
        assert!(format!("{e:#}").contains(".git"), "{e:#}");
    }

    #[test]
    fn a_branch_that_changes_the_container_setup_is_not_run_in_it() {
        let (repo, _origin, wt) = card_with_origin();
        std::fs::write(wt.path.join("stack.yml"), "services: {}\n").unwrap();
        crate::git::commit_all(&wt.path, "services").unwrap();
        let cfg: crate::config::Config =
            toml::from_str("[env]\nimage = \"x\"\nservices = \"stack.yml\"").unwrap();
        let e = push_rebased(repo.path(), &wt.path, &wt.branch, &[], cfg.env.as_ref()).unwrap_err();
        assert!(format!("{e:#}").contains("changes stack.yml"), "{e:#}");
        assert_eq!(pushed(repo.path()), "");
    }
}
