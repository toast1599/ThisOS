//! Checking each commit of a branch on its own, so that `git bisect` can
//! stop anywhere, and the pre-push hook that refuses a branch whose tip
//! wasn't checked.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use thisos_report::Step;

use crate::cmd::{exec, output};
use crate::{ci, root};

/// The steps of `cargo xtask commits`: the working tree is clean, the
/// messages of the commits after `base` pass [`lint`], each of those
/// commits passes [`commit_steps`], the tip passes all of `ci`, and the
/// tip goes on record for the pre-push hook.
pub fn steps(base: &str) -> Result<Vec<Step>> {
    let mut steps = vec![
        Step::new("working tree", || {
            let status = output(git().args(["status", "--porcelain"]))?;
            ensure!(
                status.is_empty(),
                "the working tree has changes, which the checks would see but \
                 no commit has; commit or stash them:\n{status}"
            );
            Ok(())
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
                let xtask = std::env::current_exe().context("finding the xtask executable")?;
                let xtask = xtask.to_str().context("the xtask path isn't UTF-8")?;
                ensure!(
                    !xtask.contains('\''),
                    "git runs the check through sh, and the xtask path {xtask:?} has a quote"
                );
                exec(
                    git()
                        // cargo and rustup pin this run's toolchain in
                        // these; without them each commit builds with the
                        // toolchain its own rust-toolchain.toml names.
                        .env_remove("CARGO")
                        .env_remove("RUSTUP_TOOLCHAIN")
                        .args(["rebase", "--reschedule-failed-exec", "--exec"])
                        .arg(format!("'{xtask}' commit-check"))
                        .arg(&base),
                )
                .context(
                    "git rebase stopped at a commit that fails its checks or doesn't \
                     apply, as its log shows; fix it, `git commit --amend`, \
                     `git rebase --continue`, then run `cargo xtask commits` again",
                )
            }
        }),
    ];
    steps.extend(ci::steps()?);
    steps.push(Step::new("pass record", || {
        let tip = output(git().args(["rev-parse", "HEAD"]))?;
        let dir = passed()?;
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let record = dir.join(tip.trim());
        fs::write(&record, "").with_context(|| format!("writing {}", record.display()))
    }));
    Ok(steps)
}

/// The steps of `ci` that check one commit of a series in minutes: banned
/// patterns, rustfmt, clippy, host tests and the image builds, leaving the
/// QEMU tests, Miri and `cargo deny` to the tip.
pub fn commit_steps() -> Result<Vec<Step>> {
    let mut steps = ci::steps()?;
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
/// `commits` passed its tip, unless the clone already has another one.
pub fn install_hook() -> Result<()> {
    let path = output(git().args(["rev-parse", "--git-path", "hooks/pre-push"]))?;
    let path = root().join(path.trim());
    match fs::read_to_string(&path) {
        Ok(old) if old != HOOK => bail!(
            "{} is a pre-push hook xtask didn't write; move it aside first",
            path.display()
        ),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("reading {}", path.display()));
        }
        _ => {}
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(&path, HOOK).with_context(|| format!("writing {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("making {} executable", path.display()))
}

/// The pre-push hook. Git gives it a line per ref pushed; a deleted ref
/// has `(delete)` for its local ref, and tags don't need a check. It finds
/// the records as [`passed`] does, from whichever worktree is pushing.
const HOOK: &str = r#"#!/bin/sh
# Written by `cargo xtask hooks`.
passed="$(git rev-parse --path-format=absolute --git-common-dir)/xtask-commits" || exit 1
status=0
while read -r local_ref local_sha remote_ref remote_sha; do
    case $local_ref in
    refs/heads/*) ;;
    *) continue ;;
    esac
    if [ ! -e "$passed/$local_sha" ]; then
        echo "pre-push: \`cargo xtask commits\` hasn't passed ${local_ref#refs/heads/} at $local_sha" >&2
        status=1
    fi
done
exit $status
"#;

/// Where `commits` records the tips it passed, a file per SHA: Git's common
/// directory, which every worktree of the clone shares, as it shares the
/// hook.
fn passed() -> Result<PathBuf> {
    let common = output(git().args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    Ok(PathBuf::from(common.trim()).join("xtask-commits"))
}

/// Forgets every tip `commits` passed.
pub fn forget() -> Result<()> {
    let dir = passed()?;
    match fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", dir.display()))
        }
        _ => Ok(()),
    }
}

fn git() -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root());
    cmd
}

/// The work item a branch named `<issue>-<short-name>` is for.
fn issue(branch: &str) -> Result<u32> {
    branch
        .split_once('-')
        .filter(|(_, name)| !name.is_empty())
        .and_then(|(number, _)| number.parse().ok())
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

/// What is wrong with the messages of work item `issue`'s commits, oldest
/// first, a line per problem naming its commit.
fn lint(issue: u32, commits: &[(String, String)]) -> Vec<String> {
    let refs = format!("Refs #{issue}");
    let closes = format!("Closes #{issue}");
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
        let has = |want: &str| message.lines().any(|line| line.trim_end() == want);
        // The tip of a branch that lands only part of an item says Refs
        // too.
        if i + 1 == commits.len() {
            if !has(&refs) && !has(&closes) {
                found.push(format!(
                    "is the last commit, so needs a `{refs}` or `{closes}` line"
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
        let short = sha.get(..12).unwrap_or(sha);
        problems.extend(found.into_iter().map(|what| format!("{short} {what}")));
    }
    problems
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
        assert_eq!(lint(123, &series), Vec::<String>::new());
        // A branch that lands part of the item.
        let part = [
            commit("Add the rules\n\nRefs #123"),
            commit("Add the check\n\nRefs #123"),
        ];
        assert_eq!(lint(123, &part), Vec::<String>::new());
    }

    #[test]
    fn finds_each_problem() {
        let long = "x".repeat(73);
        let series = [
            commit(&format!("{long}\nNo blank line\n\nRefs #123")),
            commit("Add it\n\nFixes #9\nRefs #123"),
            commit("Add more\n\nFixes: 9a507c6 (\"Short SHA\")\nRefs #7"),
            commit("Finish\n\nCo-authored-by: someone\nSee #123"),
        ];
        assert_eq!(
            lint(123, &series),
            [
                "9a507c6e556c has a subject of 73 characters, over 72",
                "9a507c6e556c needs a blank line after its subject",
                "9a507c6e556c has \"Fixes #9\", which closes an issue, and only the last commit may",
                "9a507c6e556c has \"Fixes: 9a507c6 (\\\"Short SHA\\\")\", which isn't \
                 `Fixes: <12 hex digits> (\"<subject>\")`",
                "9a507c6e556c needs a `Refs #123` line",
                "9a507c6e556c has a Co-authored-by trailer",
                "9a507c6e556c is the last commit, so needs a `Refs #123` or `Closes #123` line",
            ]
        );
    }

    #[test]
    fn reads_the_issue_from_the_branch() {
        assert_eq!(issue("123-practices").unwrap(), 123);
        assert!(issue("practices").is_err());
        assert!(issue("123-").is_err());
        assert!(issue("fix-cursor").is_err());
    }

    /// A renamed group in `ci` would drop out of the check silently.
    #[test]
    fn a_commit_gets_every_fast_check_and_no_slow_one() {
        let names: Vec<String> = commit_steps()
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
