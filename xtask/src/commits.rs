//! Checking each commit of a branch on its own, so that `git bisect` can
//! stop anywhere, and the pre-push hook that refuses a branch whose tip
//! wasn't checked.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use thisos_report::Step;

use crate::cmd::{exec, output};
use crate::scope::Scope;
use crate::{ci, root};

/// The steps of `cargo xtask commits`: the working tree is clean, `base`
/// passes [`check_base`], the messages of the commits after it pass
/// [`lint`], each of those commits passes [`commit_steps`] for its own
/// changes, the tip passes all of `ci` that the branch's changes need, and
/// the tip goes on record for the pre-push hook.
pub fn steps(base: &str) -> Result<Vec<Step>> {
    Ok(vec![
        Step::new("working tree", || {
            let status = output(git().args(["status", "--porcelain"]))?;
            ensure!(
                status.is_empty(),
                "the working tree has changes, which the checks would see but \
                 no commit has; commit or stash them:\n{status}"
            );
            Ok(())
        }),
        Step::new("base", {
            let base = base.to_owned();
            move || check_base(root(), &base)
        }),
        Step::new("messages", {
            let base = base.to_owned();
            move || {
                let branch = output(git().args(["symbolic-ref", "--short", "HEAD"]))
                    .context("HEAD isn't on a branch; finish or abort a rebase first")?;
                let issue = issue(branch.trim())?;
                let commits = commits(&base)?;
                ensure!(!commits.is_empty(), "there are no commits after {base}");
                let problems = lint(issue, &commits);
                ensure!(problems.is_empty(), "{}", problems.join("\n"));
                Ok(())
            }
        }),
        Step::new("each commit", {
            let base = base.to_owned();
            move || {
                exec(
                    git()
                        // As in own_cargo: each commit builds with the
                        // toolchain its own rust-toolchain.toml names.
                        .env_remove("CARGO")
                        .env_remove("RUSTUP_TOOLCHAIN")
                        // Each commit's own xtask, so that a commit that
                        // changes the checks is checked by its own.
                        .args([
                            "rebase",
                            "--reschedule-failed-exec",
                            "--exec",
                            "cargo xtask commit-check",
                        ])
                        .arg(&base),
                )
                .context(
                    "git rebase stopped at a commit that fails its checks or doesn't \
                     apply, as its log shows; fix it, `git commit --amend`, \
                     `git rebase --continue`, then run `cargo xtask commits` again",
                )
            }
        }),
        // A child, so that the tip's own xtask runs the tip's checks, as
        // the rebase may have changed it since this one started.
        Step::new("all of ci on the tip", {
            let base = base.to_owned();
            move || {
                exec(own_cargo().current_dir(root()).args([
                    "xtask",
                    "commit-check",
                    "--base",
                    &base,
                ]))
            }
        }),
        Step::new("pass record", || {
            let tip = output(git().args(["rev-parse", "HEAD"]))?;
            let dir = passed(root())?;
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            let record = dir.join(tip.trim());
            fs::write(&record, "").with_context(|| format!("writing {}", record.display()))
        }),
    ])
}

/// Fails unless the repository at `repo` has `base` in `origin/main`, or
/// `commits` passed `base` itself, as it does a branch that another builds
/// on. Either way every commit since `origin/main` has been checked.
fn check_base(repo: &Path, base: &str) -> Result<()> {
    let sha = output(
        git_in(repo)
            .args(["rev-parse", "--verify"])
            .arg(format!("{base}^{{commit}}")),
    )?;
    let out = git_in(repo)
        .args(["merge-base", "--is-ancestor", base, "origin/main"])
        .output()
        .context("running git merge-base")?;
    match out.status.code() {
        Some(0) => return Ok(()),
        Some(1) => {}
        _ => bail!(
            "git merge-base --is-ancestor {base} origin/main failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
    ensure!(
        passed(repo)?.join(sha.trim()).exists(),
        "origin/main doesn't contain {base}, and `cargo xtask commits` hasn't \
         passed it, so the commits between them would go unchecked; run it on \
         {base}'s branch first"
    );
    Ok(())
}

/// cargo as a commit's own `rust-toolchain.toml` picks it. cargo and rustup
/// pin this run's toolchain in these variables.
fn own_cargo() -> Command {
    let mut cmd = Command::new("cargo");
    cmd.env_remove("CARGO").env_remove("RUSTUP_TOOLCHAIN");
    cmd
}

/// The steps of `ci` that `scope` needs and that check one commit of a
/// series in minutes: banned patterns, rustfmt, clippy, host tests and the
/// image builds, leaving the QEMU tests, Miri and `cargo deny` to the tip.
pub fn commit_steps(scope: &Scope) -> Result<Vec<Step>> {
    let mut steps = ci::steps(scope)?;
    steps.retain(|step| match &step.name.group {
        Some(group) => ["rustfmt", "clippy", "host tests", "build"].contains(&group.as_str()),
        None => step.name.item == "banned patterns",
    });
    Ok(steps)
}

/// `abc1234 Subject`, for the title of a commit's check.
pub fn head() -> Result<String> {
    Ok(output(git().args(["log", "-1", "--format=%h %s"]))?
        .trim()
        .to_owned())
}

/// Writes the pre-push hook, which refuses to push a branch unless
/// `commits` passed its tip, over any older one xtask wrote.
pub fn install_hook() -> Result<()> {
    let path = output(git().args(["rev-parse", "--git-path", "hooks/pre-push"]))?;
    write_hook(&root().join(path.trim()))
}

/// Writes [`HOOK`] to `path`, unless a hook without its marker line is
/// there.
fn write_hook(path: &Path) -> Result<()> {
    match fs::read_to_string(path) {
        Ok(old) if old.lines().nth(1) != HOOK.lines().nth(1) => bail!(
            "{} is a pre-push hook xtask didn't write; move it aside first",
            path.display()
        ),
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("reading {}", path.display()));
        }
        _ => {}
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(path, HOOK).with_context(|| format!("writing {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("making {} executable", path.display()))
}

/// The pre-push hook. Git gives it a line per ref pushed. It checks what
/// would land on a remote branch by the remote ref, as the local side may
/// be `HEAD` or a SHA, and lets tags, deletions, whose local SHA is all
/// zeros, and `expected-failures`, whose tests fail on purpose, through.
/// It finds the records as [`passed`] does, from whichever
/// worktree is pushing. [`write_hook`] knows it by its second line.
const HOOK: &str = r#"#!/bin/sh
# Written by `cargo xtask hooks`.
passed="$(git rev-parse --path-format=absolute --git-common-dir)/xtask-commits" || exit 1
status=0
while read -r local_ref local_sha remote_ref remote_sha; do
    case $remote_ref in
    refs/heads/expected-failures) continue ;;
    refs/heads/*) ;;
    *) continue ;;
    esac
    case $local_sha in
    *[!0]*) ;;
    *) continue ;;
    esac
    if [ ! -e "$passed/$local_sha" ]; then
        echo "pre-push: \`cargo xtask commits\` hasn't passed $local_sha, pushed to ${remote_ref#refs/heads/}" >&2
        status=1
    fi
done
exit $status
"#;

/// Where `commits` records the tips it passed, a file per SHA: Git's common
/// directory, which every worktree of the clone shares, as it shares the
/// hook.
fn passed(repo: &Path) -> Result<PathBuf> {
    let common =
        output(git_in(repo).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    Ok(PathBuf::from(common.trim()).join("xtask-commits"))
}

/// Forgets every tip `commits` passed.
pub fn forget() -> Result<()> {
    let dir = passed(root())?;
    match fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", dir.display()))
        }
        _ => Ok(()),
    }
}

pub fn git() -> Command {
    git_in(root())
}

/// What `git rev-parse --local-env-vars` prints: the variables that pick a
/// repository or its config. `git rebase --exec` in a linked worktree sets
/// `GIT_DIR`, so without this a test's scratch repository would be the real
/// one, and its `git init` would make that bare.
const LOCAL_ENV_VARS: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

fn git_in(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo);
    for var in LOCAL_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// The work item a branch named `<issue>-<short-name>` is for, or `None` for
/// a branch whose name doesn't start with a digit, which has no issue.
fn issue(branch: &str) -> Result<Option<u32>> {
    if !branch.starts_with(|c: char| c.is_ascii_digit()) {
        return Ok(None);
    }
    branch
        .split_once('-')
        .filter(|(_, name)| !name.is_empty())
        .and_then(|(number, _)| number.parse().ok())
        .map(Some)
        .with_context(|| {
            format!("branch {branch:?} isn't named <issue>-<short-name>, such as 123-practices")
        })
}

/// The SHA and message of each commit after `base`, oldest first.
fn commits(base: &str) -> Result<Vec<(String, String)>> {
    let log = output(
        git()
            .args(["log", "--reverse", "-z", "--format=%H%n%B"])
            .arg(format!("{base}..HEAD")),
    )?;
    Ok(log
        .split('\0')
        .filter_map(|entry| entry.trim_start_matches('\n').split_once('\n'))
        .map(|(sha, message)| (sha.to_owned(), message.trim_end().to_owned()))
        .collect())
}

/// What is wrong with the messages of a branch's commits, oldest first, a
/// line per problem naming its commit. `issue` is the branch's work item, if
/// it has one.
fn lint(issue: Option<u32>, commits: &[(String, String)]) -> Vec<String> {
    let mut problems = Vec::new();
    for (i, (sha, message)) in commits.iter().enumerate() {
        let mut found = Vec::new();
        let mut lines = message.lines();
        let subject = lines.next().unwrap_or_default();
        let length = subject.chars().count();
        if subject.trim().is_empty() {
            found.push("has no subject".to_owned());
        } else if length > 72 {
            found.push(format!("has a subject of {length} characters, over 72"));
        }
        if lines.next().is_some_and(|line| !line.is_empty()) {
            found.push("needs a blank line after its subject".to_owned());
        }
        for line in message.lines() {
            if line.strip_prefix("Fixes:").is_some_and(|rest| !fixes(rest)) {
                found.push(format!(
                    "has {line:?}, which isn't `Fixes: <12 hex digits> (\"<subject>\")`"
                ));
            }
            if line.to_ascii_lowercase().starts_with("co-authored-by:") {
                found.push("has a Co-authored-by trailer".to_owned());
            }
        }
        let Some(issue) = issue else {
            if message.lines().any(|line| line.starts_with("Refs #")) {
                found.push("has a `Refs #N` line, but its branch has no issue".to_owned());
            }
            if let Some(words) = closing(message) {
                found.push(format!(
                    "has {words:?}, which closes an issue, but its branch has none"
                ));
            }
            problems.extend(
                found
                    .into_iter()
                    .map(|what| format!("{} {what}", short(sha))),
            );
            continue;
        };
        let refs = format!("Refs #{issue}");
        let closes = format!("Closes #{issue}");
        let has = |want: &str| message.lines().any(|line| line.trim_end() == want);
        // The tip of a branch that lands only part of an item says Refs
        // too.
        if i + 1 == commits.len() {
            if !has(&refs) && !has(&closes) {
                found.push(format!(
                    "is the last commit, so needs a `{refs}` or `{closes}` line"
                ));
            }
            let others: Vec<&str> = message
                .lines()
                .filter(|line| line.trim_end() != closes)
                .collect();
            if let Some(words) = closing(&others.join("\n")) {
                found.push(format!(
                    "has {words:?}, which closes an issue, and the last commit may close \
                     only with `{closes}`"
                ));
            }
        } else {
            if !has(&refs) {
                found.push(format!("needs a `{refs}` line"));
            }
            if let Some(words) = closing(message) {
                found.push(format!(
                    "has {words:?}, which closes an issue, and only the last commit may"
                ));
            }
        }
        problems.extend(
            found
                .into_iter()
                .map(|what| format!("{} {what}", short(sha))),
        );
    }
    problems
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Whether `rest`, a line after `Fixes:`, is ` <12 hex digits> ("<subject>")`.
fn fixes(rest: &str) -> bool {
    let Some((sha, subject)) = rest.strip_prefix(' ').and_then(|r| r.split_at_checked(12)) else {
        return false;
    };
    sha.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && subject
            .strip_prefix(" (\"")
            .and_then(|s| s.strip_suffix("\")"))
            .is_some_and(|s| !s.is_empty())
}

/// The first place in `message` where GitHub would read a closing keyword,
/// such as `fixes #12` or `Closes: owner/repo#12`.
fn closing(message: &str) -> Option<String> {
    const KEYWORDS: [&str; 9] = [
        "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
    ];
    let words: Vec<&str> = message.split_whitespace().collect();
    words.windows(2).find_map(|pair| {
        let keyword = pair[0].trim_end_matches(':').to_ascii_lowercase();
        let issue = pair[1]
            .split_once('#')
            .is_some_and(|(_, number)| number.starts_with(|c: char| c.is_ascii_digit()));
        (KEYWORDS.contains(&keyword.as_str()) && issue).then(|| pair.join(" "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build;

    /// An empty repository at `target/xtask-test-git/<name>`, made afresh.
    fn scratch(name: &str) -> PathBuf {
        let dir = build::target_dir()
            .unwrap()
            .join("xtask-test-git")
            .join(name);
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                panic!("removing {}: {e}", dir.display());
            }
            _ => {}
        }
        fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        dir
    }

    /// Runs git in `dir` without the user's config, whose signing and hooks
    /// a test mustn't use, and returns its output.
    fn run(dir: &Path, args: &[&str]) -> String {
        let out = test_git(dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn test_git(dir: &Path) -> Command {
        let mut cmd = git_in(dir);
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
            ]);
        cmd
    }

    fn commit_in(repo: &Path, subject: &str) -> String {
        run(repo, &["commit", "-q", "--allow-empty", "-m", subject]);
        run(repo, &["rev-parse", "HEAD"])
    }

    #[test]
    fn git_is_cut_off_from_every_variable_git_names_local() {
        let listed = run(root(), &["rev-parse", "--local-env-vars"]);
        let mut listed: Vec<&str> = listed.lines().collect();
        let mut removed = LOCAL_ENV_VARS.to_vec();
        listed.sort_unstable();
        removed.sort_unstable();
        assert_eq!(removed, listed);
    }

    #[test]
    fn a_base_is_in_main_or_passed_on_its_own() {
        let repo = scratch("base");
        commit_in(&repo, "Land");
        run(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let stacked = commit_in(&repo, "Stack");
        assert!(check_base(&repo, "origin/main").is_ok());
        assert!(check_base(&repo, "HEAD~1").is_ok());
        let refused = check_base(&repo, "HEAD").unwrap_err().to_string();
        assert!(refused.contains("hasn't passed it"), "{refused}");
        let records = passed(&repo).unwrap();
        fs::create_dir_all(&records).unwrap();
        fs::write(records.join(stacked), "").unwrap();
        assert!(check_base(&repo, "HEAD").is_ok());
    }

    fn hook_path(repo: &Path) -> PathBuf {
        repo.join(run(repo, &["rev-parse", "--git-path", "hooks/pre-push"]))
    }

    #[test]
    fn the_hook_checks_whatever_lands_on_a_branch() {
        let repo = scratch("hook");
        write_hook(&hook_path(&repo)).unwrap();
        let remote = repo.join("remote.git");
        run(&repo, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        let pushes = |spec: &str| {
            test_git(&repo)
                .args(["push", "-q", remote.to_str().unwrap(), spec])
                .output()
                .unwrap()
                .status
                .success()
        };
        let tip = commit_in(&repo, "Unchecked");
        assert!(!pushes("main"));
        assert!(!pushes("HEAD:main"));
        assert!(!pushes(&format!("{tip}:refs/heads/main")));
        assert!(pushes("HEAD:expected-failures"));
        assert!(!pushes("HEAD:expected-failures-2"));
        run(&repo, &["tag", "v1"]);
        assert!(pushes("refs/tags/v1"));
        let records = passed(&repo).unwrap();
        fs::create_dir_all(&records).unwrap();
        fs::write(records.join(&tip), "").unwrap();
        assert!(pushes("HEAD:main"));
        assert!(pushes("HEAD:other"));
        commit_in(&repo, "Unchecked too");
        assert!(pushes(":other"));
        assert!(!pushes("HEAD:main"));
    }

    #[test]
    fn the_hook_replaces_only_its_own() {
        let repo = scratch("hook-install");
        let path = hook_path(&repo);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let older = "#!/bin/sh\n# Written by `cargo xtask hooks`.\nexit 0\n";
        fs::write(&path, older).unwrap();
        write_hook(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), HOOK);
        let foreign = "#!/bin/sh\nexit 0\n";
        fs::write(&path, foreign).unwrap();
        let refused = write_hook(&path).unwrap_err().to_string();
        assert!(refused.contains("xtask didn't write"), "{refused}");
        assert_eq!(fs::read_to_string(&path).unwrap(), foreign);
    }

    fn commit(message: &str) -> (String, String) {
        (
            "9a507c6e556c0123456789abcdef012345678901".to_owned(),
            message.to_owned(),
        )
    }

    #[test]
    fn a_series_with_refs_then_closes_passes() {
        let series = [
            commit("Add the rules\n\nRefs #123"),
            commit(
                "Fix the hook\n\nWhy it broke.\n\n\
                 Fixes: 9a507c6e556c (\"Spread init's programs over every CPU\")\nCloses #123",
            ),
        ];
        assert_eq!(lint(Some(123), &series), Vec::<String>::new());
        // A branch that lands part of the item.
        let part = [
            commit("Add the rules\n\nRefs #123"),
            commit("Add the check\n\nRefs #123"),
        ];
        assert_eq!(lint(Some(123), &part), Vec::<String>::new());
    }

    #[test]
    fn finds_each_problem() {
        let long = "x".repeat(73);
        let series = [
            commit(&format!("{long}\nNo blank line\n\nRefs #123")),
            commit("Add it\n\nFixes #9\nRefs #123"),
            commit("Add more\n\nFixes: 9a507c6 (\"Short SHA\")\nRefs #7"),
            commit("Finish\n\nCo-authored-by: someone\nSee #123\nfixes #9"),
        ];
        assert_eq!(
            lint(Some(123), &series),
            [
                "9a507c6e556c has a subject of 73 characters, over 72",
                "9a507c6e556c needs a blank line after its subject",
                "9a507c6e556c has \"Fixes #9\", which closes an issue, and only the last commit may",
                "9a507c6e556c has \"Fixes: 9a507c6 (\\\"Short SHA\\\")\", which isn't \
                 `Fixes: <12 hex digits> (\"<subject>\")`",
                "9a507c6e556c needs a `Refs #123` line",
                "9a507c6e556c has a Co-authored-by trailer",
                "9a507c6e556c is the last commit, so needs a `Refs #123` or `Closes #123` line",
                "9a507c6e556c has \"fixes #9\", which closes an issue, and the last commit may \
                 close only with `Closes #123`",
            ]
        );
    }

    #[test]
    fn a_branch_without_an_issue_names_none() {
        let series = [
            commit("Add the rules"),
            commit(
                "Fix the scan\n\nFixes: 9a507c6e556c (\"Spread init's programs over every CPU\")",
            ),
        ];
        assert_eq!(lint(None, &series), Vec::<String>::new());
        let series = [
            commit("Add the rules\n\nRefs #123"),
            commit("Fix it\n\nCloses #9"),
        ];
        assert_eq!(
            lint(None, &series),
            [
                "9a507c6e556c has a `Refs #N` line, but its branch has no issue",
                "9a507c6e556c has \"Closes #9\", which closes an issue, but its branch has none",
            ]
        );
    }

    #[test]
    fn reads_the_issue_from_the_branch() {
        assert_eq!(issue("123-practices").unwrap(), Some(123));
        assert!(issue("123-").is_err());
        assert!(issue("12x-cursor").is_err());
        assert_eq!(issue("fix-cursor").unwrap(), None);
    }

    /// A renamed group in `ci` would drop out of the check silently.
    #[test]
    fn a_commit_gets_every_fast_check_and_no_slow_one() {
        let names: Vec<String> = commit_steps(&Scope::full())
            .unwrap()
            .iter()
            .map(|step| step.name.full())
            .collect();
        for wanted in [
            "banned patterns",
            "rustfmt root",
            "clippy x86_64",
            "clippy xtask",
        ] {
            assert!(names.iter().any(|name| name == wanted), "{wanted} missing");
        }
        for wanted in [
            "host tests lib/elf",
            "host tests xtask",
            "build x86_64",
            "build aarch64",
        ] {
            assert!(names.iter().any(|name| name == wanted), "{wanted} missing");
        }
        for slow in ["QEMU tests", "miri", "cargo deny"] {
            assert!(
                !names.iter().any(|name| name.starts_with(slow)),
                "{slow} included"
            );
        }
    }
}
