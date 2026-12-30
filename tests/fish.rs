//! What fish offers on Tab, and the hidden command that lists the repo names.

mod support;

use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use clap::CommandFactory;
use outbox::cli::Cli;
use support::{World, executable};

/// What fish offers at the end of this command line, or None without fish.
/// Fish writes only inside the world's folder, and reads no settings.
fn offered(w: &World, line: &str) -> Option<Vec<String>> {
    let home = w.path().join("home");
    let binary = Path::new(env!("CARGO_BIN_EXE_outbox"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let folders = std::iter::once(binary.parent().unwrap().to_owned());
    let path = std::env::join_paths(folders.chain(std::env::split_paths(&path))).unwrap();
    let script = format!("outbox completions fish | source; complete -C \"{line}\"");
    let run = Command::new("fish")
        .args(["--no-config", "-c", &script])
        .env_clear()
        .envs(w.env())
        .env("PATH", path)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .current_dir(w.path())
        .output();
    let out = match run {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            println!("fish is not installed, so completion is not tested");
            return None;
        }
        run => run.unwrap(),
    };
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && errors.is_empty(),
        "{line}: {errors}"
    );
    let lines = String::from_utf8(out.stdout).unwrap();
    let first_field = |line: &str| line.split('\t').next().unwrap_or_default().to_owned();
    Some(lines.lines().map(first_field).collect())
}

#[test]
fn completes_commands_and_repos() {
    let w = World::new();
    w.repo("api");
    w.repo("Website");
    let c = w.config("roots = [\"{w}/work\"]\nrepos = [\"{w}/gone\"]");
    let c = c.display();
    if offered(&w, "outbox ").is_none() {
        return;
    }
    let complete = |line: &str| offered(&w, line).unwrap();
    assert_eq!(
        complete(&format!("outbox --config {c} ")),
        ["completions", "pull", "push", "status", "summary"]
    );
    assert_eq!(
        complete(&format!("outbox --config={c} push w")),
        ["Website"]
    );
    assert_eq!(
        complete(&format!("outbox pull api --config {c} ")),
        ["api", "Website"]
    );
    assert_eq!(complete(&format!("outbox --config {c} api ")), [""; 0]);
    assert_eq!(complete("outbox status --f"), ["--fetch"]);
    assert_eq!(complete("outbox status "), [""; 0]);
    assert_eq!(complete("outbox completions "), ["bash", "fish", "zsh"]);
}

#[test]
fn the_script_knows_every_command() {
    let script = include_str!("../completions/outbox.fish");
    for command in Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
    {
        assert!(
            script.contains(&format!("-n __outbox_first -a {} ", command.get_name())),
            "{}",
            command.get_name()
        );
    }
}

#[test]
fn names_are_quiet_and_run_no_git() {
    let w = World::new();
    w.repo("api");
    let good = w.config("roots = [\"{w}/work\"]");
    let bin = w.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let log = w.path().join("git-was-run");
    executable(
        &bin.join("git"),
        &format!("#!/bin/sh\necho run >> {}\n", log.display()),
    );
    let mut env = w.env();
    env.push(("PATH".into(), bin.into())); // this git records every start
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_outbox"))
            .args(args)
            .env_clear()
            .envs(env.clone())
            .output()
            .unwrap()
    };
    run(&["status", "--config", good.to_str().unwrap()]);
    assert!(log.exists()); // the recorder works
    std::fs::remove_file(&log).unwrap();
    let out = run(&["__names", "--config", good.to_str().unwrap()]);
    assert_eq!(
        (out.stdout.as_slice(), out.stderr.len()),
        (&b"api\n"[..], 0)
    );
    let bad = w.config("rots = []");
    for config in [bad.to_str().unwrap(), "/nope.toml"] {
        let out = run(&["__names", "--config", config]);
        assert_eq!(
            (out.stdout.len(), out.stderr.len(), out.status.code()),
            (0, 0, Some(0))
        );
    }
    assert_eq!(run(&["__names"]).stdout.len(), 0); // a debug build without --config
    assert!(!log.exists());
}
