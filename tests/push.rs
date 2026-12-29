//! Pushing confirmed commits, alone and in a batch. Every remote is a bare repo
//! in a temporary folder.

mod support;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use outbox::batch::{BatchEvent, Job, Outcome, Report, run_batch};
use outbox::git::{CommitId, Stop};
use outbox::push::{ConfirmedPush, PushPlan, push};
use outbox::status::read;
use outbox::text::Clean;
use support::{World, executable, repo_at};

/// The first git that runs hooks named in a config.
const HOOKS_IN_CONFIG_SINCE: (u32, u32) = (2, 54);

/// The last line for a push whose end is not known.
const MAY_HAVE_GONE: &str = "The push may have gone through. A refresh shows whether it did.";

/// The last line for a push that failed in a way that a broken connection does.
const MAY_HAVE_ARRIVED: &str = "If the connection broke partway, the commits may have arrived. \
                                A refresh shows whether they did.";

/// A plan for these repos, from what they hold now.
fn plan_for(w: &World, repos: &[&PathBuf]) -> PushPlan {
    let statuses: Vec<_> = repos.iter().map(|r| read(&w.git(), &repo_at(r))).collect();
    PushPlan::new(&statuses, None)
}

/// Push these, with no rule against any, and return the reports.
fn go(w: &World, confirmed: Vec<ConfirmedPush>) -> Vec<Report> {
    w.config("");
    let mut reports = Vec::new();
    let jobs = confirmed.into_iter().map(Job::Push).collect();
    run_batch(
        &w.git(),
        &w.source(),
        jobs,
        &Stop::default(),
        &mut |event| {
            if let BatchEvent::Finished(report) = event {
                reports.push(report);
            }
        },
    );
    reports
}

fn text(report: &Report) -> Vec<&str> {
    report.output.iter().map(Clean::as_str).collect()
}

/// Remove `main` from the bare remote and leave a branch called `heads/main`,
/// at the same commit. Git takes `heads/main` for that one then.
fn rename_remote_main(w: &World, name: &str) {
    let remote = w.path().join(format!("remotes/example/{name}.git"));
    w.sh(&remote, &["update-ref", "refs/heads/heads/main", "main"]);
    w.sh(&remote, &["update-ref", "-d", "refs/heads/main"]);
}

/// Every ref the bare remote has, with its commit.
fn remote_refs(w: &World, name: &str) -> String {
    let remote = w.path().join(format!("remotes/example/{name}.git"));
    w.sh(
        &remote,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    )
}

#[test]
fn sends_the_confirmed_commit_and_nothing_later() {
    let w = World::new();
    let r = w.repo("api");
    w.hook(&r, "pre-push", "echo hook-advice >&2");
    let two = w.commit(&r, "two");
    w.sh(&r, &["config", "push.followTags", "true"]);
    w.sh(&r, &["tag", "-a", "v1", "-m", "x"]);
    let confirmed = plan_for(&w, &[&r]).confirm();
    w.commit(&r, "three");
    let reports = go(&w, confirmed);
    let [report] = &reports[..] else { panic!() };
    assert_eq!(report.outcome, Outcome::Pushed(1));
    assert_eq!(w.remote_tip("api", "main"), two.as_str());
    assert_eq!(
        w.sh(&w.path().join("remotes/example/api.git"), &["tag"]),
        ""
    );
    let text = text(report);
    assert!(
        text.contains(&"hook-advice") && text.contains(&"1 newer commit stayed local."),
        "{text:?}"
    );
    assert_eq!(report.after.as_ref().unwrap().unpushed.len(), 1);
}

#[test]
fn a_change_after_the_confirmation_skips_the_repo() {
    type Change = fn(&World, &Path);
    let changes: &[(&str, Change)] = &[
        ("amend", |w, r| {
            w.sh(
                r,
                &["commit", "-q", "--amend", "--allow-empty", "-m", "new"],
            );
        }),
        ("switch", |w, r| {
            w.sh(r, &["switch", "-qc", "x"]);
        }),
        ("pushurl", |w, r| {
            w.sh(r, &["config", "remote.origin.pushurl", "/other"]);
        }),
        ("url", |w, r| {
            w.sh(r, &["remote", "set-url", "origin", "/other"]);
        }),
        ("upstream", |w, r| {
            w.sh(r, &["config", "branch.main.merge", "refs/heads/x"]);
        }),
    ];
    for (name, change) in changes {
        let w = World::new();
        let r = w.repo("api");
        let before = w.remote_tip("api", "main");
        w.commit(&r, "two");
        let confirmed = plan_for(&w, &[&r]).confirm();
        change(&w, &r);
        let reports = go(&w, confirmed);
        assert_eq!(reports[0].outcome, Outcome::Changed, "{name}");
        assert_eq!(
            reports[0].output[0].as_str(),
            "changed since you confirmed",
            "{name}"
        );
        assert_eq!(w.remote_tip("api", "main"), before, "{name}");
    }
}

#[test]
fn a_new_transport_to_the_same_repo_is_a_change() {
    let w = World::new();
    let r = w.repo("api");
    let https = "https://github.com/example/api.git"; // never contacted
    w.sh(&r, &["remote", "set-url", "origin", https]);
    w.commit(&r, "two");
    let confirmed = plan_for(&w, &[&r]).confirm();
    assert_eq!(confirmed.len(), 1);
    let ssh = "git@github.com:example/api.git";
    w.sh(&r, &["config", "remote.origin.pushurl", ssh]);
    // A fine destination, but not the confirmed one.
    assert!(read(&w.git(), &repo_at(&r)).push.is_ok());
    assert_eq!(go(&w, confirmed)[0].outcome, Outcome::Changed);
}

#[test]
fn replaced_history_does_not_hide_an_amend() {
    type Replace = fn(&World, &Path, &CommitId, &CommitId);
    let ways: &[(&str, Replace)] = &[
        ("git replace", |w, r, new, confirmed| {
            w.sh(r, &["replace", "--graft", new.as_str(), confirmed.as_str()]);
        }),
        ("grafts", |_, r, new, confirmed| {
            let line = format!("{} {}\n", new.as_str(), confirmed.as_str());
            std::fs::write(r.join(".git/info/grafts"), line).unwrap();
        }),
    ];
    for (name, replace) in ways {
        let w = World::new();
        let r = w.repo("api");
        let before = w.remote_tip("api", "main");
        let two = w.commit(&r, "two");
        let confirmed = plan_for(&w, &[&r]).confirm();
        w.sh(&r, &["reset", "-q", "--hard", "HEAD~1"]);
        let new = w.commit(&r, "new");
        // Now git takes the confirmed commit for the parent of the new one.
        replace(&w, &r, &new, &two);
        assert_eq!(w.sh(&r, &["rev-parse", "HEAD^"]), two.as_str(), "{name}");
        assert_eq!(go(&w, confirmed)[0].outcome, Outcome::Changed, "{name}");
        assert_eq!(w.remote_tip("api", "main"), before, "{name}");
    }
}

#[test]
fn a_repo_that_cannot_be_checked_is_not_pushed() {
    let w = World::new();
    let r = w.repo("api");
    let before = w.remote_tip("api", "main");
    w.commit(&r, "two");
    let confirmed = plan_for(&w, &[&r]).confirm();
    std::fs::write(r.join(".git/config"), "[broken\n").unwrap();
    let reports = go(&w, confirmed);
    assert_eq!(reports[0].outcome, Outcome::Changed);
    let text = text(&reports[0]);
    assert_eq!(text[0], "Not pushed, because it could not be checked:");
    assert!(text[1].contains("bad config"), "{text:?}");
    assert_eq!(w.remote_tip("api", "main"), before);
}

#[test]
fn a_mixed_batch_carries_on_and_can_be_retried() {
    let w = World::new();
    let (a, b, c) = (w.repo("a"), w.repo("b"), w.repo("c"));
    for r in [&a, &b, &c] {
        w.commit(r, "two");
    }
    w.hook(&b, "pre-push", "echo no >&2; exit 1");
    let reports = go(&w, plan_for(&w, &[&a, &b, &c]).confirm());
    let outcomes: Vec<_> = reports.iter().map(|r| r.outcome).collect();
    assert_eq!(
        outcomes,
        [Outcome::Pushed(1), Outcome::PushFailed, Outcome::Pushed(1)]
    );
    // A hook's refusal is plain, so nothing is added about the connection.
    let seen = text(&reports[1]);
    assert_eq!((seen.len(), seen[0]), (2, "no"), "{seen:?}");
    w.hook(&b, "pre-push", "exit 0");
    assert_eq!(
        go(&w, plan_for(&w, &[&b]).confirm())[0].outcome,
        Outcome::Pushed(1)
    );
}

#[test]
fn a_repo_listed_twice_is_pushed_once() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let reports = go(&w, plan_for(&w, &[&r, &r]).confirm());
    let outcomes: Vec<_> = reports.iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, [Outcome::Pushed(1), Outcome::AlreadyPushed]);
    assert_eq!(text(&reports[1]), ["The remote already had these commits."]);
}

#[test]
fn git_refuses_what_it_should() {
    let w = World::new();
    let gone = w.repo("gone"); // its branch was deleted on the remote, unknown here
    w.commit(&gone, "two");
    w.sh(
        &w.path().join("remotes/example/gone.git"),
        &["update-ref", "-d", "refs/heads/main"],
    );
    let ahead = w.repo("ahead"); // the remote moved on, unknown here
    let theirs = w.commit(&ahead, "theirs");
    w.sh(&ahead, &["push", "-q"]);
    w.sh(&ahead, &["reset", "-q", "--hard", "HEAD~1"]);
    w.sh(&ahead, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    w.commit(&ahead, "ours");
    let done = w.repo("done"); // already pushed by someone else, unknown here
    w.commit(&done, "two");
    w.sh(&done, &["push", "-q"]);
    w.sh(&done, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
    let reports = go(&w, plan_for(&w, &[&gone, &ahead, &done]).confirm());
    let outcomes: Vec<_> = reports.iter().map(|r| r.outcome).collect();
    assert_eq!(
        outcomes,
        [
            Outcome::PushFailed,
            Outcome::PushFailed,
            Outcome::AlreadyPushed
        ]
    );
    assert_eq!(w.remote_tip("gone", "main"), "");
    assert_eq!(w.remote_tip("ahead", "main"), theirs.as_str());
    let hint = "The remote has commits that are not here. Refresh to see them.";
    assert_eq!(text(&reports[1]).last(), Some(&hint));
}

#[test]
fn a_hook_cannot_pass_a_failed_push_off_as_done() {
    let w = World::new();
    let r = w.repo("api");
    let before = w.remote_tip("api", "main");
    w.commit(&r, "two");
    let print = r#"read -r ref id rest; printf '%s\t%s:refs/heads/main\ta..b\nDone\n' "$1" "$id""#;
    let hook = |flag: &str, code: u8| {
        w.hook(
            &r,
            "pre-push",
            &format!("set -- '{flag}'\n{print}\nexit {code}"),
        );
    };
    // Nothing was sent. But git prints the same when it was, and then fails
    // over something else, so the answer is that it is not known.
    hook(" ", 1);
    let reports = go(&w, plan_for(&w, &[&r]).confirm());
    assert_eq!(reports[0].outcome, Outcome::Unknown);
    let seen = text(&reports[0]);
    assert!(seen[0].ends_with(":refs/heads/main a..b"), "{seen:?}");
    assert_eq!(seen.last(), Some(&MAY_HAVE_GONE));
    assert_eq!(w.remote_tip("api", "main"), before);

    hook("!", 0);
    let reports = go(&w, plan_for(&w, &[&r]).confirm());
    assert_eq!(reports[0].outcome, Outcome::Pushed(1));
    assert!(
        text(&reports[0])[0].starts_with('!'),
        "the hook printed nothing"
    );
}

#[test]
fn a_push_that_arrived_before_git_failed_is_unknown() {
    let w = World::new();
    let r = w.repo("api");
    let two = w.commit(&r, "two");
    // Refuses to move `origin/main`, which git does once the remote has it all.
    w.hook(&r, "reference-transaction", "exit 1");
    let reports = go(&w, plan_for(&w, &[&r]).confirm());
    assert_eq!(w.remote_tip("api", "main"), two.as_str());
    assert_eq!(reports[0].outcome, Outcome::Unknown);
    let seen = text(&reports[0]);
    assert!(seen.iter().any(|line| line.contains("aborted")), "{seen:?}");
    assert_eq!(seen.last(), Some(&MAY_HAVE_GONE));
}

#[test]
fn a_connection_that_breaks_partway_is_mentioned() {
    let w = World::new();
    let r = w.repo("api");
    let two = w.commit(&r, "two");
    // Ends the server's git once it has moved the branch, before it answers.
    let hook = w
        .path()
        .join("remotes/example/api.git/hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let script = "#!/bin/sh\n[ \"$1\" = committed ] && kill -9 $PPID\nexit 0\n";
    executable(&hook, script);
    let reports = go(&w, plan_for(&w, &[&r]).confirm());
    assert_eq!(w.remote_tip("api", "main"), two.as_str());
    assert_eq!(reports[0].outcome, Outcome::PushFailed);
    assert_eq!(text(&reports[0]).last(), Some(&MAY_HAVE_ARRIVED));
}

#[test]
fn a_push_to_another_branch_is_unknown_and_named() {
    let w = World::new();
    let r = w.repo("api");
    let two = w.commit(&r, "two");
    rename_remote_main(&w, "api");
    let reports = go(&w, plan_for(&w, &[&r]).confirm());
    assert_eq!(w.remote_tip("api", "heads/main"), two.as_str());
    assert_eq!(reports[0].outcome, Outcome::Unknown);
    let seen = text(&reports[0]);
    let line = format!("{}:refs/heads/heads/main", two.as_str());
    assert!(seen.iter().any(|seen| seen.contains(&line)), "{seen:?}");
    let named = "By git's output, the commits went to heads/main and not to main.";
    assert_eq!(seen[seen.len() - 2..], [named, MAY_HAVE_GONE]);
}

#[test]
fn a_hook_cannot_hide_that_a_push_went_to_another_branch() {
    // What the hook prints, for `printf`. `ID` stands for the commit.
    let prints: [&[u8]; 8] = [
        br" \tID:refs/heads/main\ta..b\n",
        br"=\tID:refs/heads/main\t[up to date]\n",
        br"To /x\n \tID:refs/heads/main\ta..b\nDone\n",
        // No newline before git's own output begins.
        br" \tID:refs/heads/main\ta..b",
        br" \tID:refs/heads/main\t",
        // Carriage returns, and bytes that are not UTF-8.
        br" \tID:refs/heads/main\ta..b\r\n",
        br"\r \tID:refs/heads/main\ta..b\r",
        br"\377\n \tID:refs/heads/main\t\377\n\377",
    ];
    for print in prints {
        let print = std::str::from_utf8(print).unwrap();
        let w = World::new();
        let r = w.repo("api");
        let two = w.commit(&r, "two");
        rename_remote_main(&w, "api");
        let print = print.replace("ID", two.as_str());
        w.hook(&r, "pre-push", &format!("printf '{print}'"));
        let reports = go(&w, plan_for(&w, &[&r]).confirm());
        assert_eq!(w.remote_tip("api", "main"), "", "{print}");
        assert_eq!(w.remote_tip("api", "heads/main"), two.as_str(), "{print}");
        assert_eq!(reports[0].outcome, Outcome::Unknown, "{print}");
        let seen = text(&reports[0]);
        let named = "By git's output, the commits went to heads/main and not to main.";
        assert_eq!(seen[seen.len() - 2..], [named, MAY_HAVE_GONE], "{print}");
    }
}

#[test]
fn no_setting_makes_a_push_send_more() {
    let settings = [
        ("push.default", "matching", true),
        ("push.default", "nothing", true),
        ("push.followTags", "true", true),
        ("push.recurseSubmodules", "only", true),
        ("remote.origin.push", "refs/heads/*:refs/heads/*", true),
        // Git refuses these with its own message, and sends nothing.
        ("remote.origin.mirror", "true", false),
        ("push.gpgSign", "true", false),
        ("push.pushOption", "x", false),
    ];
    for (key, value, sent) in settings {
        let w = World::new();
        let r = w.repo("api");
        let before = remote_refs(&w, "api");
        let two = w.commit(&r, "two");
        w.sh(&r, &["tag", "-a", "v1", "-m", "x"]);
        w.sh(&r, &["branch", "other"]);
        w.sh(&r, &["config", key, value]);
        let plan = plan_for(&w, &[&r]);
        assert!(!plan.is_empty(), "{key} {value}: {:?}", plan.notes());
        let reports = go(&w, plan.confirm());
        let (outcome, refs) = if sent {
            let refs = format!("refs/heads/main {}", two.as_str());
            (Outcome::Pushed(1), refs)
        } else {
            (Outcome::PushFailed, before)
        };
        assert_eq!(reports[0].outcome, outcome, "{key} {value}");
        assert_eq!(remote_refs(&w, "api"), refs, "{key} {value}");
    }
}

#[test]
fn names_are_cleaned_for_the_screen_but_not_for_git() {
    let w = World::new();
    let r = w.repo("api");
    let branch = "-\u{202e}x"; // turns the text after it around
    w.sh(&r, &["update-ref", &format!("refs/heads/{branch}"), "HEAD"]);
    w.sh(
        &r,
        &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
    );
    w.sh(
        &r,
        &[
            "push",
            "-q",
            "-u",
            "origin",
            &format!("HEAD:refs/heads/{branch}"),
        ],
    );
    let two = w.commit(&r, "two");
    let plan = plan_for(&w, &[&r]);
    let heading = &plan.body()[0];
    assert!(heading.contains("   -x -> "), "{heading:?}");
    assert!(!heading.contains('\u{202e}'), "{heading:?}");
    assert_eq!(go(&w, plan.confirm())[0].outcome, Outcome::Pushed(1));
    assert_eq!(w.remote_tip("api", branch), two.as_str());
}

#[test]
fn hooks_from_git_config_run() {
    let w = World::new();
    let version = w.sh(&w.path(), &["version"]);
    let mut numbers = version
        .split([' ', '.'])
        .filter_map(|part| part.parse::<u32>().ok());
    let found = (numbers.next().unwrap(), numbers.next().unwrap());
    if found < HOOKS_IN_CONFIG_SINCE {
        println!("skipped: {version} does not run hooks from a config");
        return;
    }
    let r = w.repo("api");
    w.commit(&r, "two");
    w.sh(&r, &["config", "hook.x.event", "pre-push"]);
    w.sh(&r, &["config", "hook.x.command", "echo from-config"]);
    let reports = go(&w, plan_for(&w, &[&r]).confirm());
    assert_eq!(reports[0].outcome, Outcome::Pushed(1));
    let text = text(&reports[0]);
    assert!(
        text.iter().any(|line| line.starts_with("from-config")),
        "{text:?}"
    );
}

#[test]
fn stopping_marks_the_rest() {
    let w = World::new();
    w.config("");
    let (a, b) = (w.repo("a"), w.repo("b"));
    let mark = w.path().join("mark");
    w.hook(
        &a,
        "pre-push",
        &format!("touch {}; sleep 2", mark.display()),
    );
    // hits requests, sent once the first push is under way.
    for (hits, want) in [
        (2, [Outcome::Unknown, Outcome::NotStarted]),
        (1, [Outcome::Pushed(1), Outcome::NotStarted]),
    ] {
        for r in [&a, &b] {
            w.commit(r, "more");
        }
        w.sh(&a, &["reset", "-q", "--soft", "origin/main"]); // one commit to push each time
        w.commit(&a, "again");
        let _ = std::fs::remove_file(&mark);
        let (stop, seen) = (Stop::default(), mark.clone());
        let stopper = {
            let stop = stop.clone();
            thread::spawn(move || {
                while !seen.exists() {
                    thread::sleep(Duration::from_millis(20));
                }
                (0..hits).for_each(|_| stop.request());
            })
        };
        let mut out = Vec::new();
        let jobs = plan_for(&w, &[&a, &b])
            .confirm()
            .into_iter()
            .map(Job::Push)
            .collect();
        run_batch(&w.git(), &w.source(), jobs, &stop, &mut |e| {
            if let BatchEvent::Finished(r) = e {
                // A stopped push still gets a fresh row.
                let after = r.after.map(|status| status.push.is_ok());
                let started = r.outcome != Outcome::NotStarted;
                assert_eq!(after, started.then_some(true));
                out.push(r.outcome);
            }
        });
        stopper.join().unwrap();
        assert_eq!(out, want);
    }
}

#[test]
fn a_check_that_was_cut_short_is_not_a_change() {
    let w = World::new();
    let r = w.repo("api");
    let before = w.remote_tip("api", "main");
    w.commit(&r, "two");
    let confirmed = plan_for(&w, &[&r]).confirm();
    w.config("");
    let stop = Stop::default();
    stop.now();
    let (outcome, output) = push(&w.git().ending_with(&stop), &w.source(), &confirmed[0]);
    assert_eq!((outcome, output), (Outcome::NotStarted, Vec::new()));
    assert_eq!(w.remote_tip("api", "main"), before);
}
