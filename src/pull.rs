//! Pull one repo: fetch, then move the branch by fast-forward only.

use crate::batch::Outcome;
use crate::fetch::fetch_and_read;
use crate::git::{CommitId, End, Git, GitOutput};
use crate::status::{self, BRANCH_REFS, PullTarget, READ_LIMIT};
use crate::text::Clean;

/// What `git merge-base --is-ancestor` exits with when it is not one.
const NOT_AN_ANCESTOR: i32 = 1;
const STOPPED: &str = "Stopped. The pull may have finished, or left some files changed. \
                       Look at the repo before you go on.";
const NOT_CHECKED: &str = "The pull may have finished, but it could not be checked. \
                           Look at the repo before you go on.";

/// Fetch, then fast-forward the branch if it is still the one in `target` and
/// may still be pulled. Also returns what to show about it: what git and its
/// hooks printed, and what is worth adding.
///
/// It counts as pulled only if git reports success and the branch then has the
/// commits. Nothing is undone after a merge that failed or was stopped.
///
/// The merge has no time limit, because a hook may run for minutes.
pub fn pull(git: &Git, target: &PullTarget) -> (Outcome, Vec<Clean>) {
    let status = fetch_and_read(git, target.repo());
    if let Some(why) = status.fetch_failed {
        return (Outcome::FetchFailed, why);
    }
    match status.pull {
        Ok(now) if now == *target => {}
        Ok(_) => {
            let line = "The branch changed, so nothing was pulled.";
            return (Outcome::PullFailed, vec![Clean::new(line)]);
        }
        Err(block) => return (Outcome::PullFailed, block.explain()),
    }
    // Newest first, so this is the commit the upstream was at in that read.
    let Some(newest) = status.to_pull.first() else {
        return (Outcome::UpToDate, Vec::new());
    };
    let out = git.run(&target.repo().path, &merge_args(&newest.id), None);
    let (outcome, mut output) = result(status.to_pull.len(), out);
    if outcome.is_done()
        && let Err(why) = check(git, target, &newest.id)
    {
        output.push(why);
        return (Outcome::PullFailed, output);
    }
    (outcome, output)
}

/// Check that the branch now has this commit, or say why it is not certain.
///
/// Git's success alone does not show it: another branch may have been checked
/// out just before the merge, and a hook can move the branch back.
fn check(git: &Git, target: &PullTarget, commit: &CommitId) -> Result<(), Clean> {
    let branch = format!("{BRANCH_REFS}{}", target.branch());
    let args = ["merge-base", "--is-ancestor", commit.as_str(), &branch];
    let out = status::for_reading(git).run(&target.repo().path, &args, Some(READ_LIMIT));
    match out.map(|out| out.end) {
        Ok(End::Exited(0)) => Ok(()),
        Ok(End::Exited(NOT_AN_ANCESTOR)) => Err(Clean::new(&format!(
            "Git reported success, but {} does not have these commits. \
             Look at the repo before you go on.",
            target.branch()
        ))),
        _ => Err(Clean::new(NOT_CHECKED)),
    }
}

/// The arguments that fast-forward to this commit.
///
/// Each flag wins over the config, `branch.<name>.mergeOptions` included.
fn merge_args(commit: &CommitId) -> [&str; 6] {
    [
        "merge",
        // Keeps `merge.ff` from making a merge commit.
        "--ff-only",
        // Keeps the changes from being staged with the branch left where it was.
        "--no-squash",
        // Keeps uncommitted changes from being moved out of the way, which can
        // leave conflicts when git puts them back.
        "--no-autostash",
        // Keeps an incoming file from replacing an ignored one, which git does
        // by default and without a word.
        "--no-overwrite-ignore",
        commit.as_str(),
    ]
}

/// What became of a merge of `count` commits, and what to show about it.
fn result(count: usize, out: std::io::Result<GitOutput>) -> (Outcome, Vec<Clean>) {
    let out = match out {
        Ok(out) => out,
        Err(error) => {
            let line = format!("Could not run git: {error}");
            return (Outcome::PullFailed, vec![Clean::new(&line)]);
        }
    };
    let mut output = Clean::lines(&out.stdout);
    output.extend(Clean::lines(&out.stderr));
    let outcome = match out.end {
        End::Exited(0) => Outcome::Pulled(count),
        End::Exited(code) => {
            if output.is_empty() {
                output.push(Clean::new(&format!("git failed with exit code {code}.")));
            }
            Outcome::PullFailed
        }
        End::Stopped | End::TimedOut => {
            output.push(Clean::new(STOPPED));
            Outcome::PullFailed
        }
    };
    (outcome, output)
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::*;

    #[test]
    fn the_merge_command() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            merge_args(&CommitId::parse(id).unwrap()),
            [
                "merge",
                "--ff-only",
                "--no-squash",
                "--no-autostash",
                "--no-overwrite-ignore",
                id
            ]
        );
    }

    #[test]
    fn a_merge_that_did_not_succeed_always_says_why() {
        let out = |end, stdout: &str, stderr: &str| {
            Ok(GitOutput {
                end,
                stdout: stdout.into(),
                stderr: stderr.into(),
            })
        };
        let failed = Outcome::PullFailed;
        let cases = [
            (
                out(End::Exited(0), "a\x1b[1m\n", "b\n"),
                Outcome::Pulled(2),
                "a[1m|b",
            ),
            (out(End::Exited(1), "a\n", "b\n"), failed, "a|b"),
            (
                out(End::Exited(128), "", ""),
                failed,
                "git failed with exit code 128.",
            ),
            (
                out(End::Stopped, "a\n", ""),
                failed,
                &format!("a|{STOPPED}"),
            ),
            (
                Err(Error::new(ErrorKind::NotFound, "no such file")),
                failed,
                "Could not run git: no such file",
            ),
        ];
        for (out, outcome, expected) in cases {
            let (found, output) = result(2, out);
            let output: Vec<_> = output.iter().map(Clean::as_str).collect();
            assert_eq!((found, output.join("|").as_str()), (outcome, expected));
        }
    }
}
