//! Running git: its environment, its limits, and what is left when it stops.

mod support;

use std::ffi::OsString;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use outbox::git::{End, Git, Stop, StopLevel, own_session};
use support::{World, executable};

/// Tells `print_folders` which folder to look at.
const HELPER_DIR: &str = "OUTBOX_TEST_DIR";
/// Marks the helper's answer among the test runner's own output.
const HELPER_ANSWER: &str = "folder: ";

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
    env.push(("GIT_WORK_TREE".into(), b.into()));
    // The variables are set on the parent process, so this runs a helper process: see below.
    let git_dir = a.join(".git");
    assert_eq!(folders_seen_by_child(&env, &a), [a, git_dir]);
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
    let probe = Command::new("kill")
        .args(["-0", pid.trim()])
        .output()
        .unwrap();
    assert!(!probe.status.success());
}

/// Run a shell script in place of git, and ask it to stop once it has made the
/// file `ready` in its folder.
fn stop_when_ready(w: &World, script: &str) -> End {
    let bin = w.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    executable(&bin.join("git"), &format!("#!/bin/sh\n{script}\n"));
    let mut env = w.env();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    env.push(("PATH".into(), path.into()));
    env.push(("WORLD".into(), w.path().into()));

    let stop = Stop::default();
    let later = stop.clone();
    let ready = w.path().join("ready");
    thread::spawn(move || {
        while !ready.exists() {
            thread::sleep(Duration::from_millis(10));
        }
        later.now()
    });
    let git = Git::with_env(env).ending_with(&stop);
    let limit = Some(Duration::from_secs(10));
    let end = git.run(&w.path(), &[], limit).unwrap().end;
    assert_eq!(stop.level(), StopLevel::Now, "it ended before the stop");
    end
}

#[test]
fn a_git_that_finishes_while_being_stopped_counts_as_finished() {
    let w = World::new();
    let script = r#"trap 'exit 0' TERM; sleep 60 & echo >"$WORLD/ready"; wait"#;
    assert_eq!(stop_when_ready(&w, script), End::Exited(0));
}

#[test]
fn a_stopped_git_keeps_its_id_while_its_group_lives() {
    let w = World::new();
    // TERM ends the main process. The one it left in its group outlives TERM
    // and looks a little later whether the main process's id, $$, is still taken.
    let script = r#"
        (
            trap 'sleep 0.5; kill -0 $$ && echo >"$WORLD/taken"' TERM
            echo >"$WORLD/ready"
            while :; do sleep 0.1; done
        ) &
        wait"#;
    assert_eq!(stop_when_ready(&w, script), End::Stopped);
    assert!(w.path().join("taken").exists());
}

#[test]
fn a_colon_in_the_parent_path_is_refused() {
    let w = World::new();
    let outer = w.repo("api");
    let broken = outer.join("a:b").join("website");
    std::fs::create_dir_all(broken.join(".git")).unwrap();
    let link = w.path().join("link");
    symlink(&broken, &link).unwrap();
    for dir in [&broken, &link] {
        let result = w.git().run(dir, &["rev-parse", "--show-toplevel"], None);
        let error = result.expect_err("git climbed out to the enclosing repo");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(error.to_string().contains("\":\""), "{error}");
    }
    let stop = Stop::default();
    stop.now();
    let stopped = w.git().ending_with(&stop).run(&broken, &["status"], None);
    assert_eq!(stopped.unwrap().end, End::Stopped);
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

/// The top folder and the git folder that git names for `dir`, asked by a
/// process that has `env` in its own environment.
fn folders_seen_by_child(env: &[(OsString, OsString)], dir: &Path) -> Vec<PathBuf> {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture", "print_folders"])
        .envs(env.iter().cloned())
        .env(HELPER_DIR, dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let answers = text.lines().filter_map(|l| l.strip_prefix(HELPER_ANSWER));
    answers.map(PathBuf::from).collect()
}

#[test]
#[ignore = "a helper process for an_inherited_git_dir_is_ignored"]
fn print_folders() {
    let dir = std::env::var_os(HELPER_DIR).expect("only another test runs this");
    let args = ["rev-parse", "--show-toplevel", "--absolute-git-dir"];
    let out = Git::default().run(Path::new(&dir), &args, None).unwrap();
    // The runner may have left its own line unfinished.
    println!();
    for folder in String::from_utf8_lossy(&out.stdout).lines() {
        println!("{HELPER_ANSWER}{folder}");
    }
}
