//! What bash offers on Tab: bash 3.2, which macOS comes with, and any newer one.

mod support;

use std::path::{Path, PathBuf};

use clap::CommandFactory;
use outbox::cli::Cli;
use support::{Shell, World, completes_like_fish, stays_quiet};

/// The bash in /bin and the first one on the PATH. Once, if they are the same.
fn installed() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path)
        .map(|folder| folder.join("bash"))
        .find(|file| file.is_file());
    let mut found: Vec<_> = std::iter::once(PathBuf::from("/bin/bash"))
        .chain(on_path)
        .filter_map(|file| file.canonicalize().ok())
        .collect();
    found.dedup();
    if found.is_empty() {
        println!("bash is not installed, so its completion is not tested");
    }
    found
}

/// Loads the script as the README says.
fn start(w: &World, bash: &Path) -> Shell {
    println!("{}", bash.display());
    let setup = format!(
        "eval \"$('{}' completions bash)\"",
        env!("CARGO_BIN_EXE_outbox")
    );
    let bash = [bash.to_str().unwrap(), "--noprofile", "--norc", "-i"];
    Shell::start(w, &bash, &setup)
}

#[test]
fn completes_commands_and_repos() {
    for bash in installed() {
        let w = World::new();
        completes_like_fish(&w, start(&w, &bash));
    }
}

#[test]
fn a_broken_config_is_quiet() {
    for bash in installed() {
        let w = World::new();
        stays_quiet(&w, start(&w, &bash));
    }
}

#[test]
fn the_script_knows_every_command() {
    let script = include_str!("../completions/outbox.bash");
    let (_, offers) = script.split_once("'') offers=(").unwrap();
    let (offers, _) = offers.split_once(')').unwrap();
    for command in Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
    {
        assert!(
            offers.split(' ').any(|offer| offer == command.get_name()),
            "{}",
            command.get_name()
        );
    }
}
