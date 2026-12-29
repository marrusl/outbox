//! Pull one repo: fetch, then move the branch by fast-forward only.

use crate::batch::Outcome;
use crate::fetch::fetch_and_read;
use crate::git::{CommitId, End, Git, GitOutput};
use crate::status::PullTarget;
use crate::text::Clean;

/// Fetch, then fast-forward the branch if it is still the one in `target` and
/// may still be pulled. Also returns what to show about it: what git and its
/// hooks printed, and what is worth adding.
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
    result(status.to_pull.len(), out)
}

/// The arguments that fast-forward to this commit.
///
/// `--ff-only` wins over `merge.ff`, and `--no-autostash` over
/// `merge.autoStash`, which would move uncommitted changes out of the way and
/// can leave conflicts when it puts them back.
fn merge_args(commit: &CommitId) -> [&str; 4] {
    ["merge", "--ff-only", "--no-autostash", commit.as_str()]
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
            output.push(Clean::new("Stopped."));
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
            ["merge", "--ff-only", "--no-autostash", id]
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
            (out(End::Stopped, "a\n", ""), failed, "a|Stopped."),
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
