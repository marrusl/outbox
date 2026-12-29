//! Arguments and the plain commands.

use std::cmp::Reverse;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use clap::CommandFactory;

use crate::config::{Config, ConfigError, EXAMPLE, Root, Source};
use crate::discover::{NameError, Repo, closest, discover, resolve};
use crate::fetch::{fetch_all, read_all};
use crate::git::{Git, Stop};
use crate::platform::config_path;
use crate::status::{Block, RepoStatus, row, summary_line};
use crate::text::{Clean, width};

/// Exit code: everything asked for was done, or there was nothing to do.
pub const DONE: u8 = 0;
/// Exit code: something failed, was skipped or was declined.
pub const INCOMPLETE: u8 = 1;
/// Exit code: bad usage, a bad config or no terminal.
pub const USAGE: u8 = 2;
/// Exit code: stopped by Ctrl+C.
pub const INTERRUPTED: u8 = 130;

/// What `summary` prints when its count may leave something out.
const SETUP_PROBLEM: &str = "outbox: setup problem, run \"outbox status\"\n";
/// The heading of the name column.
const NAME_HEADING: &str = "Repo";

// The comments on `Cli` and `CliCommand` are also what `--help` prints.

/// See unpushed work across many git repos, and push or pull what you pick
#[derive(clap::Parser)]
#[command(name = "outbox", version, disable_help_subcommand = true)]
pub struct Cli {
    /// Use this config file
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// What to do. Without one, the full screen view opens.
    #[command(subcommand)]
    pub command: Option<CliCommand>,
    /// Words that are not a command. They only choose the error message.
    #[arg(hide = true)]
    pub words: Vec<String>,
}

/// The plain commands.
#[derive(clap::Subcommand)]
pub enum CliCommand {
    /// Print the table
    Status {
        /// Fetch from every remote first
        #[arg(long)]
        fetch: bool,
    },
    /// Print one line if anything is waiting to go out
    Summary,
    /// Fast-forward the named repos, or all
    Pull {
        /// Names as the table shows them
        repos: Vec<String>,
    },
    /// List commits, ask, then push the named repos, or all
    Push {
        /// Names as the table shows them
        repos: Vec<String>,
    },
}

/// Run a command, writing results to `out` and errors to stderr. Returns the exit code.
///
/// `status` and `summary` install signal handlers for the whole process.
pub fn run(cli: Cli, out: &mut dyn Write) -> u8 {
    let explicit = cli.config.as_deref();
    // Development must never read the person's own config by accident.
    if cfg!(debug_assertions) && explicit.is_none() {
        complain("outbox: a debug build needs --config <PATH>");
        return USAGE;
    }
    match (cli.command, source(explicit)) {
        (Some(CliCommand::Summary), source) => summary(source.as_ref(), explicit.is_some(), out),
        (_, None) => {
            complain("outbox: cannot find your home folder");
            USAGE
        }
        (Some(CliCommand::Status { fetch }), Some(source)) => status(&source, fetch, out),
        (Some(CliCommand::Pull { .. }), _) => not_built("pull"),
        (Some(CliCommand::Push { .. }), _) => not_built("push"),
        (None, _) if cli.words.is_empty() => {
            complain("The full screen view is not built yet. Try \"outbox status\".");
            USAGE
        }
        (None, Some(source)) => {
            complain(&not_a_command(&source, &cli.words));
            USAGE
        }
    }
}

fn not_built(command: &str) -> u8 {
    complain(&format!("outbox: {command} is not built yet."));
    USAGE
}

/// Where the config is. None without a home folder. An empty or relative `HOME`
/// counts as none, or the config would depend on the current folder.
fn source(explicit: Option<&Path>) -> Option<Source> {
    let home = std::env::home_dir().filter(|home| home.is_absolute())?;
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    Some(Source {
        path: config_path(explicit, &home, xdg.as_deref()),
        home,
    })
}

/// Print one line for people to stderr. Unlike `eprintln!`, a stderr that is
/// gone is no reason to panic.
fn complain(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

fn write_all(out: &mut dyn Write, text: &str) -> io::Result<()> {
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// Print a result, and return `code` unless it could not be written. A reader
/// that has seen enough, such as `head`, is no failure.
fn print(out: &mut dyn Write, text: &str, code: u8) -> u8 {
    match write_all(out, text) {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => {
            complain(&format!("outbox: cannot write the output: {error}"));
            INCOMPLETE
        }
        _ => code,
    }
}

/// `Git` for a command that only reads or fetches: the first Ctrl+C ends it.
///
/// Before it prints anything, the command calls `exit_on_signal` on the stop
/// that comes with it, and then checks `stopped`. Otherwise Ctrl+C could not
/// end a write that waits for its reader.
///
/// Call it once the folder search is done. Until then Ctrl+C has to end the
/// program the normal way, because nothing else can end a search that hangs on
/// a network folder.
fn stoppable_git() -> io::Result<(Stop, Git)> {
    let stop = Stop::default();
    stop.listen()?;
    let git = Git::default().ending_with(&stop.eager());
    Ok((stop, git))
}

/// `outbox summary`. It runs in shell greetings, so nothing makes it fail.
fn summary(source: Option<&Source>, explicit: bool, out: &mut dyn Write) -> u8 {
    let text = source.map_or_else(
        || SETUP_PROBLEM.to_owned(),
        |source| greeting(source, explicit),
    );
    let _ = write_all(out, &text);
    DONE
}

/// What `summary` prints. Only a config that was named has to be there.
fn greeting(source: &Source, explicit: bool) -> String {
    let config = match source.load() {
        Ok(config) => config,
        Err(ConfigError::Missing(_)) if !explicit => return String::new(),
        Err(_) => return SETUP_PROBLEM.to_owned(),
    };
    let repos = discover(&config);
    let Ok((stop, git)) = stoppable_git() else {
        return SETUP_PROBLEM.to_owned();
    };
    let statuses = read_all(&git, &repos);
    stop.exit_on_signal(DONE);
    if git.stopped() {
        return String::new();
    }
    let mut text = summary_line(&statuses).map_or_else(String::new, |line| line + "\n");
    if statuses.iter().any(|s| s.repo.missing || unreadable(s)) {
        text.push_str(SETUP_PROBLEM);
    }
    text
}

fn unreadable(status: &RepoStatus) -> bool {
    matches!(status.push, Err(Block::ReadFailed(_)))
}

/// `outbox status`.
fn status(source: &Source, fetch: bool, out: &mut dyn Write) -> u8 {
    let config = match source.load() {
        Ok(config) => config,
        Err(error) => {
            complain(&config_problem(&error, source));
            return USAGE;
        }
    };
    let repos = discover(&config);
    let (stop, git) = match stoppable_git() {
        Ok(both) => both,
        Err(error) => {
            complain(&format!("outbox: cannot listen for Ctrl+C: {error}"));
            return INCOMPLETE;
        }
    };
    let mut statuses = if fetch {
        fetch_each(&git, &repos)
    } else {
        read_all(&git, &repos)
    };
    stop.exit_on_signal(INTERRUPTED);
    if git.stopped() {
        return INTERRUPTED;
    }
    if statuses.is_empty() {
        return print(out, &nothing_found(&config, source), DONE);
    }
    let failed = |s: &RepoStatus| s.fetch_failed.is_some() || unreadable(s);
    let code = if statuses.iter().any(failed) {
        INCOMPLETE
    } else {
        DONE
    };
    sort(&mut statuses);
    let code = print(out, &table(&statuses), code);
    for line in reasons(&statuses) {
        complain(&line);
    }
    code
}

/// Fetch and read every repo, in the order they finish.
fn fetch_each(git: &Git, repos: &[Repo]) -> Vec<RepoStatus> {
    let (sender, receiver) = mpsc::channel();
    fetch_all(git, repos, &|status| {
        // The receiver outlives every worker, so this cannot fail.
        let _ = sender.send(status);
    });
    drop(sender);
    receiver.into_iter().collect()
}

/// Each reason for a failed read or fetch once, with the first repo it holds for.
fn reasons(statuses: &[RepoStatus]) -> Vec<String> {
    let mut found: Vec<(&Clean, &Clean, usize)> = Vec::new();
    for status in statuses {
        // One for each repo, the one that the State column shows.
        let lines = match &status.push {
            Err(Block::ReadFailed(lines)) => lines,
            _ => status.fetch_failed.as_deref().unwrap_or_default(),
        };
        // Git can begin with an empty line.
        let Some(reason) = lines.iter().find(|line| !line.as_str().trim().is_empty()) else {
            continue;
        };
        match found.iter_mut().find(|(_, seen, _)| *seen == reason) {
            Some((_, _, more)) => *more += 1,
            None => found.push((&status.repo.label, reason, 0)),
        }
    }
    let line = |(label, reason, more)| match more {
        0 => format!("outbox: {label}: {reason}"),
        _ => format!("outbox: {label} and {more} more: {reason}"),
    };
    found.into_iter().map(line).collect()
}

/// Most commits to push first, then by name.
fn sort(statuses: &mut [RepoStatus]) {
    statuses.sort_by_cached_key(|status| {
        let label = status.repo.label.as_str().to_lowercase();
        // The path only keeps the order fixed for labels that look the same.
        (Reverse(count(status)), label, status.repo.path.clone())
    });
}

/// The table, in the order given.
fn table(statuses: &[RepoStatus]) -> String {
    let names = statuses.iter().map(|status| status.repo.label.as_str());
    let longest = names.chain([NAME_HEADING]).map(width).max();
    let name_width = longest.unwrap_or_default() + 1;
    let mut lines = row(NAME_HEADING, "push", "pull", "State", name_width) + "\n";
    for status in statuses {
        lines += &row(
            status.repo.label.as_str(),
            &count(status).to_string(),
            &status.to_pull.len().to_string(),
            status.state().as_str(),
            name_width,
        );
        lines.push('\n');
    }
    lines
}

/// The commits to push that the table shows.
fn count(status: &RepoStatus) -> usize {
    status.push_count().unwrap_or(0)
}

/// Said when the config leads to no repo at all.
fn nothing_found(config: &Config, source: &Source) -> String {
    let place = |root: &Root| {
        let levels = if root.depth == 1 { "level" } else { "levels" };
        let path = short_path(&root.path, &source.home);
        format!("{path}, {} {levels} deep", root.depth)
    };
    let places: Vec<_> = config.roots.iter().map(place).collect();
    let under = if places.is_empty() {
        String::new()
    } else {
        format!(" under {}", places.join(", or "))
    };
    let path = short_path(&source.path, &source.home);
    format!("No repos found{under}. Check roots and depth in {path}\n")
}

/// A path with `~` for the home folder.
fn short_path(path: &Path, home: &Path) -> Clean {
    match path.strip_prefix(home) {
        Ok(rest) => Clean::new(&format!("~/{}", rest.display())),
        Err(_) => Clean::new(&path.to_string_lossy()),
    }
}

/// Why there is no config, and what to do about it.
fn config_problem(error: &ConfigError, source: &Source) -> String {
    match error {
        ConfigError::Missing(path) => {
            let path = short_path(path, &source.home);
            format!("No config yet. Create {path}\n\n{}", EXAMPLE.trim_end())
        }
        _ => format!("outbox: {}", Clean::new(&error.to_string())),
    }
}

/// The message for words that are not a command.
fn not_a_command(source: &Source, words: &[String]) -> String {
    if let Ok(config) = source.load() {
        match resolve(&discover(&config), words) {
            Ok(_) => {
                let words = Clean::new(&words.join(" "));
                return format!(
                    "outbox: say what to do with them, for example: outbox push {words}"
                );
            }
            Err(error @ NameError::Ambiguous { .. }) => return format!("outbox: {error}"),
            Err(NameError::Unknown { .. }) => {}
        }
    }
    let first = words.first().map_or("", String::as_str);
    let cli = Cli::command();
    let commands = cli.get_subcommands().filter(|c| !c.is_hide_set());
    let hint = closest(first, commands.map(clap::Command::get_name))
        .map_or_else(String::new, |command| format!(" Did you mean {command}?"));
    format!("outbox: unknown command \"{}\".{hint}", Clean::new(first))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    /// What the arguments ask for, in words.
    fn describe(cli: &Cli) -> String {
        let (verb, names): (_, &[String]) = match &cli.command {
            None if cli.words.is_empty() => ("tui", &[]),
            None => ("words", &cli.words),
            Some(CliCommand::Status { .. }) => ("status", &[]),
            Some(CliCommand::Summary) => ("summary", &[]),
            Some(CliCommand::Pull { repos }) => ("pull", repos),
            Some(CliCommand::Push { repos }) => ("push", repos),
        };
        let words = names.iter().map(String::as_str);
        std::iter::once(verb)
            .chain(words)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn words_go_where_they_should() {
        for (line, want) in [
            ("", "tui"),
            ("--config c", "tui"),
            ("api web", "words api web"),
            ("api --config c", "words api"),
            ("api status", "words api status"),
            ("status", "status"),
            ("--config c status", "status"),
            ("status --config c", "status"),
            ("push status", "push status"),
            ("--config c push api", "push api"),
            ("push api --config c", "push api"),
        ] {
            let cli = Cli::try_parse_from(std::iter::once("outbox").chain(line.split_whitespace()))
                .unwrap();
            assert_eq!(cli.config.is_some(), line.contains("--config"), "{line}");
            assert_eq!(describe(&cli), want, "{line}");
        }
        assert!(Cli::try_parse_from(["outbox", "--yes", "api"]).is_err());
    }

    #[test]
    fn a_missing_config_is_a_problem_only_if_it_was_named() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source {
            path: dir.path().join("none.toml"),
            home: dir.path().to_owned(),
        };
        assert_eq!(greeting(&source, false), "");
        assert_eq!(greeting(&source, true), SETUP_PROBLEM);
    }

    #[test]
    fn no_repos_says_where_it_looked() {
        let root = |path: &str, depth| Root {
            path: path.into(),
            depth,
        };
        let source = Source {
            path: "/h/c.toml".into(),
            home: "/h".into(),
        };
        for (roots, want) in [
            (vec![], "No repos found."),
            (
                vec![root("/h/Work", 3)],
                "No repos found under ~/Work, 3 levels deep.",
            ),
            (
                vec![root("/h/Work", 3), root("/src", 1)],
                "No repos found under ~/Work, 3 levels deep, or /src, 1 level deep.",
            ),
        ] {
            let config = Config {
                roots,
                ..Config::default()
            };
            assert_eq!(
                nothing_found(&config, &source),
                format!("{want} Check roots and depth in ~/c.toml\n")
            );
        }
    }
}
