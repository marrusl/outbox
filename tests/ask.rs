//! The questions in a real terminal: what has to happen before `outbox push`
//! pushes anything, and before the first run saves a config. Every run names a
//! throwaway config.

mod support;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use outbox::config::{Root, Source};
use support::{Term, World, behind, tripwire};

const COLS: u16 = 100;
const ROWS: u16 = 30;
/// Lets the command get from printing the question to waiting for the answer.
const SETTLE: Duration = Duration::from_millis(200);

/// The binary in a terminal, with every repo under `work`.
fn start(w: &World, words: &[&str]) -> Term {
    let c = w.config("roots = [\"{w}/work\"]");
    let args = [words, &["--config", c.to_str().unwrap()]].concat();
    Term::outbox(w, &args, COLS, ROWS, &[])
}

/// The binary in a terminal, with the config that is there already. `option` is
/// what names its path.
fn start_as_configured(w: &World, option: &str, words: &[&str]) -> Term {
    let c = w.path().join("config.toml");
    let args = [&[option, c.to_str().unwrap()], words].concat();
    Term::outbox(w, &args, COLS, ROWS, &[])
}

/// A shell in a terminal that runs `script`, in which `push "$@"` is
/// `outbox push` with every repo under `work`. Only that gets the throwaway home
/// folder; the shell keeps the real one.
fn start_in_shell(w: &World, script: &str) -> Term {
    let c = w.config("roots = [\"{w}/work\"]");
    let own_home = w.env().into_iter().find(|(name, _)| name == "HOME");
    let own_home = own_home.unwrap().1.into_string().unwrap();
    let script = format!("push() {{ HOME=\"$0\" \"$@\"; }}; {script}");
    let command = [
        "/bin/sh",
        "-c",
        &script,
        &own_home,
        env!("CARGO_BIN_EXE_outbox"),
        "push",
        "--config",
        c.to_str().unwrap(),
    ];
    let home = std::env::var("HOME").unwrap();
    Term::program(w, &command, COLS, ROWS, &[("HOME", &home)])
}

/// Whether the remote has the local commit.
fn pushed(w: &World, name: &str) -> bool {
    let repo = w.path().join("work").join(name);
    w.remote_tip(name, "main") == w.sh(&repo, &["rev-parse", "HEAD"])
}

/// Make this repo's fetch hang, once it has left its process id in this file.
fn stick_fetch(w: &World, repo: &Path, mark: &Path) {
    // Git adds the path of the remote, which `sleep` would not accept.
    let stuck = format!("echo $$ >{}; exec sleep 60 #", mark.display());
    w.sh(repo, &["config", "remote.origin.uploadpack", &stuck]);
}

/// Make this repo's fetch leave its process id in the first file returned, and
/// wait until there is a file at the second path. Then it works.
fn hold_fetch(w: &World, repo: &Path) -> (PathBuf, PathBuf) {
    let (mark, go) = (w.path().join("fetching"), w.path().join("fetch"));
    let script = format!(
        "echo $$ >{}; while ! test -e {}; do sleep 0.05; done; git-upload-pack",
        mark.display(),
        go.display()
    );
    w.sh(repo, &["config", "remote.origin.uploadpack", &script]);
    (mark, go)
}

/// Whether a process has left its id in this file.
fn started(pid_file: &Path) -> bool {
    std::fs::read_to_string(pid_file).is_ok_and(|pid| pid.ends_with('\n'))
}

/// Wait until this is so.
fn until(what: &str, so: impl Fn() -> bool) {
    let started = Instant::now();
    while !so() {
        assert!(started.elapsed() < Duration::from_secs(10), "never: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether the process whose id is in this file is gone.
fn gone(pid_file: &Path) -> bool {
    let pid = std::fs::read_to_string(pid_file).unwrap();
    let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap());
    rustix::process::test_kill_process(pid.unwrap()).is_err()
}

#[test]
fn every_way_a_push_can_end() {
    type Setup = fn(&World, &Path);
    // setup, answer (None: no question comes), exit code, pushed, text
    let cases: &[(Setup, Option<&str>, u32, bool, &str)] = &[
        (|_, _| {}, Some("y\n"), 0, true, "api: pushed 1"),
        (|_, _| {}, Some("n\n"), 1, false, "second thing"),
        (|_, _| {}, Some("\x03"), 130, false, "second thing"),
        (
            |w, r| w.hook(r, "pre-push", "echo refused-here; exit 1"),
            Some("y\n"),
            1,
            false,
            "refused-here",
        ),
        (
            |w, r| {
                w.sh(r, &["config", "remote.origin.pushurl", "/other"]);
            },
            None,
            1,
            false,
            "Skipping api: push elsewhere",
        ),
    ];
    for (setup, answer, code, sent, shows) in cases {
        let w = World::new();
        let r = w.repo("api");
        w.commit(&r, "second thing");
        setup(&w, &r);
        let mut t = start(&w, &["push", "API"]);
        if let Some(answer) = answer {
            t.wait_for("Push 1 commit from 1 repo? [y/N] ");
            assert!(t.raw().contains("second thing"));
            thread::sleep(SETTLE);
            t.send(answer);
        }
        assert_eq!(
            (t.exit_code(), pushed(&w, "api")),
            (*code, *sent),
            "{shows}: {}",
            t.raw()
        );
        assert!(t.raw().contains(shows), "{}", t.raw());
    }
}

#[test]
fn only_a_yes_typed_after_the_question_pushes() {
    for (early, answer) in [("y\n", "n\n"), ("y", "\n"), ("", "\n"), ("", "x\n")] {
        let w = World::new();
        let r = w.repo("api");
        w.commit(&r, "two");
        // Time to type early.
        let slow = "sleep 1; git-upload-pack";
        w.sh(&r, &["config", "remote.origin.uploadpack", slow]);
        let mut t = start(&w, &["push", "api"]);
        t.send(early);
        t.wait_for("[y/N] ");
        thread::sleep(SETTLE);
        t.send(answer);
        assert_eq!(t.exit_code(), 1, "{early:?} {answer:?}");
        assert!(!pushed(&w, "api"));
    }
}

#[test]
fn the_question_shows_subjects_in_utf_8_whatever_git_is_set_to() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "caf\u{e9}");
    w.sh(&r, &["config", "i18n.logOutputEncoding", "ISO-8859-1"]);
    let mut t = start(&w, &["push"]);
    t.wait_for("[y/N]");
    assert!(t.raw().contains(" caf\u{e9}"), "{}", t.raw());
    thread::sleep(SETTLE);
    t.send("n\n");
    assert_eq!(t.exit_code(), 1);
}

#[test]
fn an_unknown_name_stops_everything() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let mut t = start(&w, &["push", "api", "webiste"]);
    assert_eq!(t.exit_code(), 2);
    assert!(!t.raw().contains("[y/N]") && !pushed(&w, "api"));
}

#[test]
fn a_wrong_name_contacts_no_remote() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    w.repo("one/website");
    w.repo("two/website");
    let contacts = tripwire(&w, &r);
    for (name, says) in [
        ("apj", "no repo named \"apj\". Did you mean api?"),
        ("website", "\"website\" matches one/website, two/website"),
    ] {
        for command in ["push", "pull"] {
            let mut t = start(&w, &[command, "api", name]);
            assert_eq!(t.exit_code(), 2);
            assert_eq!(t.raw(), format!("outbox: {says}\r\n"));
        }
    }
    assert_eq!(contacts(), 0);
    start(&w, &["pull", "api"]).exit_code();
    assert_ne!(contacts(), 0);
}

#[test]
fn odd_answers_are_not_a_yes() {
    const END_OF_INPUT: u8 = 4;
    let long = [b"y".repeat(900), b"\n".to_vec()].concat();
    let answers: [&[u8]; 6] = [
        &[END_OF_INPUT],
        // Ends the input without a newline.
        &[b'y', END_OF_INPUT, END_OF_INPUT],
        b"y\xff\n",
        b"\xff\xfe\n",
        b"y y\n",
        &long,
    ];
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    for answer in answers {
        let mut t = start(&w, &["push"]);
        t.wait_for("[y/N] ");
        thread::sleep(SETTLE);
        t.send_bytes(answer);
        assert_eq!(t.exit_code(), 1, "{answer:?}: {}", t.raw());
        assert!(t.raw().contains("\nNothing was pushed."), "{}", t.raw());
        assert!(!pushed(&w, "api"), "{answer:?}");
    }
}

#[test]
fn a_terminal_that_sends_each_key_at_once_still_needs_enter() {
    for (answer, code) in [("yn\r", 1), ("\x03", 1), ("y\r", 0)] {
        let w = World::new();
        let r = w.repo("api");
        w.commit(&r, "two");
        let mut t = start_in_shell(&w, "stty raw -echo; push \"$@\"");
        t.wait_for("[y/N] ");
        thread::sleep(SETTLE);
        for key in answer.chars() {
            assert!(!pushed(&w, "api"), "{answer:?}");
            t.send(&key.to_string());
            thread::sleep(SETTLE);
        }
        assert_eq!(t.exit_code(), code, "{answer:?}: {}", t.raw());
        assert_eq!(pushed(&w, "api"), code == 0, "{answer:?}");
    }
}

#[test]
fn an_interrupt_ends_the_question_on_dev_tty() {
    // On macOS waiting for input with `poll` does not work on this name.
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    // The shell is interrupted too, and would hide the exit code.
    let script = "trap : INT; push \"$@\" </dev/tty; echo \"code $?\"";
    let mut t = start_in_shell(&w, script);
    t.wait_for("[y/N] ");
    thread::sleep(SETTLE);
    t.send("\x03");
    t.wait_for("code 130");
    assert!(!pushed(&w, "api"));
}

#[test]
fn both_ends_have_to_be_a_terminal() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    for script in ["push \"$@\" | cat", "echo y | push \"$@\""] {
        let mut t = start_in_shell(&w, script);
        t.exit_code();
        assert!(t.raw().contains("needs a terminal"), "{}", t.raw());
        assert!(!t.raw().contains("two") && !pushed(&w, "api"));
    }
}

#[test]
fn each_push_is_reported_and_then_the_total() {
    let w = World::new();
    for (name, commits) in [("api", 1), ("notes", 2), ("website", 40), ("zebra", 0)] {
        let r = w.repo(name);
        for n in 1..=commits {
            w.commit(&r, &format!("{name} {n}"));
        }
        if name == "notes" {
            w.hook(&r, "pre-push", "echo \"tests failed\"; exit 1");
        }
        if name == "website" {
            // The push still works, and the plan is made from what is known.
            w.sh(&r, &["config", "remote.origin.uploadpack", "false"]);
        }
    }
    // Repeats count once, and the order is the one that was asked for.
    let mut t = start(&w, &["push", "website", "api", "API", "notes", "zebra"]);
    let question = "Push 43 commits from 3 repos? [y/N] ";
    t.wait_for(question);
    let plan = t.raw();
    // More lines than the screen has, so only its end is sure to be seen.
    assert!(plan.lines().count() > ROWS.into() && plan.ends_with(question));
    let at = |text: &str| plan.find(text).unwrap();
    assert!(at("website 1") < at("api 1") && at("api 1") < at("notes 1"));
    thread::sleep(SETTLE);
    t.send("YES\n");
    assert_eq!(t.exit_code(), 1);
    let printed = t.raw().replace('\r', "");
    let reports = &printed[printed.find(question).unwrap() + question.len()..];
    let mut lines = reports.lines();
    assert_eq!(lines.next(), Some("YES")); // the echo
    let mut heads: Vec<_> = lines.filter(|line| !line.starts_with("  ")).collect();
    assert_eq!(heads.pop(), Some("2 pushed, 1 failed."), "{reports}");
    let want = ["website: pushed 40", "api: pushed 1", "notes: push failed"];
    assert_eq!(heads, want, "{reports}");
    assert!(reports.contains("\n  tests failed\n"), "{reports}");
}

#[test]
fn every_repo_that_could_not_be_fetched_is_named() {
    let w = World::new();
    for name in ["api", "broken", "notes", "website"] {
        let r = w.repo(name);
        w.commit(&r, "two");
        w.sh(&r, &["remote", "set-url", "origin", "/gone"]);
        match name {
            "broken" => std::fs::write(r.join(".git/HEAD"), "nonsense").unwrap(),
            "notes" => {
                w.sh(&r, &["checkout", "-q", "--detach"]);
            }
            _ => {}
        }
    }
    let mut t = start(&w, &["push"]);
    t.wait_for("[y/N] ");
    let plan = t.raw().replace('\r', "");
    let unfetched = |name| {
        format!(
            "Could not fetch {name}, so this list may be out of date: \
             fatal: '/gone' does not appear to be a git repository"
        )
    };
    let remarks: Vec<_> = plan.lines().skip(4).collect();
    assert_eq!(remarks.len(), 7, "{plan}");
    assert_eq!(remarks[0], unfetched("api"));
    assert!(remarks[1].starts_with("Could not read broken: fatal: "));
    assert_eq!(remarks[2], unfetched("notes"));
    assert_eq!(remarks[3], unfetched("website"));
    assert_eq!(remarks[4], "Skipping broken: read failed");
    assert_eq!(remarks[5], "Skipping notes: detached");
    thread::sleep(SETTLE);
    t.send("n\n");
    assert_eq!(t.exit_code(), 1);
}

#[test]
fn nothing_to_push_asks_nothing() {
    let w = World::new();
    w.repo("api");
    let mut t = start(&w, &["push"]);
    assert_eq!(t.exit_code(), 0);
    assert_eq!(t.raw(), "Nothing to push.\r\n");
}

#[test]
fn an_interrupt_ends_the_fetch_before_the_question() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let mark = w.path().join("fetching");
    stick_fetch(&w, &r, &mark);
    let mut t = start(&w, &["push"]);
    until("the fetch starts", || started(&mark));
    t.send("\x03");
    assert_eq!(t.exit_code(), 130);
    assert!(!t.raw().contains("[y/N]"));
    until("the fetch is over", || gone(&mark));
}

/// A repo for each name, with one commit to push.
fn each_with_a_commit(w: &World, names: &[&str]) -> Vec<PathBuf> {
    let repos: Vec<_> = names.iter().map(|name| w.repo(name)).collect();
    for repo in &repos {
        w.commit(repo, "two");
    }
    repos
}

/// What a push says about a repo that got a rule after the yes.
const RULED: &str = "The config says push = false for this repo, so it is only pulled.";
/// A config with a mistake, and what is said about it after the path.
const BROKEN: (&str, &str) = ("rots = []", " line 1: unknown field `rots`");

#[test]
fn a_config_saved_during_the_fetch_counts_for_the_question() {
    let everything = "roots = [\"{w}/work\"]";
    let ruled = |w: &World| w.never_push("api");
    let free = |w: &World| drop(w.config(everything));
    // config before, config after, question, text, whether api is pushed
    type Save<'a> = &'a dyn Fn(&World);
    let cases: [(Save, Save, &str, &str, bool); 2] = [
        (
            &free,
            &ruled,
            "Push 1 commit from 1 repo?",
            "Skipping api: pull only",
            false,
        ),
        (
            &ruled,
            &free,
            "Push 2 commits from 2 repos?",
            "example/api",
            true,
        ),
    ];
    for (before, after, question, shows, api) in cases {
        let w = World::new();
        let repos = each_with_a_commit(&w, &["api", "website"]);
        let (mark, go) = hold_fetch(&w, &repos[0]);
        before(&w);
        let mut t = start_as_configured(&w, "--config", &["push"]);
        until("the fetch starts", || started(&mark));
        after(&w);
        std::fs::write(go, "").unwrap();
        t.wait_for("[y/N] ");
        assert!(t.raw().contains(question), "{}", t.raw());
        assert!(t.raw().contains(shows), "{}", t.raw());
        thread::sleep(SETTLE);
        t.send("y\n");
        assert_eq!(t.exit_code(), u32::from(!api), "{}", t.raw());
        assert_eq!((pushed(&w, "api"), pushed(&w, "website")), (api, true));
    }
}

#[test]
fn a_config_broken_during_the_fetch_ends_the_push() {
    let w = World::new();
    let repos = each_with_a_commit(&w, &["api", "website"]);
    let (mark, go) = hold_fetch(&w, &repos[0]);
    let mut t = start(&w, &["push"]);
    until("the fetch starts", || started(&mark));
    let path = w.config(BROKEN.0);
    std::fs::write(go, "").unwrap();
    assert_eq!(t.exit_code(), 2, "{}", t.raw());
    let during = t.raw();
    let says = format!("outbox: {}{}", path.display(), BROKEN.1);
    assert!(during.starts_with(&says), "{during}");
    assert!(!pushed(&w, "api") && !pushed(&w, "website"));
    // The same as with a config that was broken from the start.
    let mut t = start_as_configured(&w, "--config", &["push"]);
    assert_eq!((t.exit_code(), t.raw()), (2, during));
}

#[test]
fn a_config_saved_at_the_question_counts_for_each_push() {
    // The option that names the file, the change, and what comes of it.
    type Save = fn(&World);
    let cases: [(&str, Save, bool, &str, &str); 3] = [
        (
            "--config",
            |w| w.never_push("api"),
            true,
            "1 pushed, 1 skipped.",
            RULED,
        ),
        (
            "--first-run",
            |w| w.never_push("api"),
            true,
            "1 pushed, 1 skipped.",
            RULED,
        ),
        (
            "--config",
            |w| drop(w.config(BROKEN.0)),
            false,
            "2 skipped.",
            BROKEN.1,
        ),
    ];
    for (option, save, website, total, why) in cases {
        let w = World::new();
        each_with_a_commit(&w, &["api", "website"]);
        w.config("roots = [\"{w}/work\"]");
        let mut t = start_as_configured(&w, option, &["push"]);
        t.wait_for("Push 2 commits from 2 repos? [y/N] ");
        save(&w);
        thread::sleep(SETTLE);
        t.send("y\n");
        assert_eq!(t.exit_code(), 1, "{}", t.raw());
        assert_eq!((pushed(&w, "api"), pushed(&w, "website")), (false, website));
        let raw = t.raw();
        assert!(
            raw.contains("api: skipped\r\n") && raw.contains(why),
            "{raw}"
        );
        assert!(raw.ends_with(&format!("{total}\r\n")), "{raw}");
    }
}

#[test]
fn a_rule_removed_at_the_question_adds_no_push() {
    let w = World::new();
    each_with_a_commit(&w, &["api", "website"]);
    w.never_push("api");
    let mut t = start_as_configured(&w, "--config", &["push"]);
    t.wait_for("Push 1 commit from 1 repo? [y/N] ");
    w.config("roots = [\"{w}/work\"]");
    thread::sleep(SETTLE);
    t.send("y\n");
    assert_eq!(t.exit_code(), 1); // api was skipped
    assert!(!pushed(&w, "api") && pushed(&w, "website"));
}

#[test]
fn a_config_saved_while_an_earlier_push_runs_counts_for_the_next() {
    type Save = fn(&World);
    let cases: [(Save, bool, &str, &str); 2] = [
        (
            |w| w.never_push("notes"),
            true,
            "2 pushed, 1 skipped.",
            RULED,
        ),
        (
            |w| drop(w.config(BROKEN.0)),
            false,
            "1 pushed, 2 skipped.",
            BROKEN.1,
        ),
    ];
    for (save, website, total, why) in cases {
        let w = World::new();
        let repos = each_with_a_commit(&w, &["api", "notes", "website"]);
        let (mark, go) = (w.path().join("pushing"), w.path().join("go"));
        let wait = format!(
            "echo $$ >{}; while ! test -e {}; do sleep 0.05; done",
            mark.display(),
            go.display()
        );
        w.hook(&repos[0], "pre-push", &wait);
        let mut t = start(&w, &["push"]);
        t.wait_for("[y/N] ");
        thread::sleep(SETTLE);
        t.send("y\n");
        until("the push starts", || started(&mark));
        save(&w);
        std::fs::write(go, "").unwrap();
        assert_eq!(t.exit_code(), 1, "{}", t.raw());
        let done = ["api", "notes", "website"].map(|name| pushed(&w, name));
        assert_eq!(done, [true, false, website]);
        let raw = t.raw();
        assert!(
            raw.contains("notes: skipped\r\n") && raw.contains(why),
            "{raw}"
        );
        assert!(raw.ends_with(&format!("{total}\r\n")), "{raw}");
    }
}

#[test]
fn a_pull_goes_on_with_a_config_that_broke_meanwhile() {
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    let (mark, go) = hold_fetch(&w, &r);
    let mut t = start(&w, &["pull"]);
    until("the fetch starts", || started(&mark));
    w.config(BROKEN.0);
    std::fs::write(go, "").unwrap();
    assert_eq!(t.exit_code(), 0, "{}", t.raw());
    assert!(t.raw().starts_with("api: pulled 1\r\n"), "{}", t.raw());
}

/// Two repos whose first push waits in a hook that leaves its process id in the
/// file returned, for this many seconds. The person has said yes.
fn mid_push(w: &World, seconds: u32) -> (Term, PathBuf) {
    mid_push_with(w, &format!("exec sleep {seconds}"))
}

/// `mid_push`, with another way to wait.
fn mid_push_with(w: &World, wait: &str) -> (Term, PathBuf) {
    let r = w.repo("api");
    w.commit(&r, "two");
    w.commit(&w.repo("website"), "two");
    let mark = w.path().join("pushing");
    let wait = format!("echo $$ >{}; {wait}", mark.display());
    w.hook(&r, "pre-push", &wait);
    let mut t = start(w, &["push"]);
    t.wait_for("[y/N] ");
    thread::sleep(SETTLE);
    t.send("y\n");
    until("the push starts", || started(&mark));
    (t, mark)
}

#[test]
fn one_interrupt_finishes_the_push_under_way() {
    let w = World::new();
    let (mut t, _) = mid_push(&w, 2);
    t.send("\x03");
    assert_eq!(t.exit_code(), 130);
    assert!(pushed(&w, "api") && !pushed(&w, "website"));
    assert!(t.raw().contains("website: not started"), "{}", t.raw());
    assert!(
        t.raw().ends_with("1 pushed, 1 not started.\r\n"),
        "{}",
        t.raw()
    );
}

#[test]
fn two_interrupts_end_the_push_under_way() {
    let w = World::new();
    let (mut t, mark) = mid_push(&w, 60);
    t.send("\x03");
    thread::sleep(SETTLE);
    t.send("\x03");
    assert_eq!(t.exit_code(), 130);
    assert!(
        t.raw().ends_with("1 unknown, 1 not started.\r\n"),
        "{}",
        t.raw()
    );
    until("the push is over", || gone(&mark));
    assert!(!pushed(&w, "api") && !pushed(&w, "website"));
}

#[test]
fn more_interrupts_do_not_leave_git_behind() {
    let w = World::new();
    // Ends only when it is killed, 2 seconds after the second interrupt.
    let (mut t, mark) = mid_push_with(&w, "trap '' TERM; exec sleep 60");
    for _ in 0..5 {
        t.send("\x03");
        thread::sleep(SETTLE);
    }
    assert_eq!(t.exit_code(), 130);
    assert!(gone(&mark));
    let end = "1 unknown, 1 not started.\r\n";
    assert!(t.raw().ends_with(end), "{}", t.raw());
}

#[test]
fn a_closed_terminal_pushes_nothing_more() {
    // While it fetches.
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let mark = w.path().join("fetching");
    stick_fetch(&w, &r, &mark);
    let mut t = start(&w, &["push"]);
    until("the fetch starts", || started(&mark));
    t.hang_up();
    assert_ne!(t.exit_code(), 0);
    until("the fetch is over", || gone(&mark));
    assert!(!pushed(&w, "api"));

    // While it asks, with an answer that was typed but not sent.
    w.sh(&r, &["config", "--unset", "remote.origin.uploadpack"]);
    let mut t = start(&w, &["push"]);
    t.wait_for("[y/N] ");
    thread::sleep(SETTLE);
    t.send("y");
    t.hang_up();
    assert_ne!(t.exit_code(), 0);
    assert!(!pushed(&w, "api"));

    // While it pushes.
    let w = World::new();
    let (mut t, mark) = mid_push(&w, 60);
    t.hang_up();
    assert_ne!(t.exit_code(), 0);
    until("the push is over", || gone(&mark));
    assert!(!pushed(&w, "api") && !pushed(&w, "website"));
}

#[test]
fn the_first_run_saves_and_ctrl_c_does_not() {
    let w = World::new();
    w.repo("api");
    let config = w.path().join(".config/outbox/config.toml");
    // The home folder here is the one that holds `work`.
    let home = w.path();
    let home = [("HOME", home.to_str().unwrap())];
    let start = || {
        Term::outbox(
            &w,
            &["--first-run", config.to_str().unwrap()],
            COLS,
            ROWS,
            &home,
        )
    };
    // Ctrl+C at each question.
    for typed in ["", "~/work\n"] {
        let mut t = start();
        t.wait_for("Folders: ");
        t.send(typed);
        if !typed.is_empty() {
            t.wait_for("[Y/n] ");
        }
        t.send("\x03");
        let end = t.end();
        // Killed by SIGINT, which a shell reports as 130.
        assert!(
            end.signal().is_some_and(|s| s.starts_with("Interrupt")),
            "{end}"
        );
        assert!(!w.path().join(".config").exists());
    }
    let mut t = start();
    t.wait_for("Folders: ");
    t.send("~/work\n");
    t.wait_for("Save to ~/.config/outbox/config.toml? [Y/n] ");
    thread::sleep(SETTLE);
    t.send("\n");
    t.wait_screen("Everything is pushed");
    t.send("q");
    assert_eq!(t.exit_code(), 0);
    let source = Source {
        path: config,
        home: w.path(),
    };
    assert_eq!(
        source.load().unwrap().roots,
        [Root {
            path: w.path().join("work"),
            depth: 3
        }]
    );
}

#[test]
fn a_first_run_that_saves_nothing_fails() {
    let w = World::new();
    w.repo("api");
    // Leads nowhere, so there is no config, but nothing may be saved over it.
    std::os::unix::fs::symlink("nowhere", w.path().join("link.toml")).unwrap();
    let home = w.path();
    let home = [("HOME", home.to_str().unwrap())];
    for (config, answer, says) in [
        ("config.toml", "n\n", "Nothing was saved.\r\n"),
        ("link.toml", "y\n", "outbox: cannot save ~/link.toml: "),
    ] {
        let config = w.path().join(config);
        let args = ["--first-run", config.to_str().unwrap()];
        let mut t = Term::outbox(&w, &args, COLS, ROWS, &home);
        t.wait_for("Folders: ");
        t.send("~/work\n");
        t.wait_for("[Y/n] ");
        thread::sleep(SETTLE);
        t.send(answer);
        assert_eq!(t.exit_code(), 1);
        assert!(t.raw().contains(says), "{}", t.raw());
        assert!(!config.exists());
    }
}

#[test]
fn an_enter_typed_before_the_save_question_saves_nothing() {
    // The second mode gives a program all that was typed at once, so an early
    // Enter could also wait in a buffer of its own.
    for mode in ["icanon", "-icanon min 1 time 0"] {
        let w = World::new();
        w.repo("api");
        let config = w.path().join(".config/outbox/config.toml");
        // Only the program gets the throwaway home folder, not the shell.
        let script = format!("stty {mode}; HOME=\"$1\" \"$0\" --first-run \"$2\"");
        let command = [
            "/bin/sh",
            "-c",
            &script,
            env!("CARGO_BIN_EXE_outbox"),
            w.path().to_str().unwrap(),
            config.to_str().unwrap(),
        ]
        .map(str::to_owned);
        let command = command.each_ref().map(String::as_str);
        let home = std::env::var("HOME").unwrap();
        let mut t = Term::program(&w, &command, COLS, ROWS, &[("HOME", &home)]);
        t.wait_for("Folders: ");
        t.send("~/work\n\n");
        let question = "Save to ~/.config/outbox/config.toml? [Y/n] ";
        t.wait_for(question);
        thread::sleep(SETTLE);
        // The terminal showed both Enters before the program printed anything,
        // so the second one was there before the question. Outside line mode
        // Linux shows an Enter as `^J`.
        let raw = t.raw();
        let enter = ["\r\n", "^J"]
            .into_iter()
            .find(|enter| raw.contains(&format!("Folders: ~/work{enter}{enter}\r\nFound 1 repo:")));
        let enter = enter.unwrap_or_else(|| panic!("{mode}: {raw}"));
        assert!(raw.ends_with(question), "{mode}: {raw}");
        assert!(!w.path().join(".config").exists(), "{mode}");
        t.send("\n");
        t.wait_screen("Everything is pushed");
        t.send("q");
        assert_eq!(t.exit_code(), 0, "{mode}");
        let saved = format!("{question}{enter}");
        assert!(t.raw().contains(&saved), "{mode}: {}", t.raw());
        assert!(config.exists(), "{mode}");
    }
}
