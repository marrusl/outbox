//! Running git: its environment, its limits, and what is left when it stops.

mod support;

use std::ffi::OsString;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use outbox::git::{End, Git, Stop, StopLevel, own_session};
use support::World;

/// Tells `print_top_level` which folder to look at.
const HELPER_DIR: &str = "OUTBOX_TEST_DIR";
/// Marks the helper's answer among the test runner's own output.
const HELPER_ANSWER: &str = "top-level: ";

#[test]
fn a_child_cannot_reach_the_terminal_or_read_input() {
    let w = World::new();
    let r = w.repo("api");
    w.hook(
        &r,
        "pre-push",
        "cat; (: </dev/tty) 2>&1 && echo HAS-TTY; echo done",
    );
    let id = w.commit(&r, "two");
    let refspec = format!("{}:heads/main", id.as_str());
    let out = w
        .git()
        .run(&r, &["push", "origin", &refspec], None)
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(text.contains("done") && !text.contains("HAS-TTY"), "{text}");
}

#[test]
fn an_inherited_git_dir_is_ignored() {
    let w = World::new();
    let (a, b) = (w.repo("api"), w.repo("website"));
    let mut env = w.env();
    env.push(("GIT_DIR".into(), b.join(".git").into()));
    // With GIT_DIR alone, git calls the folder it is in the top, which hides the mistake.
    env.push(("GIT_WORK_TREE".into(), b.into()));
    // The variable is set on the parent process, so this runs a helper process: see below.
    assert_eq!(top_level_seen_by_child(&env, &a), a);
}

#[test]
fn a_hook_that_leaves_a_process_behind_does_not_hang() {
    let w = World::new();
    let r = w.repo("api");
    let pid_file = w.path().join("pid");
    w.hook(
        &r,
        "pre-push",
        &format!("sleep 20 & echo $! > {}", pid_file.display()),
    );
    let id = w.commit(&r, "two");
    let started = Instant::now();
    let refspec = format!("{}:heads/main", id.as_str());
    let out = w
        .git()
        .run(&r, &["push", "origin", &refspec], None)
        .unwrap();
    assert!(out.ok());
    assert!(started.elapsed() < Duration::from_secs(5));
    // git ended normally, so what the hook left is not ours to stop. This kill is the cleanup.
    let pid = std::fs::read_to_string(pid_file).unwrap();
    assert!(
        Command::new("kill")
            .arg(pid.trim())
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn own_session_makes_a_new_session() {
    let mut command = Command::new("sleep");
    command.arg("5");
    own_session(&mut command);
    let mut child = command.spawn().unwrap();
    let pid = rustix::process::Pid::from_child(&child);
    assert_eq!(rustix::process::getsid(Some(pid)).unwrap(), pid);
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn stopping_ends_the_whole_group_even_if_term_is_ignored() {
    let w = World::new();
    let r = w.repo("api");
    let pid_file = w.path().join("pid");
    w.hook(
        &r,
        "pre-push",
        &format!(
            "trap '' TERM; sleep 60 & echo $! > {}; wait",
            pid_file.display()
        ),
    );
    let id = w.commit(&r, "two");
    let stop = Stop::default();
    let later = stop.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(1));
        later.now()
    });
    let refspec = format!("{}:heads/main", id.as_str());
    let out = w
        .git()
        .ending_with(&stop)
        .run(&r, &["push", "origin", &refspec], None)
        .unwrap();
    assert_eq!(out.end, End::Stopped);
    let pid = std::fs::read_to_string(pid_file).unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(
        !Command::new("kill")
            .args(["-0", pid.trim()])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn a_silent_server_hits_the_time_limit() {
    let w = World::new();
    let server = TcpListener::bind("127.0.0.1:0").unwrap(); // accepts, never answers
    let url = format!("http://{}/x.git", server.local_addr().unwrap());
    let mut env = w.env();
    env.push(("GIT_ALLOW_PROTOCOL".into(), "http".into()));
    let out = Git::with_env(env)
        .run(
            &w.path(),
            &["ls-remote", &url],
            Some(Duration::from_secs(1)),
        )
        .unwrap();
    assert_eq!(out.end, End::TimedOut);
}

#[test]
fn stop_levels() {
    let s = Stop::default();
    assert_eq!(
        (s.level(), s.eager().level()),
        (StopLevel::Run, StopLevel::Run)
    );
    s.request();
    assert_eq!(
        (s.level(), s.eager().level()),
        (StopLevel::AfterCurrent, StopLevel::Now)
    );
    s.request();
    assert_eq!(s.level(), StopLevel::Now);
}

/// What git names as the top folder of `dir`, asked by a process that has `env`
/// in its own environment.
fn top_level_seen_by_child(env: &[(OsString, OsString)], dir: &Path) -> PathBuf {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture", "print_top_level"])
        .envs(env.iter().cloned())
        .env(HELPER_DIR, dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let answer = text.lines().find_map(|l| l.strip_prefix(HELPER_ANSWER));
    answer.unwrap().into()
}

#[test]
#[ignore = "a helper process for an_inherited_git_dir_is_ignored"]
fn print_top_level() {
    let dir = std::env::var_os(HELPER_DIR).expect("only another test runs this");
    let out = Git::default()
        .run(Path::new(&dir), &["rev-parse", "--show-toplevel"], None)
        .unwrap();
    // The runner may have left its own line unfinished.
    println!("\n{HELPER_ANSWER}{}", String::from_utf8_lossy(&out.stdout));
}
