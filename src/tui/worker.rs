//! Runs what the state asks for on threads, and sends back what came of it.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;
use std::{io, thread};

use crate::batch::{BatchEvent, Job, Outcome, Report, run_batch};
use crate::cli::short_path;
use crate::config::{Config, Source};
use crate::discover::{Repo, discover, reread_push_rules};
use crate::fetch::{Seen, fetch_all, read_all, read_each};
use crate::git::{CommitId, Git, Stop};
use crate::platform::open_page;
use crate::push::{PushPlan, Shown};
use crate::status::{Block, READ_LIMIT, RepoStatus, commit_detail};
use crate::text::Clean;
use crate::tui::app::{Effect, Msg};
use crate::tui::view::Empty;

/// Runs effects on threads. Dropping it stops every running git and waits until
/// they are gone.
///
/// It does not wait for the threads. One of them can be deep in a large folder,
/// or stuck in one on a network, where nothing can stop it. Such a thread starts
/// no more git and ends with the program.
pub struct Worker {
    git: Git,
    source: Source,
    tx: Sender<Msg>,
    quit: Stop,
    /// Stops the last run that was started.
    run: Stop,
    /// The limit for `Recheck`: `READ_LIMIT`, except in tests.
    pub read_limit: Duration,
}

impl Worker {
    /// A worker that reads the config at `source` and sends its results to `tx`.
    pub fn new(git: Git, source: Source, tx: Sender<Msg>) -> Self {
        let quit = Stop::default();
        Self {
            git: git.ending_with(&quit),
            source,
            tx,
            quit,
            run: Stop::default(),
            read_limit: READ_LIMIT,
        }
    }

    /// Start on this and return at once. Leaving the program is not done here,
    /// so `Quit` and `Interrupt` do nothing.
    pub fn perform(&mut self, effect: Effect) {
        let tx = self.tx.clone();
        match effect {
            Effect::Refresh => {
                let (git, source) = (self.git.clone(), self.source.clone());
                let started = start(move || refresh(&git, &source, &tx));
                // Without an answer the view would wait for this refresh for ever.
                if let Err(error) = started {
                    send(&self.tx, Msg::LoadFailed(no_thread(&error)));
                }
            }
            Effect::Recheck(seen) => {
                let (git, source) = (self.git.clone(), self.source.clone());
                let limit = self.read_limit;
                let started = start(move || recheck(&git, &source, &seen, limit, &tx));
                // Without an answer there would never be another pass.
                if let Err(error) = started {
                    send(&self.tx, pass_not_started(&error));
                }
            }
            Effect::Prepare {
                ticket,
                repos,
                shown,
            } => {
                let (git, source) = (self.git.clone(), self.source.clone());
                let asked = repos.clone();
                let started = start(move || {
                    let msg = match prepare(&git, &source, repos, &shown) {
                        Ok(plan) => Msg::Planned { ticket, plan },
                        Err(why) => Msg::PlanFailed { ticket, why },
                    };
                    send(&tx, msg);
                });
                if let Err(error) = started {
                    let plan = unread_plan(&asked, &error);
                    send(&self.tx, Msg::Planned { ticket, plan });
                }
            }
            Effect::ReadCommit { repo, id } => {
                let git = self.git.clone();
                let asked = (repo.clone(), id.clone());
                let started = start(move || {
                    let detail = commit_detail(&git, &repo, &id);
                    let repo = repo.path;
                    send(&tx, Msg::Detail { repo, id, detail });
                });
                // Without an answer the view would say for ever that it reads.
                if let Err(error) = started {
                    let (repo, id) = asked;
                    send(&self.tx, detail_not_read(&repo, &id, &error));
                }
            }
            Effect::Run(jobs) => {
                // A new one each time, because a stop is never taken back.
                self.run = Stop::default();
                let (git, source) = (self.git.clone(), self.source.clone());
                let stop = self.run.clone();
                let repos: Vec<_> = jobs.iter().map(|job| job.repo().clone()).collect();
                let started = start(move || run(&git, &source, jobs, &stop, &tx));
                if let Err(error) = started {
                    not_started(repos, &error, &self.tx);
                }
            }
            Effect::StopRun => self.run.request(),
            Effect::Open(page) => {
                let shown = page.clone();
                let started = start(move || {
                    if !open_page(&page) {
                        send(&tx, Msg::NotOpened(page));
                    }
                });
                if started.is_err() {
                    send(&self.tx, Msg::NotOpened(shown));
                }
            }
            Effect::Quit | Effect::Interrupt => {}
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.quit.now();
        // Nothing listens for signals with this stop. The call is used for what
        // else it does: it returns once no git runs, and none can start then.
        self.quit.exit_on_signal();
    }
}

/// Unlike `thread::spawn`, this does not panic when there is no room for a thread.
fn start(work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    thread::Builder::new().spawn(work).map(drop)
}

/// Nobody listens once the view has closed, and then nobody needs to know.
fn send(tx: &Sender<Msg>, msg: Msg) {
    let _ = tx.send(msg);
}

/// Find the repos, read them, then fetch each. Sends `Loaded` and then one
/// `Fetched` for each repo in it, or only `LoadFailed`.
fn refresh(git: &Git, source: &Source, tx: &Sender<Msg>) {
    let config = match source.load() {
        Ok(config) => config,
        Err(error) => return send(tx, Msg::LoadFailed(Clean::new(&error.to_string()))),
    };
    let repos = discover(&config);
    let statuses = read_all(git, &repos);
    send(tx, Msg::Loaded(statuses, where_searched(&config, source)));
    fetch_all(git, &repos, &|status| {
        send(tx, Msg::Fetched(Box::new(status)));
    });
}

/// Find the repos and read those that no longer look as they did at `seen`, from
/// local data only. Always ends with `PassDone`.
fn recheck(git: &Git, source: &Source, seen: &Seen, limit: Duration, tx: &Sender<Msg>) {
    let config = match source.load() {
        Ok(config) => config,
        Err(error) => {
            let config_error = Some(Clean::new(&error.to_string()));
            return send(tx, Msg::PassDone { config_error });
        }
    };
    let repos = discover(&config);
    let searched = where_searched(&config, source);
    send(tx, Msg::Found(repos.clone(), searched));
    read_each(git, &repos, seen, limit, &|status| {
        send(tx, Msg::Reread(Box::new(status)));
    });
    send(tx, Msg::PassDone { config_error: None });
}

/// Read these repos from local data and plan their push, by the push rules that
/// the config holds now. Those the repos came with may be from long ago.
///
/// The error says why the config cannot be read. Nothing may be pushed then.
fn prepare(
    git: &Git,
    source: &Source,
    mut repos: Vec<Repo>,
    shown: &Shown,
) -> Result<PushPlan, Clean> {
    reread_push_rules(source, &mut repos).map_err(|error| Clean::new(&error.to_string()))?;
    Ok(PushPlan::new(&read_all(git, &repos), Some(shown)))
}

/// What `recheck` sends, when it could not be started.
fn pass_not_started(error: &io::Error) -> Msg {
    Msg::PassDone {
        config_error: Some(no_thread(error)),
    }
}

/// The answer to `ReadCommit`, when it could not be started.
fn detail_not_read(repo: &Repo, id: &CommitId, error: &io::Error) -> Msg {
    Msg::Detail {
        repo: repo.path.clone(),
        id: id.clone(),
        detail: Err(vec![no_thread(error)]),
    }
}

/// What to name if this config leads to no repos.
fn where_searched(config: &Config, source: &Source) -> Empty {
    let short = |path: &Path| PathBuf::from(short_path(path, &source.home).as_str());
    let roots = config.roots.iter();
    Empty {
        config: short(&source.path),
        roots: roots.map(|root| (short(&root.path), root.depth)).collect(),
    }
}

/// Do the jobs. Sends one `Finished` for each, and then `BatchDone`.
fn run(git: &Git, source: &Source, jobs: Vec<Job>, stop: &Stop, tx: &Sender<Msg>) {
    run_batch(git, source, jobs, stop, &mut |event| {
        send(tx, Msg::Batch(event));
    });
    send(tx, Msg::BatchDone);
}

/// What `run` sends, when it could not be started.
fn not_started(repos: Vec<Repo>, error: &io::Error, tx: &Sender<Msg>) {
    for repo in repos {
        let report = Report {
            repo,
            outcome: Outcome::NotStarted,
            output: vec![no_thread(error)],
            after: None,
        };
        send(tx, Msg::Batch(BatchEvent::Finished(report)));
    }
    send(tx, Msg::BatchDone);
}

/// The plan for repos that nothing could read. It pushes nothing and names them.
fn unread_plan(repos: &[Repo], error: &io::Error) -> PushPlan {
    let unread = |repo| RepoStatus::blocked(repo, Block::ReadFailed(vec![no_thread(error)]));
    let statuses: Vec<_> = repos.iter().map(unread).collect();
    PushPlan::new(&statuses, None)
}

fn no_thread(error: &io::Error) -> Clean {
    Clean::new(&format!("Could not start a thread: {error}"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;

    use super::*;
    use crate::status::sample;

    #[test]
    fn without_a_thread_there_is_still_an_answer() {
        let error = io::Error::other("no room");
        let repos = vec![sample("api", 1, 0).repo, sample("web", 1, 0).repo];
        let plan = unread_plan(&repos, &error);
        assert!(plan.is_empty());
        assert_eq!(
            plan.notes(),
            ["Skipping api: read failed", "Skipping web: read failed"]
        );
        let line = "Could not start a thread: no room";
        let pass = pass_not_started(&error);
        assert!(
            matches!(pass, Msg::PassDone { config_error: Some(text) } if text.as_str() == line)
        );
        let id = sample("api", 1, 0).unpushed[0].id.clone();
        let detail = detail_not_read(&repos[0], &id, &error);
        assert!(matches!(
            detail,
            Msg::Detail { repo, id: of, detail: Err(lines) }
                if repo == repos[0].path && of == id && lines == [Clean::new(line)]
        ));
        let (tx, rx) = mpsc::channel();
        not_started(repos, &error, &tx);
        drop(tx);
        let mut told: Vec<PathBuf> = Vec::new();
        let mut done = 0;
        for msg in rx {
            match msg {
                Msg::Batch(BatchEvent::Finished(report)) if done == 0 => {
                    assert_eq!(report.outcome, Outcome::NotStarted);
                    assert_eq!(report.output, [Clean::new(line)]);
                    told.push(report.repo.path);
                }
                Msg::BatchDone => done += 1,
                _ => panic!("nothing else is sent, and nothing after the end"),
            }
        }
        assert_eq!((told.len(), done), (2, 1));
    }
}
