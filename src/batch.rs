//! Run pushes and pulls one at a time, and report on each.

use std::path::PathBuf;

use crate::config::Source;
use crate::discover::Repo;
use crate::git::{Git, Stop, StopLevel};
use crate::pull::pull;
use crate::push::{ConfirmedPush, push};
use crate::status::{self, PullTarget, RepoStatus};
use crate::text::Clean;

/// How a push or pull ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// This many commits were pushed.
    Pushed(usize),
    /// The remote already had the commits.
    AlreadyPushed,
    /// Git reported no success, and listed nothing as sent. If the connection
    /// broke before the remote answered, the commits may still have arrived.
    PushFailed,
    /// Nothing was sent: the repo is not as it was confirmed, the config no longer
    /// allows it, or one of the two could not be checked.
    Changed,
    /// The commits may have reached the remote: the push was stopped, git failed
    /// after it listed them as sent, or it listed them as sent to another branch.
    Unknown,
    /// This many commits were pulled.
    Pulled(usize),
    /// There was nothing to pull.
    UpToDate,
    /// The pull's own fetch failed.
    FetchFailed,
    /// The repo was not pulled, or it is not certain that it was: the merge did
    /// not end with success, or the branch was not found to have the commits
    /// after it. Files may have changed then, and the branch may have moved.
    PullFailed,
    /// Stopped before anything was sent or fetched.
    NotStarted,
}

impl Outcome {
    /// The State column's words.
    pub fn word(&self) -> String {
        let word = match self {
            Self::Pushed(count) => return format!("pushed {count}"),
            Self::Pulled(count) => return format!("pulled {count}"),
            Self::AlreadyPushed => "already pushed",
            Self::PushFailed => "push failed",
            Self::Changed => "skipped",
            Self::Unknown => "unknown",
            Self::UpToDate => "up to date",
            Self::FetchFailed | Self::PullFailed => "pull failed",
            Self::NotStarted => "not started",
        };
        word.to_owned()
    }

    /// Whether nothing is left to do.
    pub fn is_done(&self) -> bool {
        matches!(
            self,
            Self::Pushed(_) | Self::AlreadyPushed | Self::Pulled(_) | Self::UpToDate
        )
    }
}

/// One thing to do to one repo.
#[derive(Debug, PartialEq, Eq)]
pub enum Job {
    /// Push what was confirmed.
    Push(ConfirmedPush),
    /// Fast-forward to the upstream.
    Pull(PullTarget),
}

impl Job {
    /// The repo it is for.
    pub fn repo(&self) -> &Repo {
        match self {
            Self::Push(confirmed) => confirmed.repo(),
            Self::Pull(target) => target.repo(),
        }
    }
}

/// What became of one job.
#[derive(Clone, Debug)]
pub struct Report {
    /// The repo it was for.
    pub repo: Repo,
    /// How it ended.
    pub outcome: Outcome,
    /// What git and its hooks printed, and what is worth adding.
    pub output: Vec<Clean>,
    /// The repo as read afterwards. None if the job was never started.
    pub after: Option<RepoStatus>,
}

/// Progress of a batch.
// Only one exists at a time, so its size does not matter.
#[allow(clippy::large_enum_variant)]
pub enum BatchEvent {
    /// The job for the repo at this path is under way.
    Started(PathBuf),
    /// A job is over, or will not be started.
    Finished(Report),
}

/// Run the jobs one at a time, reporting every one, including those never started.
///
/// The first stop request lets the job under way finish, and the next ends it.
///
/// Each push reads its rules from `source` again. A pull does not use it.
pub fn run_batch(
    git: &Git,
    source: &Source,
    jobs: Vec<Job>,
    stop: &Stop,
    on_event: &mut dyn FnMut(BatchEvent),
) {
    let stoppable = git.ending_with(stop);
    for job in jobs {
        let repo = job.repo().clone();
        if stop.level() >= StopLevel::AfterCurrent || git.stopped() {
            on_event(BatchEvent::Finished(Report {
                repo,
                outcome: Outcome::NotStarted,
                output: Vec::new(),
                after: None,
            }));
            continue;
        }
        on_event(BatchEvent::Started(repo.path.clone()));
        let (outcome, output) = match &job {
            Job::Push(confirmed) => push(&stoppable, source, confirmed),
            Job::Pull(target) => pull(&stoppable, target),
        };
        // Not with `stoppable`, so that a stopped push still gets a fresh row.
        let after = Some(status::read(git, &repo));
        on_event(BatchEvent::Finished(Report {
            repo,
            outcome,
            output,
            after,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_outcome_has_its_word() {
        for (outcome, word, done) in [
            (Outcome::Pushed(5), "pushed 5", true),
            (Outcome::AlreadyPushed, "already pushed", true),
            (Outcome::PushFailed, "push failed", false),
            (Outcome::Changed, "skipped", false),
            (Outcome::Unknown, "unknown", false),
            (Outcome::Pulled(3), "pulled 3", true),
            (Outcome::UpToDate, "up to date", true),
            (Outcome::FetchFailed, "pull failed", false),
            (Outcome::PullFailed, "pull failed", false),
            (Outcome::NotStarted, "not started", false),
        ] {
            assert_eq!((outcome.word().as_str(), outcome.is_done()), (word, done));
        }
    }
}
