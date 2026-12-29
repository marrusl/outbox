//! The threads behind the full screen view: every request gets its answer.

mod support;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use outbox::batch::{BatchEvent, Job, Outcome, Report};
use outbox::config::Source;
use outbox::fetch::Seen;
use outbox::git::CommitId;
use outbox::push::{PushPlan, Shown, push};
use outbox::status::{RepoStatus, read, read_if_changed};
use outbox::tui::app::{App, Effect, Msg};
use outbox::tui::worker::Worker;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use support::{World, behind, listing_git, repo_at, scripted_git, tripwire};

/// How long an answer may take.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// Every repo under `work`.
const CONFIG: &str = "roots = [\"{w}/work\"]\n";

fn worker(w: &World) -> (Worker, Receiver<Msg>) {
    let (tx, rx) = mpsc::channel();
    (Worker::new(w.git(), w.source(), tx), rx)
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
    w.config(CONFIG);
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
    w.config(CONFIG);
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
        w.config(CONFIG);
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
    w.config(CONFIG);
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

#[test]
fn a_pass_reads_changes_and_never_contacts_the_remote() {
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    let contacts = tripwire(&w, &r);
    w.config(CONFIG);
    let (mut worker, rx) = worker(&w);
    let mut pass = |seen: Seen| {
        worker.perform(Effect::Recheck(seen));
        let mut read = None;
        loop {
            match rx.recv_timeout(ANSWER_WAIT).unwrap() {
                Msg::Found(repos, _) => assert_eq!(repos.len(), 1),
                Msg::Reread(s) => read = Some(*s),
                Msg::PassDone { config_error } => {
                    assert_eq!((config_error, contacts()), (None, 0));
                    return read;
                }
                _ => panic!(),
            }
        }
    };
    let first = pass(Seen::new()).unwrap();
    assert_eq!(first.to_pull.len(), 0); // the remote is ahead, and nobody has looked
    let seen = Seen::from([(r.clone(), first.seen.unwrap())]);
    assert_eq!(pass(seen.clone()), None);
    w.sh(&r, &["fetch", "-q"]); // an agent fetches
    assert!(contacts() > 0);
    let second = pass(seen).unwrap();
    assert_eq!(second.to_pull.len(), 1);
    w.sh(&r, &["merge", "-q", "--ff-only", "origin/main"]);
    w.commit(&r, "two");
    let third = pass(Seen::from([(r.clone(), second.seen.unwrap())])).unwrap();
    assert_eq!((third.unpushed.len(), third.to_pull.len()), (1, 0));
    w.sh(&r, &["push", "-q"]); // and pushes
    contacts();
    let fourth = pass(Seen::from([(r.clone(), third.seen.unwrap())])).unwrap();
    assert_eq!(fourth.unpushed.len(), 0);
}

#[test]
fn the_cheap_check_never_feeds_a_push() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let included = w.path().join("included");
    std::fs::write(&included, "").unwrap();
    w.sh(&r, &["config", "include.path", included.to_str().unwrap()]);
    w.config(CONFIG);
    let (mut worker, rx) = worker(&w);
    let next = || rx.recv_timeout(ANSWER_WAIT).unwrap();
    worker.perform(Effect::Refresh);
    let (Msg::Loaded(..), Msg::Fetched(before)) = (next(), next()) else {
        panic!()
    };
    let confirmed = PushPlan::new(&[(*before).clone()], None)
        .confirm()
        .remove(0);
    std::fs::write(&included, "[remote \"origin\"]\npushurl = /other\n").unwrap();
    assert_eq!(read_if_changed(&w.git(), &repo_at(&r), before.seen), None); // the known limit
    worker.perform(Effect::Prepare {
        ticket: 1,
        repos: vec![repo_at(&r)],
        shown: Shown::new(),
    });
    let Msg::Planned { plan, .. } = next() else {
        panic!()
    };
    assert_eq!(
        (plan.is_empty(), plan.notes()),
        (true, vec!["Skipping api: push elsewhere".to_string()])
    );
    assert_eq!(push(&w.git(), &w.source(), &confirmed).0, Outcome::Changed);
    worker.perform(Effect::Refresh); // opening and `r`
    let Msg::Loaded(rows, _) = next() else {
        panic!()
    };
    assert_eq!(rows[0].state().as_str(), "push elsewhere");
}

#[test]
fn a_stuck_repo_does_not_hold_up_the_others() {
    let w = World::new();
    let stuck = w.repo("api");
    w.hook(&stuck, "stall", "sleep 60");
    w.sh(
        &stuck,
        &[
            "config",
            "core.fsmonitor",
            stuck.join(".git/hooks/stall").to_str().unwrap(),
        ],
    );
    w.repo("notes");
    w.repo("website");
    w.config(CONFIG);
    // A limit that no slow machine reaches, so the stuck one is still stuck.
    let (mut patient, rx) = worker(&w);
    patient.read_limit = Duration::from_secs(60);
    patient.perform(Effect::Recheck(Seen::new()));
    let next = || rx.recv_timeout(ANSWER_WAIT).unwrap();
    assert!(matches!(next(), Msg::Found(repos, _) if repos.len() == 3));
    let mut read = [(); 2].map(|()| match next() {
        Msg::Reread(status) => status.repo.label.to_string(),
        _ => panic!("the pass goes on"),
    });
    read.sort();
    assert_eq!(read, ["notes", "website"]);
    drop(patient);
    // At its limit it is given up, and the pass ends.
    let (mut worker, rx) = worker(&w);
    worker.read_limit = Duration::from_secs(1);
    let (_, read, error) = whole_pass(&mut worker, &rx, Seen::new());
    let stuck = read.iter().find(|s| s.repo.label.as_str() == "api");
    assert_eq!(stuck.unwrap().state().as_str(), "read failed");
    assert_eq!((read.len(), error), (3, None));
}

#[test]
fn a_bad_config_ends_the_pass_with_its_message() {
    let w = World::new();
    w.config("rots = []");
    let (mut worker, rx) = worker(&w);
    worker.perform(Effect::Recheck(Seen::new()));
    let msg = rx.recv_timeout(ANSWER_WAIT).unwrap();
    assert!(
        matches!(msg, Msg::PassDone { config_error: Some(text) } if text.as_str().contains("line 1"))
    );
}

/// One whole pass: the labels it found, what it read, and its last message.
fn whole_pass(
    worker: &mut Worker,
    rx: &Receiver<Msg>,
    seen: Seen,
) -> (Vec<String>, Vec<RepoStatus>, Option<String>) {
    worker.perform(Effect::Recheck(seen));
    let (mut found, mut read) = (Vec::new(), Vec::new());
    loop {
        match rx.recv_timeout(ANSWER_WAIT).expect("the pass ends") {
            Msg::Found(repos, _) => found.extend(repos.iter().map(|r| r.label.to_string())),
            Msg::Reread(status) => read.push(*status),
            Msg::PassDone { config_error } => {
                return (found, read, config_error.map(|text| text.to_string()));
            }
            _ => panic!("not about a pass"),
        }
    }
}

/// What the next pass is given after these reads.
fn seen(read: &[RepoStatus]) -> Seen {
    let known = read
        .iter()
        .filter_map(|s| Some((s.repo.path.clone(), s.seen?)));
    known.collect()
}

#[test]
fn a_pass_runs_only_git_commands_that_read() {
    // `remote` is `remote` alone or `remote get-url`.
    const READS: [&str; 6] = [
        "for-each-ref",
        "status",
        "remote",
        "show-ref",
        "rev-parse",
        "log",
    ];
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    w.sh(&r, &["fetch", "-q"]);
    let web = w.repo("website");
    w.commit(&web, "two");
    w.sh(&w.repo("notes"), &["switch", "-qc", "x"]);
    w.config(CONFIG);
    let (git, commands) = listing_git(&w, "");
    let source = Source {
        path: w.path().join("config.toml"),
        home: w.path(),
    };
    let (tx, rx) = mpsc::channel();
    let mut worker = Worker::new(git, source, tx);
    let subcommands = || {
        let command = |line: String| {
            let mut words = line.split(' ').map(str::to_owned).peekable();
            while words
                .peek()
                .is_some_and(|word| word == "-C" || word == "-c")
            {
                words.nth(1);
            }
            let words: Vec<_> = words.collect();
            assert!(
                words[0] != "remote"
                    || matches!(words.get(1).map(String::as_str), None | Some("get-url")),
                "{line}"
            );
            words[0].clone()
        };
        commands().into_iter().map(command).collect::<Vec<_>>()
    };
    let (found, read, _) = whole_pass(&mut worker, &rx, Seen::new());
    assert_eq!((found.len(), read.len()), (3, 3));
    let run = subcommands();
    assert!(
        run.iter().all(|name| READS.contains(&name.as_str())),
        "{run:?}"
    );
    assert!(
        READS.iter().all(|name| run.iter().any(|r| r == name)),
        "{run:?}"
    );
    // With nothing new, two for each repo.
    assert!(whole_pass(&mut worker, &rx, seen(&read)).1.is_empty());
    let mut run = subcommands();
    run.sort();
    assert_eq!(run, [["for-each-ref"; 3], ["status"; 3]].concat());
}

#[test]
fn a_pass_follows_the_rules_and_folders_of_the_config() {
    let w = World::new();
    w.repo("api");
    w.repo("website");
    let (mut worker, rx) = worker(&w);
    w.config(CONFIG);
    let (_, read, _) = whole_pass(&mut worker, &rx, Seen::new());
    let seen = seen(&read);
    let rule = "[[rule]]\npath = \"{w}/work/api\"\npush = false\n";
    w.config(&format!("{CONFIG}{rule}"));
    let (found, read, _) = whole_pass(&mut worker, &rx, seen.clone());
    assert_eq!((found.len(), read.len()), (2, 1)); // only the one that differs
    assert_eq!(
        (read[0].repo.label.as_str(), read[0].state().as_str()),
        ("api", "pull only")
    );
    w.config(&[CONFIG, "exclude = [\"{w}/work/api\"]\n"].concat());
    assert_eq!(
        whole_pass(&mut worker, &rx, seen.clone()),
        (vec!["website".into()], vec![], None)
    );
    w.config("roots = [\"{w}/gone\"]\n");
    let (found, read, _) = whole_pass(&mut worker, &rx, seen);
    assert_eq!(
        (found, read[0].state().as_str()),
        (vec!["gone".into()], "not found")
    );
    w.config("");
    assert_eq!(
        whole_pass(&mut worker, &rx, Seen::new()),
        (vec![], vec![], None)
    );
    std::fs::remove_file(w.path().join("config.toml")).unwrap();
    let (found, _, error) = whole_pass(&mut worker, &rx, Seen::new());
    assert!(found.is_empty() && error.unwrap().contains("no config"));
}

/// `CONFIG` with a rule that `api` is never pushed.
fn ruled() -> String {
    format!("{CONFIG}[[rule]]\npath = \"{{w}}/work/api\"\npush = false\n")
}

/// Send this to the view, and start on what it asks for.
fn tell(app: &mut App, worker: &mut Worker, msg: Msg) {
    for effect in app.update(msg) {
        worker.perform(effect);
    }
}

fn key(code: char) -> Msg {
    Msg::Key(KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE))
}

/// A view that has just listed its repos, and the results of their fetches,
/// which it does not have yet. `late` comes first.
fn opened(worker: &mut Worker, rx: &Receiver<Msg>, late: &str) -> (App, Vec<Msg>) {
    let next = || rx.recv_timeout(ANSWER_WAIT).unwrap();
    let mut app = App::new();
    worker.perform(Effect::Refresh);
    app.update(next());
    let mut fetched: Vec<_> = app.rows.iter().map(|_| next()).collect();
    fetched.sort_by_key(
        |msg| !matches!(msg, Msg::Fetched(status) if status.repo.label.as_str() == late),
    );
    (app, fetched)
}

/// Press `P` and give the view the answer to what it asks for.
fn press_push(app: &mut App, worker: &mut Worker, rx: &Receiver<Msg>) {
    tell(app, worker, key('P'));
    let answer = rx.recv_timeout(ANSWER_WAIT).unwrap();
    assert!(matches!(
        answer,
        Msg::Planned { .. } | Msg::PlanFailed { .. }
    ));
    tell(app, worker, answer);
}

const PULL_ONLY: &str = "Nothing to push. Skipping api: pull only.";

#[test]
fn a_fetch_from_before_a_new_rule_leaves_nothing_to_push() {
    let w = World::new();
    w.commit(&w.repo("api"), "two");
    let tip = w.remote_tip("api", "main");
    w.config(CONFIG);
    let (mut worker, rx) = worker(&w);
    let (mut app, mut fetched) = opened(&mut worker, &rx, "api");
    // It arrives after a whole pass with the new rule.
    w.config(&ruled());
    tell(&mut app, &mut worker, Msg::Tick(Duration::from_secs(60)));
    loop {
        let msg = rx.recv_timeout(ANSWER_WAIT).unwrap();
        let done = matches!(msg, Msg::PassDone { .. });
        app.update(msg);
        if done {
            break;
        }
    }
    app.update(fetched.remove(0));
    assert!(!app.rows[0].status.repo.may_push);
    press_push(&mut app, &mut worker, &rx);
    assert_eq!(app.status_line(), PULL_ONLY);
    assert_eq!(app.update(key('y')), []);
    assert_eq!(w.remote_tip("api", "main"), tip);
}

#[test]
fn a_rule_that_a_discarded_pass_found_counts_for_a_push() {
    let w = World::new();
    w.commit(&w.repo("api"), "two");
    w.repo("website");
    let tip = w.remote_tip("api", "main");
    w.config(CONFIG);
    let (mut worker, rx) = worker(&w);
    let (mut app, mut fetched) = opened(&mut worker, &rx, "website");
    app.update(fetched.remove(1));
    w.config(&ruled());
    tell(&mut app, &mut worker, Msg::Tick(Duration::from_secs(60)));
    let found = rx.recv_timeout(ANSWER_WAIT).unwrap();
    assert!(matches!(&found, Msg::Found(repos, _) if !repos[0].may_push));
    app.update(found);
    // The other repo's fetch ends before the pass has read `api`.
    app.update(fetched.remove(0));
    loop {
        let msg = rx.recv_timeout(ANSWER_WAIT).unwrap();
        let done = matches!(msg, Msg::PassDone { .. });
        app.update(msg);
        if done {
            break;
        }
    }
    let api = app.current().unwrap();
    assert!(api.status.repo.label.as_str() == "api" && api.status.repo.may_push);
    press_push(&mut app, &mut worker, &rx);
    assert_eq!(app.status_line(), PULL_ONLY);
    assert_eq!(app.update(key('y')), []);
    assert_eq!(w.remote_tip("api", "main"), tip);
}

#[test]
fn a_rule_added_just_before_a_push_counts() {
    let w = World::new();
    w.commit(&w.repo("api"), "two");
    let tip = w.remote_tip("api", "main");
    w.config(CONFIG);
    let (mut worker, rx) = worker(&w);
    let (mut app, fetched) = opened(&mut worker, &rx, "api");
    fetched.into_iter().for_each(|msg| drop(app.update(msg)));
    w.config(&ruled());
    press_push(&mut app, &mut worker, &rx);
    assert_eq!(app.status_line(), PULL_ONLY);
    assert_eq!(app.update(key('y')), []);
    assert_eq!(w.remote_tip("api", "main"), tip);
}

#[test]
fn a_rule_removed_just_before_a_push_no_longer_counts() {
    let w = World::new();
    let tip = w.commit(&w.repo("api"), "two");
    w.config(&ruled());
    let (mut worker, rx) = worker(&w);
    let (mut app, fetched) = opened(&mut worker, &rx, "api");
    fetched.into_iter().for_each(|msg| drop(app.update(msg)));
    assert_eq!(app.rows[0].status.state().as_str(), "pull only");
    w.config(CONFIG);
    press_push(&mut app, &mut worker, &rx);
    app.arm();
    // The last check before the push has to go by the new rules as well.
    tell(&mut app, &mut worker, key('y'));
    let reports = reports(&rx);
    assert_eq!(outcomes(&reports), [Outcome::Pushed(1)]);
    assert_eq!(w.remote_tip("api", "main"), tip.as_str());
}

#[test]
fn with_a_broken_config_nothing_is_pushed() {
    let w = World::new();
    w.commit(&w.repo("api"), "two");
    let tip = w.remote_tip("api", "main");
    w.config(CONFIG);
    let (mut worker, rx) = worker(&w);
    let (mut app, fetched) = opened(&mut worker, &rx, "api");
    fetched.into_iter().for_each(|msg| drop(app.update(msg)));
    w.config("rots = []");
    press_push(&mut app, &mut worker, &rx);
    let line = app.status_line();
    assert!(line.contains("line 1") && line.contains("rots"), "{line}");
    assert_eq!(app.rows.len(), 1);
    app.arm();
    assert_eq!(app.update(key('y')), []);
    assert_eq!(w.remote_tip("api", "main"), tip);
    // It stays until the config can be read, and then a push works again.
    assert_eq!(app.status_line(), line);
    w.config(CONFIG);
    press_push(&mut app, &mut worker, &rx);
    app.arm();
    assert!(matches!(app.update(key('y'))[..], [Effect::Run(_)]));
    app.update(Msg::BatchDone);
    assert!(!app.status_line().contains("line 1"));
}

/// A view with the question whether to push these repos, each with one commit.
fn asking(w: &World, worker: &mut Worker, rx: &Receiver<Msg>, names: &[&str]) -> App {
    for name in names {
        w.commit(&w.repo(name), "two");
    }
    w.config(CONFIG);
    let (mut app, fetched) = opened(worker, rx, "");
    fetched.into_iter().for_each(|msg| drop(app.update(msg)));
    tell(&mut app, worker, key('a'));
    press_push(&mut app, worker, rx);
    app.arm();
    app
}

/// Whether the remote has the commit of each of these.
fn pushed(w: &World, names: &[&str]) -> Vec<bool> {
    let is_there = |name: &&str| {
        let tip = w.sh(&w.path().join("work").join(name), &["rev-parse", "HEAD"]);
        w.remote_tip(name, "main") == tip
    };
    names.iter().map(is_there).collect()
}

/// What is said about each repo that was skipped, its lines joined.
fn why_not(reports: &[Report]) -> Vec<String> {
    let skipped = reports.iter().filter(|r| r.outcome == Outcome::Changed);
    let text = |report: &Report| {
        let lines = report.output.iter().map(|line| line.as_str().to_owned());
        lines.collect::<Vec<_>>().join("|")
    };
    skipped.map(text).collect()
}

const RULED: &str = "The config says push = false for this repo, so it is only pulled.";

/// What is said about a repo that is not pushed because of the config `rots`.
fn unreadable(w: &World) -> String {
    w.config("rots = []");
    let error = w.source().load().unwrap_err();
    format!("Not pushed, because it could not be checked:|{error}")
}

#[test]
fn a_config_saved_while_the_view_waits_for_a_fetch_counts() {
    for (broken, line) in [(false, PULL_ONLY), (true, "rots")] {
        let w = World::new();
        w.commit(&w.repo("api"), "two");
        w.config(CONFIG);
        let (mut worker, rx) = worker(&w);
        let (mut app, mut fetched) = opened(&mut worker, &rx, "api");
        tell(&mut app, &mut worker, key('P'));
        assert!(app.status_line().starts_with("Waiting for the fetch"));
        if broken {
            w.config("rots = []");
        } else {
            w.never_push("api");
        }
        tell(&mut app, &mut worker, fetched.remove(0));
        let answer = rx.recv_timeout(ANSWER_WAIT).unwrap();
        tell(&mut app, &mut worker, answer);
        assert!(app.status_line().contains(line), "{}", app.status_line());
        app.arm();
        assert_eq!(app.update(key('y')), []);
        assert_eq!(pushed(&w, &["api"]), [false]);
    }
}

#[test]
fn a_config_saved_while_the_view_asks_counts_for_each_push() {
    let names = ["api", "website"];
    for broken in [false, true] {
        let w = World::new();
        let (mut worker, rx) = worker(&w);
        let mut app = asking(&w, &mut worker, &rx, &names);
        let why = if broken {
            vec![unreadable(&w); 2]
        } else {
            w.never_push("api");
            vec![RULED.to_owned()]
        };
        tell(&mut app, &mut worker, key('y'));
        let reports = reports(&rx);
        assert_eq!(why_not(&reports), why);
        assert_eq!(pushed(&w, &names), [false, !broken]);
    }
}

#[test]
fn a_rule_removed_while_the_view_asks_adds_no_push() {
    let w = World::new();
    let names = ["api", "website"];
    for name in names {
        w.commit(&w.repo(name), "two");
    }
    w.never_push("api");
    let (mut worker, rx) = worker(&w);
    let (mut app, fetched) = opened(&mut worker, &rx, "");
    fetched.into_iter().for_each(|msg| drop(app.update(msg)));
    tell(&mut app, &mut worker, key('a'));
    press_push(&mut app, &mut worker, &rx);
    app.arm();
    w.config(CONFIG);
    tell(&mut app, &mut worker, key('y'));
    assert_eq!(outcomes(&reports(&rx)), [Outcome::Pushed(1)]);
    assert_eq!(pushed(&w, &names), [false, true]);
}

#[test]
fn a_config_saved_while_the_view_runs_a_push_counts_for_the_next() {
    let names = ["api", "notes", "website"];
    for broken in [false, true] {
        let w = World::new();
        let (mut worker, rx) = worker(&w);
        let mut app = asking(&w, &mut worker, &rx, &names);
        let (runs, go) = waiting_hook(&w, &w.path().join("work/api"));
        tell(&mut app, &mut worker, key('y'));
        wait_for_file(&runs);
        let why = if broken {
            vec![unreadable(&w); 2]
        } else {
            w.never_push("notes");
            vec![RULED.to_owned()]
        };
        std::fs::write(go, "").unwrap();
        let reports = reports(&rx);
        assert_eq!(why_not(&reports), why);
        assert_eq!(pushed(&w, &names), [true, false, !broken]);
    }
}

#[test]
fn quitting_during_a_pass_still_ends_it() {
    let w = World::new();
    let r = w.repo("api");
    let mark = w.path().join("pid");
    w.hook(
        &r,
        "stall",
        &format!("echo $$ >{}; exec sleep 60", mark.display()),
    );
    let stall = r.join(".git/hooks/stall");
    w.sh(&r, &["config", "core.fsmonitor", stall.to_str().unwrap()]);
    w.config(CONFIG);
    let (mut worker, rx) = worker(&w);
    worker.perform(Effect::Recheck(Seen::new()));
    wait_for_file(&mark);
    drop(worker);
    let sent: Vec<_> = rx.iter().collect(); // ends with the thread
    assert!(matches!(
        &sent[..],
        [
            Msg::Found(..),
            Msg::Reread(_),
            Msg::PassDone { config_error: None }
        ]
    ));
}

#[test]
fn a_commit_is_read_and_always_answered() {
    let w = World::new();
    let r = w.repo("api");
    let id = w.commit(&r, "two");
    let gone = CommitId::parse(&"0".repeat(40)).unwrap();
    let ask = |id: &CommitId| Effect::ReadCommit {
        repo: repo_at(&r),
        id: id.clone(),
    };
    let answer = |rx: &Receiver<Msg>, asked: &CommitId| {
        let Ok(Msg::Detail { repo, id, detail }) = rx.recv_timeout(ANSWER_WAIT) else {
            panic!("no answer");
        };
        assert_eq!((repo.as_path(), &id), (r.as_path(), asked));
        detail
    };
    let (mut one, rx) = worker(&w);
    one.perform(ask(&id));
    let detail = answer(&rx, &id).unwrap();
    assert_eq!(
        (detail.id.clone(), detail.message[0].as_str()),
        (id.clone(), "two")
    );
    one.perform(ask(&gone));
    assert!(!answer(&rx, &gone).unwrap_err().is_empty());

    // A read that hangs ends when the view quits, and does not hold it up.
    let runs = w.path().join("runs");
    let hang = format!("echo x >{}; exec sleep 60", runs.display());
    let (git, _) = scripted_git(&w, &hang);
    let source = Source {
        path: w.path().join("config.toml"),
        home: w.path().join("home"),
    };
    let (tx, rx) = mpsc::channel();
    let mut stuck = Worker::new(git, source, tx);
    stuck.perform(ask(&id));
    wait_for_file(&runs);
    drop(stuck);
    assert!(answer(&rx, &id).is_err());
}
