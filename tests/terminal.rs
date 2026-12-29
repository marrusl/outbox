//! The full screen view in a real terminal: it opens, follows keys, signals and
//! the config, and always gives the terminal back with no git left running.
//! Every run names a throwaway config.

mod support;

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use outbox::config::Source;
use outbox::tui::app::Effect;
use outbox::tui::worker::Worker;
use outbox::tui::{self, Display};
use rustix::process::Signal;
use support::{Term, World, behind};

const COLS: u16 = 100;
const ROWS: u16 = 30;
/// Every repo under `work`.
const CONFIG: &str = "roots = [\"{w}/work\"]";
/// Longer than several rounds of the view's loop.
const SEVERAL_ROUNDS: Duration = Duration::from_millis(400);
/// Tells a test run by `start_child` where its world is.
const CHILD: &str = "OUTBOX_TEST_CHILD";

/// The view on every repo under `work`.
fn open(w: &World, env: &[(&str, &str)]) -> Term {
    let c = w.config(CONFIG);
    Term::outbox(w, &["--config", c.to_str().unwrap()], COLS, ROWS, env)
}

/// Run one test of this file in a terminal, as a program of its own, in a shell
/// that then says how it ended and whether the terminal's modes are as before.
fn start_child(w: &World, test: &str) -> Term {
    let this = std::env::current_exe().unwrap();
    let words = [this.to_str().unwrap(), "--exact", test, "--nocapture"];
    let world = w.path();
    start_in_shell(w, &words, "", &[(CHILD, world.to_str().unwrap())])
}

/// Run this command in a shell that then says how it ended and whether the
/// terminal's modes are as before. Only the command gets the throwaway home.
fn start_in_shell(w: &World, words: &[&str], redirect: &str, env: &[(&str, &str)]) -> Term {
    let own_home = w.env().into_iter().find(|(name, _)| name == "HOME");
    let own_home = own_home.unwrap().1.into_string().unwrap();
    // Without `pendin`: macOS sets it itself when a terminal leaves raw mode, and
    // clears it at the next read.
    let script = format!(
        "modes() {{ stty -a | sed 's/-*pendin//' | tr -s ' \\n' ' '; }}
         trap : INT; before=$(modes); HOME=\"$0\" \"$@\" {redirect}; code=$?
         test \"$before\" = \"$(modes)\" && echo \"code $code, same modes\""
    );
    let command = [&["/bin/sh", "-c", &script, &own_home], words].concat();
    let home = std::env::var("HOME").unwrap();
    let env = [&[("HOME", home.as_str())], env].concat();
    Term::program(w, &command, COLS, ROWS, &env)
}

fn wait_until(so: impl Fn() -> bool) {
    let started = Instant::now();
    while !so() {
        assert!(started.elapsed() < Duration::from_secs(10), "never so");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Make this repo's fetch run a command that does not end, once it has left its
/// process id in the file returned.
fn stick_fetch(w: &World, repo: &Path, first: &str) -> PathBuf {
    let mark = w.path().join("pid");
    // Git adds the path of the remote, which `sleep` would not accept.
    let stuck = format!("{first} echo $$ >{}; exec sleep 60 #", mark.display());
    w.sh(repo, &["config", "remote.origin.uploadpack", &stuck]);
    mark
}

/// Whether a process has left its id in this file.
fn started(pid_file: &Path) -> bool {
    std::fs::read_to_string(pid_file).is_ok_and(|pid| pid.ends_with('\n'))
}

/// Whether the process whose id is in this file is gone.
fn gone(pid_file: &Path) -> bool {
    let pid = std::fs::read_to_string(pid_file).unwrap();
    let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap());
    rustix::process::test_kill_process(pid.unwrap()).is_err()
}

/// Panic unless the terminal is as a shell expects it.
fn assert_restored(t: &Term) {
    let screen = t.screen();
    assert!(
        !screen.alternate_screen() && !screen.hide_cursor() && !screen.bracketed_paste(),
        "{:?}",
        t.raw()
    );
    assert_eq!(
        screen.mouse_protocol_mode(),
        vt100::MouseProtocolMode::None,
        "{:?}",
        t.raw()
    );
}

#[test]
fn opens_fetches_and_restores_the_terminal() {
    let w = World::new();
    behind(&w, "api", "theirs");
    let mut t = open(&w, &[]);
    t.wait_screen("To pull (1)");
    assert!(t.screen().alternate_screen() && t.screen().hide_cursor());
    t.send("q");
    assert_eq!(t.exit_code(), 0);
    assert_restored(&t);
}

#[test]
fn esc_alone_quits_and_an_arrow_key_does_not() {
    let w = World::new();
    w.repo("api");
    w.repo("website");
    let mut t = open(&w, &[]);
    t.wait_screen("Everything is pushed");
    // Both begin with the byte that Esc sends.
    for (arrow, highlighted) in [("\x1b[B", "> website"), ("\x1b[A", "> api")] {
        t.send(arrow);
        t.wait_screen(highlighted);
    }
    t.send("\x1b");
    assert_eq!(t.exit_code(), 0);
    assert_restored(&t);
}

#[test]
fn a_bad_config_never_opens_the_screen() {
    let w = World::new();
    let c = w.config("rots = []");
    let mut t = Term::outbox(&w, &["--config", c.to_str().unwrap()], COLS, ROWS, &[]);
    assert_eq!(t.exit_code(), 2);
    assert!(t.raw().contains("line 1") && !t.raw().contains('\x1b'));
}

#[test]
fn closing_the_window_or_quitting_leaves_no_git_behind() {
    // A stalled fetch, and a local read that stalls before the table can appear.
    for setting in ["remote.origin.uploadpack", "core.fsmonitor"] {
        let hang_up = |t: &mut Term| t.hang_up();
        let quit = |t: &mut Term| t.send("q");
        for (close, code) in [(hang_up as fn(&mut Term), 130), (quit, 0)] {
            let w = World::new();
            let r = w.repo("api");
            let pid = w.path().join("pid");
            let stall = format!("echo $$ > {}; sleep 60", pid.display());
            w.hook(&r, "stall", &stall);
            let stall = r.join(".git/hooks/stall");
            w.sh(&r, &["config", setting, stall.to_str().unwrap()]);
            let mut t = open(&w, &[]);
            wait_until(|| started(&pid));
            close(&mut t);
            assert_eq!(t.exit_code(), code);
            wait_until(|| gone(&pid));
        }
    }
}

#[test]
fn the_shell_gets_its_terminal_back() {
    let w = World::new();
    w.repo("api");
    let c = w.config(CONFIG);
    let words = [
        env!("CARGO_BIN_EXE_outbox"),
        "--config",
        c.to_str().unwrap(),
    ];
    for (key, code) in [("q", 0), ("\x03", 130)] {
        let mut t = start_in_shell(&w, &words, "", &[]);
        t.wait_screen("Everything is pushed");
        t.send(key);
        t.exit_code();
        assert_restored(&t);
        // The whole of the normal screen, so nothing is left on it.
        let shown = t.screen().contents();
        assert_eq!(shown.trim_end(), format!("code {code}, same modes"));
    }
}

#[test]
fn both_ends_have_to_be_a_terminal() {
    let w = World::new();
    w.repo("api");
    let c = w.config(CONFIG);
    let words = [
        env!("CARGO_BIN_EXE_outbox"),
        "--config",
        c.to_str().unwrap(),
    ];
    let file = w.path().join("out");
    for redirect in ["</dev/null".to_owned(), format!(">{}", file.display())] {
        let mut t = start_in_shell(&w, &words, &redirect, &[]);
        t.exit_code();
        let raw = t.raw();
        assert!(raw.contains("try \"outbox status\""), "{raw}");
        assert!(raw.contains("code 2, same modes"), "{raw}");
        assert!(!raw.contains('\x1b'), "{raw:?}");
    }
    assert_eq!(std::fs::read(&file).unwrap(), b"");
}

#[test]
fn a_key_typed_before_the_view_opens_is_kept() {
    let w = World::new();
    w.repo("api");
    let mut t = open(&w, &[]);
    t.send("q");
    assert_eq!(t.exit_code(), 0);
    assert_restored(&t);
}

#[test]
fn signals_from_outside_end_the_view() {
    let w = World::new();
    w.repo("api");
    for signal in [Signal::INT, Signal::TERM, Signal::HUP] {
        let mut t = open(&w, &[]);
        t.wait_screen("Everything is pushed");
        // More than one, because a repeated signal can end the program at once.
        for _ in 0..10 {
            t.signal(signal);
            thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(t.exit_code(), 130);
        assert_restored(&t);
    }
}

#[test]
fn a_signal_at_any_moment_of_opening_leaves_the_terminal_usable() {
    let w = World::new();
    w.repo("api");
    for wait in (0..100).step_by(5) {
        let mut t = open(&w, &[]);
        thread::sleep(Duration::from_millis(wait));
        t.signal(Signal::TERM);
        t.signal(Signal::TERM);
        // By the signal itself if nothing listened for it yet.
        t.end();
        assert_restored(&t);
    }
}

#[test]
fn signals_do_not_leave_a_git_that_ends_slowly() {
    let w = World::new();
    let r = w.repo("api");
    // Ends only when it is killed, 2 seconds later.
    let mark = stick_fetch(&w, &r, "trap '' TERM;");
    let mut t = open(&w, &[]);
    wait_until(|| started(&mark));
    for _ in 0..20 {
        t.signal(Signal::TERM);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(t.exit_code(), 130);
    assert!(gone(&mark));
    assert_restored(&t);
}

#[test]
fn a_signal_after_q_while_git_ends_still_counts() {
    for signal in [Signal::INT, Signal::TERM, Signal::HUP] {
        let w = World::new();
        let r = w.repo("api");
        // Ends only when it is killed, 2 seconds later.
        let mark = stick_fetch(&w, &r, "trap '' TERM;");
        let mut t = open(&w, &[]);
        wait_until(|| started(&mark));
        wait_until(|| t.screen().alternate_screen());
        t.send("q");
        wait_until(|| !t.screen().alternate_screen());
        assert!(!gone(&mark));
        t.signal(signal);
        assert_eq!(t.exit_code(), 130, "{signal:?}");
        assert!(gone(&mark));
        assert_restored(&t);
    }
}

#[test]
fn quitting_does_not_wait_for_the_folder_search() {
    let w = World::new();
    for n in 0..300 {
        std::fs::create_dir_all(w.path().join(format!("work/{n}"))).unwrap();
    }
    // The same folders thousands of times, which takes minutes.
    let roots = "\"{w}/work\",\n".repeat(20_000);
    let c = w.config(&format!("roots = [\n{roots}]"));
    let args = ["--config", c.to_str().unwrap()];
    let mut t = Term::outbox(&w, &args, COLS, ROWS, &[]);
    t.wait_screen("Looking for repos.");
    t.send("q");
    assert_eq!(t.exit_code(), 0);
    assert_restored(&t);
}

#[test]
fn a_new_size_redraws_and_keeps_the_highlight_in_view() {
    let w = World::new();
    let r = w.repo("api");
    for n in 1..=40 {
        w.commit(&r, &format!("change {n:02}"));
    }
    let mut t = open(&w, &[]);
    t.wait_screen("change 40");
    // To the oldest commit, at the end of the list.
    t.send("\rG");
    t.wait_screen("of 40");
    t.wait_screen("change 01");
    t.resize(100, 24);
    t.wait_screen("change 01");
    t.resize(79, 24);
    t.wait_screen("Window too small: need 80 by 24.");
    assert!(!t.screen().contents().contains("change"));
    t.resize(80, 24);
    t.wait_screen("change 01");
    // One pane now.
    assert!(!t.screen().contents().contains("Repo "));
    t.resize(120, 40);
    t.wait_screen("Repo ");
    t.wait_screen("change 01");
    // Twice: back to the table, then out.
    t.send("qq");
    assert_eq!(t.exit_code(), 0);
}

#[test]
fn an_idle_view_writes_nothing() {
    let w = World::new();
    w.repo("api");
    let mut t = open(&w, &[]);
    t.wait_screen("Everything is pushed");
    let before = t.raw().len();
    thread::sleep(SEVERAL_ROUNDS);
    assert_eq!(t.raw().len(), before);
    t.send("q");
    assert_eq!(t.exit_code(), 0);
}

#[test]
fn refreshing_follows_the_config() {
    let w = World::new();
    w.repo("api");
    std::fs::create_dir(w.path().join("empty")).unwrap();
    w.config("roots = [{ path = \"{w}/empty\", depth = 1 }]");
    let c = w.path().join("config.toml");
    let home = w.path();
    // So that the paths are under the home folder.
    let home = [("HOME", home.to_str().unwrap())];
    let args = ["--config", c.to_str().unwrap()];
    let mut t = Term::outbox(&w, &args, COLS, ROWS, &home);
    let nothing = |place| {
        format!("No repos found under ~/{place} deep. Check roots and depth in ~/config.toml")
    };
    t.wait_screen(&nothing("empty, 1 level"));
    w.config("roots = [{ path = \"{w}/empty\", depth = 2 }]");
    t.send("r");
    t.wait_screen(&nothing("empty, 2 levels"));
    w.config(CONFIG);
    t.send("r");
    t.wait_screen("Everything is pushed");
    // An unreadable config keeps the table, and `r` works again afterwards.
    w.config("rots = []");
    t.send("r");
    t.wait_screen("line 1: ");
    t.wait_screen("api");
    std::fs::remove_file(&c).unwrap();
    t.send("r");
    t.wait_screen("no config at ");
    w.config(CONFIG);
    t.send("r");
    t.wait_screen("Everything is pushed");
    t.send("q");
    assert_eq!(t.exit_code(), 0);
}

#[test]
fn without_a_browser_the_address_is_shown() {
    let w = World::new();
    let r = w.repo("api");
    // Never contacted, because git may only use local addresses here.
    let address = "https://github.com/example/api";
    w.sh(&r, &["remote", "set-url", "origin", address]);
    // No graphical session on macOS, and none on Linux.
    let env = [
        ("SSH_CONNECTION", "x"),
        ("DISPLAY", ""),
        ("WAYLAND_DISPLAY", ""),
    ];
    let mut t = open(&w, &env);
    t.wait_screen("fetch failed");
    t.send("o");
    t.wait_screen(&format!("No browser here. Open {address}"));
    t.send("q");
    assert_eq!(t.exit_code(), 0);
}

#[test]
fn no_color_leaves_all_colors_out() {
    let w = World::new();
    let r = w.repo("api");
    w.sh(&r, &["remote", "set-url", "origin", "/gone"]);
    for (env, colored) in [(&[][..], true), (&[("NO_COLOR", "1")], false)] {
        let mut t = open(&w, env);
        t.wait_screen("fetch failed");
        let screen = t.screen();
        let cells = (0..ROWS).flat_map(|row| (0..COLS).map(move |col| (row, col)));
        let any = cells
            .filter_map(|(row, col)| screen.cell(row, col))
            .any(|cell| cell.fgcolor() != vt100::Color::Default);
        assert_eq!(any, colored);
        t.send("q");
        assert_eq!(t.exit_code(), 0);
    }
}

/// The world of the test that started this one, if one did.
fn child_world() -> Option<(PathBuf, Source)> {
    let world = PathBuf::from(std::env::var_os(CHILD)?);
    let source = Source {
        path: world.join("config.toml"),
        home: world.join("home"),
    };
    Some((world.join("pid"), source))
}

/// Only does something when `start_child` runs it.
#[test]
fn child_panics_while_drawing() {
    let Some((mark, source)) = child_world() else {
        return;
    };
    let (tx, _rx) = mpsc::channel();
    let mut worker = Worker::new(outbox::git::Git::default(), source, tx);
    let mut display = Display::open().unwrap();
    worker.perform(Effect::Refresh);
    wait_until(|| started(&mark));
    let _ = display.draw(|_| panic!("drawing broke"));
}

/// Only does something when `start_child` runs it.
#[test]
fn child_panics_on_another_thread() {
    let Some((mark, source)) = child_world() else {
        return;
    };
    thread::spawn(move || {
        wait_until(|| started(&mark));
        panic!("a worker broke");
    });
    let error = tui::run(source).unwrap_err();
    println!("run says: {error}");
}

#[test]
fn a_panic_gives_the_terminal_back_and_ends_git() {
    for (test, code, says) in [
        ("child_panics_while_drawing", 101, "drawing broke"),
        (
            "child_panics_on_another_thread",
            0,
            "run says: a thread panicked",
        ),
    ] {
        let w = World::new();
        let mark = stick_fetch(&w, &w.repo("api"), "");
        w.config(CONFIG);
        let mut t = start_child(&w, test);
        t.exit_code();
        assert!(t.raw().contains("\x1b[?1049h"), "{}", t.raw());
        assert_restored(&t);
        // On the normal screen, where the person can read it.
        let shown = t.screen().contents();
        assert!(shown.contains(says), "{shown}");
        assert!(shown.contains("broke"), "{shown}");
        assert!(
            shown.contains(&format!("code {code}, same modes")),
            "{shown}"
        );
        assert!(gone(&mark), "{shown}");
    }
}

#[test]
fn git_is_gone_before_the_program_is() {
    let w = World::new();
    let r = w.repo("api");
    let mark = stick_fetch(&w, &r, "");
    let mut t = open(&w, &[]);
    wait_until(|| started(&mark));
    t.send("q");
    assert_eq!(t.exit_code(), 0);
    // Already gone, without a wait.
    assert!(gone(&mark));
}

/// Whether the remote has the local commits.
fn pushed(w: &World, name: &str) -> bool {
    let repo = w.path().join("work").join(name);
    w.remote_tip(name, "main") == w.sh(&repo, &["rev-parse", "HEAD"])
}

/// Whether any `ESC [ ... m` sets a color.
fn has_color_codes(raw: &str) -> bool {
    raw.split("\x1b[").skip(1).any(|rest| {
        let end = rest.find(|c: char| !c.is_ascii_digit() && c != ';');
        let Some(end) = end.filter(|&end| rest[end..].starts_with('m')) else {
            return false;
        };
        rest[..end]
            .split(';')
            .filter_map(|number| number.parse().ok())
            .any(|n: u32| matches!(n, 30..=38 | 40..=48 | 90..=97 | 100..=107))
    })
}

/// Shown in place of the last part of the question once `y` counts.
const ARMED: &str = "y push | Esc cancel";

/// Make this repo's pre-push hook leave its process id in the file returned
/// first, and then wait until there is a file at the second path.
fn wait_in_hook(w: &World, repo: &Path) -> (PathBuf, PathBuf) {
    let (mark, go) = (w.path().join("pid"), w.path().join("go"));
    let script = format!(
        "echo $$ >{}; while ! test -e {}; do sleep 0.05; done",
        mark.display(),
        go.display()
    );
    w.hook(repo, "pre-push", &script);
    (mark, go)
}

/// Two repos with one commit to push each, and what `wait_in_hook` gives for
/// the first.
fn two_to_push(w: &World) -> (PathBuf, PathBuf) {
    let (api, web) = (w.repo("api"), w.repo("website"));
    w.commit(&api, "two");
    w.commit(&web, "two");
    wait_in_hook(w, &api)
}

#[test]
fn pushes_and_ignores_an_early_y() {
    for env in [&[][..], &[("NO_COLOR", "1")][..]] {
        let w = World::new();
        let r = w.repo("api");
        w.commit(&r, "two");
        w.hook(&r, "pre-push", "echo hook-advice >&2");
        let mut t = open(&w, env);
        t.wait_screen("To push (1)");
        t.wait_screen("P push");
        t.send("Py");
        t.wait_screen("Push 1 commit from 1 repo?");
        t.wait_screen(ARMED);
        // Long enough for a push to begin, if the early `y` had counted.
        thread::sleep(SEVERAL_ROUNDS);
        t.wait_screen(ARMED);
        assert!(!pushed(&w, "api"));
        t.send("y");
        t.wait_screen("hook-advice");
        assert!(pushed(&w, "api"));
        t.wait_screen("1 pushed.");
        assert!((0..COLS).any(|x| t.screen().cell(1, x).is_some_and(|c| c.inverse())));
        t.send("q");
        assert_eq!(t.exit_code(), 0);
        assert_eq!(has_color_codes(&t.raw()), env.is_empty());
        assert_restored(&t);
    }
}

#[test]
fn steady_typing_does_not_keep_the_question_from_being_answered() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("P");
    let started = Instant::now();
    while !t.screen().contents().contains(ARMED) {
        assert!(started.elapsed() < Duration::from_secs(10), "never armed");
        t.send("n");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!pushed(&w, "api"));
    t.send("y");
    t.wait_screen("1 pushed.");
    assert!(pushed(&w, "api"));
}

#[test]
fn a_signal_ends_the_view_in_a_flood_of_keys_at_a_question() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("P");
    t.wait_screen("Push 1 commit from 1 repo?");
    // More than the view gets through at once.
    for _ in 0..200 {
        t.send(&"n".repeat(100));
    }
    t.signal(Signal::TERM);
    assert_eq!(t.exit_code(), 130);
    assert!(!pushed(&w, "api"));
    assert_restored(&t);
}

#[test]
fn a_rejected_push_says_which_key_shows_why() {
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    // The view must not know of the other commit, or it would say "diverged".
    w.sh(&r, &["config", "remote.origin.uploadpack", "false"]);
    w.commit(&r, "two");
    let mut t = open(&w, &[]);
    t.wait_screen("fetch failed");
    t.send("P");
    t.wait_screen("Could not fetch api, so this list may be out of date: ");
    t.wait_screen(ARMED);
    t.send("y");
    t.wait_screen("1 failed.");
    t.wait_screen("Press r to see");
    w.sh(&r, &["config", "--unset", "remote.origin.uploadpack"]);
    t.send("r");
    t.wait_screen("diverged");
}

#[test]
fn a_question_out_of_sight_cannot_be_answered() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("P");
    t.wait_screen(ARMED);
    t.resize(79, 24);
    t.wait_screen("Window too small: need 80 by 24.");
    t.send("y");
    thread::sleep(SEVERAL_ROUNDS);
    t.resize(COLS, ROWS);
    t.wait_screen("Push 1 commit from 1 repo?");
    t.wait_screen(ARMED);
    assert!(!pushed(&w, "api"));
    t.send("y");
    t.wait_screen("1 pushed.");
    assert!(pushed(&w, "api"));
}

#[test]
fn only_the_confirmed_commits_go_out() {
    let w = World::new();
    let (api, web) = (w.repo("api"), w.repo("website"));
    let confirmed = w.commit(&api, "two");
    w.commit(&web, "two");
    let web_before = w.remote_tip("website", "main");
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("aP");
    t.wait_screen(ARMED);
    // One repo gets a commit on top, and in the other the commit is replaced.
    w.commit(&api, "three");
    w.sh(
        &web,
        &["commit", "-q", "--amend", "--allow-empty", "-m", "new"],
    );
    t.send("y");
    t.wait_screen("1 pushed, 1 skipped. The unfinished repo is still selected");
    t.wait_screen("1 newer commit stayed local.");
    t.wait_screen("changed since you confirmed");
    t.wait_screen("website: skipped");
    assert_eq!(w.remote_tip("api", "main"), confirmed.as_str());
    assert_eq!(w.remote_tip("website", "main"), web_before);
    // The same key takes only what is left, as it is now.
    t.send("P");
    t.wait_screen("Push 1 commit from 1 repo?");
    t.wait_screen(ARMED);
    t.send("y");
    t.wait_screen("1 pushed.");
    assert!(pushed(&w, "website"));
}

#[test]
fn a_rule_saved_while_the_question_is_open_stops_that_push() {
    let w = World::new();
    for name in ["api", "website"] {
        w.commit(&w.repo(name), "two");
    }
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("aP");
    t.wait_screen(ARMED);
    w.never_push("api");
    t.send("y");
    t.wait_screen("1 pushed, 1 skipped. The unfinished repo is still selected");
    t.wait_screen("The config says push = false for this repo");
    assert!(!pushed(&w, "api") && pushed(&w, "website"));
}

#[test]
fn one_ctrl_c_finishes_the_push_and_starts_no_more() {
    let w = World::new();
    let (mark, go) = two_to_push(&w);
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("aP");
    t.wait_screen(ARMED);
    t.send("y");
    wait_until(|| started(&mark));
    t.wait_screen("Pushing 1 of 2: api.");
    t.send("q\x03");
    t.wait_screen("Stopping once api is done.");
    std::fs::write(go, "").unwrap();
    t.wait_screen("1 pushed, 1 not started.");
    assert!(pushed(&w, "api") && !pushed(&w, "website"));
    // The view is still open, and with no run Ctrl+C leaves it.
    t.send("\x03");
    assert_eq!(t.exit_code(), 130);
    assert_restored(&t);
}

#[test]
fn a_second_ctrl_c_ends_git_and_not_the_view() {
    let w = World::new();
    let (mark, _) = two_to_push(&w);
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("aP");
    t.wait_screen(ARMED);
    t.send("y");
    wait_until(|| started(&mark));
    t.send("\x03\x03");
    t.wait_screen("1 unknown, 1 not started.");
    assert!(gone(&mark) && !pushed(&w, "website"));
    t.send("q");
    assert_eq!(t.exit_code(), 0);
}

#[test]
fn ending_the_view_during_a_run_leaves_no_git_behind() {
    let hang_up = |t: &mut Term| t.hang_up();
    let terminate = |t: &mut Term| t.signal(Signal::TERM);
    let interrupt = |t: &mut Term| t.signal(Signal::INT);
    for end in [hang_up as fn(&mut Term), terminate, interrupt] {
        let w = World::new();
        let (mark, _) = two_to_push(&w);
        let mut t = open(&w, &[]);
        t.wait_screen("To push (1)");
        t.send("aP");
        t.wait_screen(ARMED);
        t.send("y");
        wait_until(|| started(&mark));
        end(&mut t);
        assert_eq!(t.exit_code(), 130);
        assert!(gone(&mark));
        assert!(!pushed(&w, "website"));
    }
}

#[test]
fn a_pull_waits_for_the_opening_fetch() {
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    // The first fetch waits, and leaves a file behind. A second one at the same
    // time would find that file.
    let (mark, go) = (w.path().join("pid"), w.path().join("go"));
    let script = format!(
        "if test -e {mark}; then echo two at once >&2; exit 1; fi; echo $$ >{mark}; \
         while ! test -e {go}; do sleep 0.05; done; rm {mark}; exec git-upload-pack",
        mark = mark.display(),
        go = go.display()
    );
    w.sh(&r, &["config", "remote.origin.uploadpack", &script]);
    let mut t = open(&w, &[]);
    wait_until(|| started(&mark));
    t.wait_screen("api");
    t.send("p");
    t.wait_screen("Waiting for the fetch to end.");
    std::fs::write(go, "").unwrap();
    t.wait_screen("1 pulled.");
    t.wait_screen("api: pulled 1");
    assert!(r.join("theirs").exists());
    t.send("q");
    assert_eq!(t.exit_code(), 0);
}

#[test]
fn hook_output_cannot_draw_on_the_screen() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    w.hook(
        &r,
        "pre-push",
        "printf '\\033[2J\\033[1;1Hgotcha\\033]0;title\\007\\n' >&2",
    );
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("P");
    t.wait_screen(ARMED);
    t.send("y");
    t.wait_screen("[2J[1;1Hgotcha]0;title");
    t.wait_screen("api: pushed 1");
    assert!(t.screen().contents().starts_with("  Repo"));
}

#[test]
fn shows_new_commits_without_a_key_and_then_goes_quiet() {
    let w = World::new();
    let r = w.repo("api");
    let mut t = open(&w, &[]);
    t.wait_screen("Everything is pushed");
    w.commit(&r, "by an agent");
    t.wait_screen_for("To push (1)", Duration::from_secs(20)); // the one test that waits for a real pass
    let written = t.raw().len();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(t.raw().len(), written);
    assert_ne!(
        w.remote_tip("api", "main"),
        w.sh(&r, &["rev-parse", "HEAD"])
    );
    t.send("q");
    assert_eq!(t.exit_code(), 0);
}

#[test]
fn opens_a_commit_in_full_and_goes_back_step_by_step() {
    let w = World::new();
    let r = w.repo("api");
    std::fs::write(r.join("new file"), "").unwrap();
    w.sh(&r, &["add", "."]);
    w.sh(&r, &["commit", "-qm", "subject\n\nwhy \x1b[2Jit changed"]);
    let mut t = open(&w, &[]);
    t.wait_screen("To push (1)");
    t.send("\r\r");
    t.wait_screen("A new file");
    let shown = t.screen().contents();
    assert!(
        shown.contains("why [2Jit changed") && !shown.contains("Repo "),
        "{shown}"
    );
    t.send("q");
    t.wait_screen("To push (1)");
    // Back in the list, then in the table, and only then out.
    t.send("q");
    t.send("q");
    assert_eq!(t.exit_code(), 0);
    assert_restored(&t);
}
