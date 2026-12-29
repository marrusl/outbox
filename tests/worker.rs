//! The threads behind the full screen view: every request gets its answer.

mod support;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use outbox::batch::{BatchEvent, Job, Outcome, Report};
use outbox::config::Source;
use outbox::push::{PushPlan, Shown};
use outbox::status::read;
use outbox::tui::app::{Effect, Msg};
use outbox::tui::worker::Worker;
use support::{World, behind, repo_at};

/// How long an answer may take.
const ANSWER_WAIT: Duration = Duration::from_secs(10);

fn worker(w: &World) -> (Worker, Receiver<Msg>) {
    let (tx, rx) = mpsc::channel();
    let source = Source {
        path: w.path().join("config.toml"),
        home: w.path().join("home"),
    };
    (Worker::new(w.git(), source, tx), rx)
}

/// What a yes to all of these repos leads to.
fn pushes(w: &World, repos: &[&Path]) -> Vec<Job> {
    let read = repos.iter().map(|repo| read(&w.git(), &repo_at(repo)));
    let plan = PushPlan::new(&read.collect::<Vec<_>>(), None);
    plan.confirm().into_iter().map(Job::Push).collect()
}

fn pull(w: &World, repo: &Path) -> Job {
    Job::Pull(read(&w.git(), &repo_at(repo)).pull.unwrap())
}

/// Every report up to the end of the run.
fn reports(rx: &Receiver<Msg>) -> Vec<Report> {
    let mut reports = Vec::new();
    loop {
        match rx.recv_timeout(ANSWER_WAIT).expect("the run ends") {
            Msg::Batch(BatchEvent::Finished(report)) => reports.push(report),
            Msg::Batch(BatchEvent::Started(_)) => {}
            Msg::BatchDone => return reports,
            _ => panic!("not about a run"),
        }
    }
}

fn outcomes(reports: &[Report]) -> Vec<Outcome> {
    reports.iter().map(|report| report.outcome).collect()
}

/// A pre-push hook that says it runs, and then waits until a file is there.
/// Returns both files.
fn waiting_hook(w: &World, repo: &Path) -> (PathBuf, PathBuf) {
    let (runs, go) = (w.path().join("runs"), w.path().join("go"));
    let script = format!(
        "echo $$ >{}; while ! test -e {}; do sleep 0.05; done",
        runs.display(),
        go.display()
    );
    w.hook(repo, "pre-push", &script);
    (runs, go)
}

fn wait_for_file(path: &Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("no {}", path.display());
}

#[test]
fn a_plan_is_read_anew_and_always_answered() {
    let w = World::new();
    let (api, gone) = (w.repo("api"), w.repo("website"));
    w.commit(&api, "two");
    let repos = vec![repo_at(&api), repo_at(&gone)];
    std::fs::remove_dir_all(&gone).unwrap();
    let (mut worker, rx) = worker(&w);
    let ask = |repos, ticket| Effect::Prepare {
        ticket,
        repos,
        shown: Shown::new(),
    };
    worker.perform(ask(repos.clone(), 7));
    let Ok(Msg::Planned { ticket, plan }) = rx.recv_timeout(ANSWER_WAIT) else {
        panic!("no plan");
    };
    assert_eq!(
        (ticket, plan.question().as_str()),
        (7, "Push 1 commit from 1 repo?")
    );
    assert_eq!(
        plan.notes(),
        [
            "1 new commit since the table was drawn",
            "Skipping website: read failed"
        ]
    );
    // Also when the view quits while the repos are read.
    worker.perform(ask(repos, 8));
    drop(worker);
    let answer = rx.recv_timeout(ANSWER_WAIT);
    assert!(matches!(answer, Ok(Msg::Planned { ticket: 8, .. })));
}

#[test]
fn a_run_reports_every_job() {
    let w = World::new();
    let (api, web) = (w.repo("api"), w.repo("website"));
    let tip = w.commit(&api, "two");
    w.commit(&web, "two");
    w.hook(&web, "pre-push", "echo no; exit 1");
    let notes = behind(&w, "notes", "theirs");
    let mut jobs = pushes(&w, &[&api, &web]);
    jobs.push(pull(&w, &notes));
    let (mut worker, rx) = worker(&w);
    worker.perform(Effect::Run(jobs));
    let reports = reports(&rx);
    assert_eq!(
        outcomes(&reports),
        [Outcome::Pushed(1), Outcome::PushFailed, Outcome::Pulled(1)]
    );
    assert_eq!(w.remote_tip("api", "main"), tip.as_str());
}

#[test]
fn a_stopped_run_still_reports_every_job() {
    // Once: the push under way is finished. Twice: it is ended.
    for (stops, first) in [(1, Outcome::Pushed(1)), (2, Outcome::Unknown)] {
        let w = World::new();
        let (api, web) = (w.repo("api"), w.repo("website"));
        w.commit(&api, "two");
        w.commit(&web, "two");
        let before = w.remote_tip("website", "main");
        let (runs, go) = waiting_hook(&w, &api);
        let (mut worker, rx) = worker(&w);
        worker.perform(Effect::Run(pushes(&w, &[&api, &web])));
        wait_for_file(&runs);
        for _ in 0..stops {
            worker.perform(Effect::StopRun);
        }
        if stops == 1 {
            std::fs::write(&go, "").unwrap();
        }
        let found = reports(&rx);
        assert_eq!(outcomes(&found), [first, Outcome::NotStarted]);
        // Read after the stop, so its row is right.
        let after = found[0].after.as_ref().unwrap();
        assert!(after.push.is_ok(), "{after:?}");
        assert_eq!(w.remote_tip("website", "main"), before);
        // The stop was for that run only.
        std::fs::write(&go, "").unwrap();
        worker.perform(Effect::Run(pushes(&w, &[&web])));
        assert_eq!(outcomes(&reports(&rx)), [Outcome::Pushed(1)]);
    }
}

#[test]
fn quitting_ends_a_run_and_it_still_reports_every_job() {
    let w = World::new();
    let (api, web) = (w.repo("api"), w.repo("website"));
    w.commit(&api, "two");
    w.commit(&web, "two");
    let (runs, _) = waiting_hook(&w, &api);
    let (mut worker, rx) = worker(&w);
    worker.perform(Effect::Run(pushes(&w, &[&api, &web])));
    wait_for_file(&runs);
    drop(worker);
    assert_eq!(
        outcomes(&reports(&rx)),
        [Outcome::Unknown, Outcome::NotStarted]
    );
}
