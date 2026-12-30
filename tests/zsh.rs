//! What zsh offers on Tab, however the script is loaded.

mod support;

use std::io::ErrorKind;
use std::process::Command;

use clap::CommandFactory;
use outbox::cli::Cli;
use support::{Shell, World, completes_like_fish, stays_quiet};

const BINARY: &str = env!("CARGO_BIN_EXE_outbox");
/// Without a file of what it found, and without a question about who owns the
/// folders it reads.
const COMPINIT: &str = "autoload -Uz compinit; compinit -u -D";
/// Makes the keys that insert every offer do so, as they do in bash.
const INSERT_ALL: &str = "zle -C all complete-word _generic; bindkey '^[*' all; \
    zstyle ':completion:all:*' completer _all_matches _complete; \
    zstyle ':completion:all:*' insert yes";

/// Whether zsh is there to test.
fn installed() -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let run = Command::new("zsh")
        .args(["-fc", ":"])
        .env_clear()
        .env("PATH", path)
        .status();
    match run {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            println!("zsh is not installed, so its completion is not tested");
            false
        }
        status => status.unwrap().success(),
    }
}

/// Loads the script from a startup file, as after an install from source.
fn sourced(w: &World) -> Shell {
    let setup = format!("{COMPINIT}; {INSERT_ALL}; source <('{BINARY}' completions zsh)");
    Shell::start(w, &["zsh", "-f", "-i"], &setup)
}

/// Loads the script from a folder in `fpath`, as after an install with Homebrew.
fn autoloaded(w: &World) -> Shell {
    let folder = w.path().join("site-functions");
    std::fs::create_dir(&folder).unwrap();
    let script = w.outbox(&["completions", "zsh"]).stdout;
    std::fs::write(folder.join("_outbox"), script).unwrap();
    let folder = folder.display();
    let setup = format!("fpath=('{folder}' $fpath); {COMPINIT}; {INSERT_ALL}");
    Shell::start(w, &["zsh", "-f", "-i"], &setup)
}

#[test]
fn completes_when_sourced() {
    if installed() {
        let w = World::new();
        completes_like_fish(&w, sourced(&w));
    }
}

#[test]
fn completes_when_autoloaded() {
    if installed() {
        let w = World::new();
        completes_like_fish(&w, autoloaded(&w));
    }
}

#[test]
fn shows_descriptions() {
    if !installed() {
        return;
    }
    let w = World::new();
    w.repo("api");
    w.repo("website");
    let c = w.config("roots = [\"{w}/work\"]");
    let fish = include_str!("../completions/outbox.fish");
    let mut shell = autoloaded(&w);
    shell.shows("outbox \t", "-- One line, or nothing");
    let commands = fish
        .lines()
        .filter(|line| line.contains("__outbox_first -a"));
    let descriptions: Vec<_> = commands
        .map(|line| line.split('\'').nth(1).unwrap())
        .collect();
    assert_eq!(descriptions.len(), 5);
    for description in descriptions {
        let shown = format!("-- {description}\n");
        assert!(shell.screen().contains(&shown), "{}", shell.screen());
    }
    let line = format!("\x15outbox --config={} push \t", c.display());
    shell.shows(&line, "-- Repo");
    assert!(shell.screen().contains("api "), "{}", shell.screen());
}

#[test]
fn a_broken_config_is_quiet() {
    if installed() {
        let w = World::new();
        stays_quiet(&w, sourced(&w));
    }
}

#[test]
fn the_script_knows_every_command() {
    let script = include_str!("../completions/outbox.zsh");
    for command in Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
    {
        assert!(
            script.contains(&format!(" {}\\:\"", command.get_name())),
            "{}",
            command.get_name()
        );
    }
}
