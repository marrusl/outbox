//! Arguments and the plain commands.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, ErrorKind, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use clap::CommandFactory;
use rustix::io::retry_on_intr;
use rustix::termios::{QueueSelector, tcflush};

use crate::batch::{BatchEvent, Job, Outcome, Report, run_batch};
use crate::config::{Config, ConfigError, EXAMPLE, Source};
use crate::discover::{NameError, Repo, closest, discover, reread_push_rules, resolve};
use crate::fetch::{fetch_all, read_all};
use crate::git::{Git, Stop, StopLevel};
use crate::platform::config_path;
use crate::push::PushPlan;
use crate::setup::setup;
use crate::status::{Block, RepoStatus, row, summary_line};
use crate::text::{Clean, width};
use crate::tui;

/// Exit code: everything asked for was done, or there was nothing to do.
pub const DONE: u8 = 0;
/// Exit code: something failed, was skipped or was declined.
pub const INCOMPLETE: u8 = 1;
/// Exit code: bad usage, a bad config or no terminal.
pub const USAGE: u8 = 2;
/// Exit code: stopped by Ctrl+C.
pub const INTERRUPTED: u8 = 130;

/// What `completions bash` prints.
const BASH_SCRIPT: &str = include_str!("../completions/outbox.bash");
/// What `completions fish` prints.
const FISH_SCRIPT: &str = include_str!("../completions/outbox.fish");
/// What `completions zsh` prints.
const ZSH_SCRIPT: &str = include_str!("../completions/outbox.zsh");
/// What `summary` prints when its count may leave something out.
const SETUP_PROBLEM: &str = "outbox: setup problem, run \"outbox status\"\n";
/// The heading of the name column.
pub(crate) const NAME_HEADING: &str = "Repo";
/// How often the wait for an answer looks for a Ctrl+C.
const ANSWER_POLL: Duration = Duration::from_millis(100);
/// More than the longest line a terminal gives at once: 1024 bytes on macOS and
/// 4096 on Linux. So one read takes a whole line and leaves none of it for the
/// shell.
const ANSWER_LIMIT: usize = 8 * 1024;

// The comments on `Cli` and `CliCommand` are also what `--help` prints.

/// See unpushed work across many git repos, and push or pull what you pick
#[derive(clap::Parser)]
#[command(name = "outbox", version, disable_help_subcommand = true)]
pub struct Cli {
    /// Use this config file
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Use this path as the default config location, to test the first run.
    #[cfg(debug_assertions)]
    #[arg(long, hide = true, value_name = "PATH", conflicts_with = "config")]
    pub first_run: Option<PathBuf>,
    /// What to do. Without one, the full screen view opens.
    #[command(subcommand)]
    pub command: Option<CliCommand>,
    /// Words that are not a command. They only choose the error message.
    #[arg(hide = true)]
    pub words: Vec<String>,
}

impl Cli {
    /// The path to use as the default config location. A release build has no
    /// such option.
    fn first_run(&self) -> Option<PathBuf> {
        #[cfg(debug_assertions)]
        return self.first_run.clone();
        #[cfg(not(debug_assertions))]
        None
    }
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
    /// Print the script for Tab completion
    Completions {
        /// The shell to complete in
        shell: Shell,
    },
    /// Print the repo names, one a line, for the completion scripts
    #[command(name = "__names", hide = true)]
    Names,
}

/// The shells that Tab completion is written for.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Shell {
    /// The bash shell
    Bash,
    /// The fish shell
    Fish,
    /// The zsh shell
    Zsh,
}

/// Run a command, writing results to `out` and errors to stderr. Returns the exit code.
///
/// Every command that runs git installs signal handlers for the whole process.
pub fn run(cli: Cli, out: &mut dyn Write) -> u8 {
    let explicit = cli.config.as_deref();
    let first_run = cli.first_run();
    // Development must never read the person's own config by accident, or work
    // out where it is.
    let refused = cfg!(debug_assertions) && explicit.is_none() && first_run.is_none();
    match cli.command {
        // The script is fixed, so it needs no config.
        Some(CliCommand::Completions { shell }) => {
            let script = match shell {
                Shell::Bash => BASH_SCRIPT,
                Shell::Fish => FISH_SCRIPT,
                Shell::Zsh => ZSH_SCRIPT,
            };
            return print(out, script, DONE);
        }
        // It runs while a person types, so it says nothing.
        Some(CliCommand::Names) if refused => return DONE,
        _ => {}
    }
    if refused {
        complain("outbox: a debug build needs --config <PATH>");
        return USAGE;
    }
    match (cli.command, source(explicit, first_run.as_deref())) {
        // Answered above.
        (Some(CliCommand::Completions { .. }), _) => DONE,
        (Some(CliCommand::Names), source) => names(source.as_ref(), out),
        (Some(CliCommand::Summary), source) => summary(source.as_ref(), explicit.is_some(), out),
        (_, None) => {
            complain("outbox: cannot find your home folder");
            USAGE
        }
        (Some(CliCommand::Status { fetch }), Some(source)) => status(&source, fetch, out),
        (Some(CliCommand::Pull { repos }), Some(source)) => pull(&source, &repos, out),
        (Some(CliCommand::Push { repos }), Some(source)) => push(&source, &repos, out),
        (None, Some(source)) if cli.words.is_empty() => open(&source, explicit.is_some(), out),
        (None, Some(source)) => {
            complain(&not_a_command(&source, &cli.words));
            USAGE
        }
    }
}

/// Where the config is. None without a home folder. An empty or relative `HOME`
/// counts as none, or the config would depend on the current folder.
///
/// `first_run` takes the place of the default location.
fn source(explicit: Option<&Path>, first_run: Option<&Path>) -> Option<Source> {
    let home = std::env::home_dir().filter(|home| home.is_absolute())?;
    let path = match (explicit, first_run) {
        (None, Some(path)) => path.to_owned(),
        _ => {
            let xdg = std::env::var_os("XDG_CONFIG_HOME");
            config_path(explicit, &home, xdg.as_deref())
        }
    };
    Some(Source { path, home })
}

/// `outbox` alone. Without a config it asks for one, but only a person at a
/// terminal, and not if `--config` named a file: a missing one there is more
/// likely a typing mistake.
fn open(source: &Source, explicit: bool, out: &mut dyn Write) -> u8 {
    let at_terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    match source.load() {
        Err(ConfigError::Missing(_)) if !explicit && at_terminal => ask_for_config(source, out),
        Err(error) => {
            complain(&config_problem(&error, source));
            USAGE
        }
        Ok(_) if !at_terminal => {
            complain(
                "outbox: the full screen view needs a terminal. \
                 Without one, try \"outbox status\".",
            );
            USAGE
        }
        Ok(_) => view(source),
    }
}

/// The full screen view. Whatever went wrong is said once the screen is back.
fn view(source: &Source) -> u8 {
    tui::run(source.clone()).unwrap_or_else(|error| {
        complain(&format!("outbox: the full screen view ended: {error}"));
        INCOMPLETE
    })
}

/// The first run, and the full screen view once a config is saved. Nothing
/// listens for Ctrl+C during the questions, so it ends the program the normal
/// way.
fn ask_for_config(source: &Source, out: &mut dyn Write) -> u8 {
    let cwd = std::env::current_dir().ok();
    let saved = own_stdin().and_then(|stdin| {
        // One byte at a time, so that whatever follows a line stays in the
        // terminal, where `discard_typed` reaches it. `Stdin` would keep it in
        // a buffer when the terminal is not in line mode.
        let mut input = BufReader::with_capacity(1, stdin);
        setup(source, cwd.as_deref(), &mut input, &mut discard_typed, out)
    });
    match saved {
        Ok(true) => view(source),
        Ok(false) => INCOMPLETE,
        Err(error) => {
            let path = short_path(&source.path, &source.home);
            complain(&format!("outbox: cannot save {path}: {error}"));
            INCOMPLETE
        }
    }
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

/// `Git` for reads and fetches: the first Ctrl+C ends it. Pushes and pulls get
/// one made with the plain stop that comes with it, so that the first Ctrl+C
/// lets the one under way finish.
///
/// Once only printing is left, the command calls `exit_on_signal` on that stop,
/// and then checks `stopped`. Otherwise Ctrl+C could not end a write that waits
/// for its reader.
///
/// Call it once the folder search is done. Until then Ctrl+C has to end the
/// program the normal way, because nothing else can end a search that hangs on
/// a network folder.
///
/// `code` is what the program exits with when a signal ends it.
fn stoppable_git(code: u8) -> io::Result<(Stop, Git)> {
    let stop = Stop::default();
    stop.listen(code)?;
    let git = Git::default().ending_with(&stop.eager());
    Ok((stop, git))
}

/// `stoppable_git`, or the exit code once the person knows why there is none.
fn stoppable_git_or_code() -> Result<(Stop, Git), u8> {
    stoppable_git(INTERRUPTED).map_err(|error| {
        complain(&format!("outbox: cannot listen for Ctrl+C: {error}"));
        INCOMPLETE
    })
}

/// The config, or the exit code once the person knows what is wrong with it.
fn load(source: &Source) -> Result<Config, u8> {
    source.load().map_err(|error| unusable(&error, source))
}

/// Say what is wrong with the config, and return the exit code for that.
fn unusable(error: &ConfigError, source: &Source) -> u8 {
    complain(&config_problem(error, source));
    USAGE
}

/// `outbox __names`. It runs while a person types, so every problem ends it
/// quietly, it runs no git and it installs no signal handler.
fn names(source: Option<&Source>, out: &mut dyn Write) -> u8 {
    let Some(config) = source.and_then(|source| source.load().ok()) else {
        return DONE;
    };
    let repos = discover(&config);
    let there = repos.iter().filter(|repo| !repo.missing);
    let text: String = there.map(|repo| format!("{}\n", repo.label)).collect();
    // Nobody is left to tell about a failed write.
    let _ = write_all(out, &text);
    DONE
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
    let Ok((stop, git)) = stoppable_git(DONE) else {
        return SETUP_PROBLEM.to_owned();
    };
    let statuses = read_all(&git, &repos);
    stop.exit_on_signal();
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
    let config = match load(source) {
        Ok(config) => config,
        Err(code) => return code,
    };
    let repos = discover(&config);
    let (stop, git) = match stoppable_git_or_code() {
        Ok(both) => both,
        Err(code) => return code,
    };
    let mut statuses = if fetch {
        fetch_each(&git, &repos)
    } else {
        read_all(&git, &repos)
    };
    stop.exit_on_signal();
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

/// `outbox pull`.
fn pull(source: &Source, names: &[String], out: &mut dyn Write) -> u8 {
    let repos = match pick(source, names, out) {
        Ok(repos) => repos,
        Err(code) => return code,
    };
    let (stop, git) = match stoppable_git_or_code() {
        Ok(both) => both,
        Err(code) => return code,
    };
    // Without a fetch, because each pull begins with its own.
    let statuses = read_all(&git, &repos);
    let mut jobs = Vec::new();
    let mut skips = String::new();
    for status in &statuses {
        match &status.pull {
            Ok(target) => jobs.push(Job::Pull(target.clone())),
            Err(block) => {
                skips += &format!("Skipping {}: {}\n", status.repo.label, block.word());
            }
        }
    }
    let nothing = jobs.is_empty();
    if nothing {
        stop.exit_on_signal();
        skips.insert_str(0, "Nothing to pull.\n");
    }
    // A read that was cut short looks like a repo to skip.
    if git.stopped() {
        return INTERRUPTED;
    }
    let skipped = statuses.iter().any(|status| status.pull.is_err());
    let code = print(out, &skips, if skipped { INCOMPLETE } else { DONE });
    for line in reasons(&statuses) {
        complain(&line);
    }
    if nothing {
        return code;
    }
    run_jobs(source, jobs, &stop, code, out)
}

/// `outbox push`. Only a person at a terminal who was shown the plan, and typed
/// yes after that, gets anything pushed.
fn push(source: &Source, names: &[String], out: &mut dyn Write) -> u8 {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        complain("outbox: push needs a terminal, to show the commits and ask");
        return USAGE;
    }
    let mut repos = match pick(source, names, out) {
        Ok(repos) => repos,
        Err(code) => return code,
    };
    let (stop, git) = match stoppable_git_or_code() {
        Ok(both) => both,
        Err(code) => return code,
    };
    let fetched = fetch_each(&git, &repos);
    // The fetches can take minutes, and the rules may have changed meanwhile.
    if let Err(error) = reread_push_rules(source, &mut repos) {
        stop.exit_on_signal();
        if git.stopped() {
            return INTERRUPTED;
        }
        return unusable(&error, source);
    }
    let mut statuses = read_all(&git, &repos);
    // A read that was cut short looks like a repo to skip.
    if git.stopped() {
        return INTERRUPTED;
    }
    for before in fetched {
        let same = |status: &&mut RepoStatus| status.repo.path == before.repo.path;
        if let Some(status) = statuses.iter_mut().find(same) {
            // This read did not fetch, so it does not know.
            status.fetch_failed = before.fetch_failed;
        }
    }
    let plan = PushPlan::new(&statuses, None);
    let code = if plan.has_skipped() { INCOMPLETE } else { DONE };
    // Not on stderr, which may lead elsewhere: the person has to know that the
    // list may be out of date.
    let remarks = statuses.iter().filter_map(problem).chain(plan.notes());
    if plan.is_empty() {
        stop.exit_on_signal();
        if git.stopped() {
            return INTERRUPTED;
        }
        let text = remarks.fold("Nothing to push.\n".to_owned(), |text, line| {
            text + &line + "\n"
        });
        return print(out, &text, code);
    }
    let lines: Vec<_> = plan.body().into_iter().chain(remarks).collect();
    let answer = ask(&lines, &plan.question(), &stop.eager(), out);
    // The stop is looked at last, so that Ctrl+C wins over a yes before it.
    if matches!(&answer, Ok(typed) if is_yes(typed)) && !git.stopped() {
        let jobs = plan.confirm().into_iter().map(Job::Push).collect();
        return run_jobs(source, jobs, &stop, code, out);
    }
    stop.exit_on_signal();
    // Without a newline typed, the cursor is still behind the question.
    let start = match &answer {
        Ok(typed) if typed.ends_with(b"\n") => "",
        _ => "\n",
    };
    if git.stopped() {
        // The terminal may be gone, which changes nothing.
        let _ = write_all(out, start);
        return INTERRUPTED;
    }
    let code = print(out, &format!("{start}Nothing was pushed.\n"), INCOMPLETE);
    if let Err(error) = answer {
        complain(&format!("outbox: cannot ask: {error}"));
    }
    code
}

/// What `push` says about a repo that could not be fetched or read. Each is
/// named, because there is no table to show which ones it holds for.
fn problem(status: &RepoStatus) -> Option<String> {
    if unreadable(status) {
        let label = &status.repo.label;
        return reason(status).map(|reason| format!("Could not read {label}: {reason}"));
    }
    unfetched(status)
}

/// What a push question says about a repo whose last fetch failed. None if it
/// did not.
pub(crate) fn unfetched(status: &RepoStatus) -> Option<String> {
    let lines = status.fetch_failed.as_ref()?;
    let reason = first_text(lines).map_or_else(String::new, |reason| format!(": {reason}"));
    let label = &status.repo.label;
    Some(format!(
        "Could not fetch {label}, so this list may be out of date{reason}"
    ))
}

/// The repos with these names, or all of them. Or the exit code, once the
/// person knows why there are none.
fn pick(source: &Source, names: &[String], out: &mut dyn Write) -> Result<Vec<Repo>, u8> {
    let config = load(source)?;
    match resolve(&discover(&config), names) {
        Ok(repos) if repos.is_empty() => Err(print(out, &nothing_found(&config, source), DONE)),
        Ok(repos) => Ok(repos),
        Err(error) => {
            complain(&format!("outbox: {error}"));
            Err(USAGE)
        }
    }
}

/// Show these lines and then the question, and return what `read_answer` gives.
/// Empty after a stop request.
///
/// An error means that something could not be shown or read.
fn ask(lines: &[String], question: &str, stop: &Stop, out: &mut dyn Write) -> io::Result<Vec<u8>> {
    let stopped = || stop.level() == StopLevel::Now;
    for line in lines {
        if stopped() {
            return Ok(Vec::new());
        }
        write_all(out, &format!("{line}\n"))?;
    }
    write_all(out, &format!("{question} [y/N] "))?;
    discard_typed()?;
    // On a thread, because Ctrl+C does not end a read. Waiting with `poll` for
    // something to read is not enough: on macOS it does not work on `/dev/tty`,
    // and a program that was in the background can find its input taken by then.
    // After a stop the thread lasts until the program ends, which is soon.
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new().spawn(move || {
        // Nobody listens after a stop.
        let _ = sender.send(read_answer());
    })?;
    while !stopped() {
        match receiver.recv_timeout(ANSWER_POLL) {
            Ok(answer) => return answer,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(Vec::new())
}

/// Standard input without the buffer of `Stdin`.
fn own_stdin() -> io::Result<File> {
    Ok(File::from(rustix::stdio::stdin().try_clone_to_owned()?))
}

/// Drop what was typed and not read yet. Called once a question is shown,
/// because whatever was typed by then was typed before it could be read.
pub(crate) fn discard_typed() -> io::Result<()> {
    Ok(retry_on_intr(|| {
        tcflush(rustix::stdio::stdin(), QueueSelector::IFlush)
    })?)
}

/// Read up to and including the first control character, which normally is
/// Enter. Without one, up to the end of the input.
fn read_answer() -> io::Result<Vec<u8>> {
    let mut typed = Vec::new();
    loop {
        let mut chunk = [0; ANSWER_LIMIT];
        let count = retry_on_intr(|| rustix::io::read(rustix::stdio::stdin(), &mut chunk))?;
        typed.extend(&chunk[..count]);
        // A terminal in raw mode gives each key at once, and Ctrl+C as a
        // character. So any control character ends the answer.
        let end = typed.iter().position(u8::is_ascii_control);
        if let Some(end) = end {
            typed.truncate(end + 1);
        }
        if end.is_some() || count == 0 || typed.len() >= ANSWER_LIMIT {
            return Ok(typed);
        }
    }
}

/// Whether this is `y` or `yes`, in any case, and then Enter.
fn is_yes(typed: &[u8]) -> bool {
    // Enter gives `\r` in raw mode.
    let Some((b'\n' | b'\r', word)) = typed.split_last() else {
        return false;
    };
    let word = word.trim_ascii();
    word.eq_ignore_ascii_case(b"y") || word.eq_ignore_ascii_case(b"yes")
}

/// Run the jobs, print what became of each and then a total. Returns the exit
/// code, which is `code` if all of them were done.
fn run_jobs(source: &Source, jobs: Vec<Job>, stop: &Stop, mut code: u8, out: &mut dyn Write) -> u8 {
    // With the stop, so that the second Ctrl+C also ends the read that follows
    // each job. Its result is not used here.
    let git = Git::default().ending_with(stop);
    let mut counts = BTreeMap::new();
    run_batch(&git, source, jobs, stop, &mut |event| {
        let BatchEvent::Finished(report) = event else {
            return;
        };
        if !report.outcome.is_done() {
            code = INCOMPLETE;
        }
        *counts.entry(in_total(&report.outcome)).or_default() += 1;
        code = print(out, &told(&report), code);
    });
    stop.exit_on_signal();
    let stopped = stop.level() != StopLevel::Run;
    let code = print(out, &total(&counts), code);
    if stopped { INTERRUPTED } else { code }
}

/// What became of one repo, with its output below it.
fn told(report: &Report) -> String {
    let mut text = format!("{}: {}\n", report.repo.label, report.outcome.word());
    for line in &report.output {
        text += &format!("  {line}\n");
    }
    text
}

/// "2 pushed, 1 failed."
pub(crate) fn total(counts: &BTreeMap<(u8, &str), usize>) -> String {
    let parts = counts.iter().map(|((_, word), n)| format!("{n} {word}"));
    format!("{}.\n", parts.collect::<Vec<_>>().join(", "))
}

/// Its place and its word in the total.
pub(crate) fn in_total(outcome: &Outcome) -> (u8, &'static str) {
    match outcome {
        Outcome::Pushed(_) => (0, "pushed"),
        Outcome::AlreadyPushed => (1, "already pushed"),
        Outcome::Pulled(_) => (2, "pulled"),
        Outcome::UpToDate => (3, "up to date"),
        Outcome::Unknown => (4, "unknown"),
        Outcome::PushFailed | Outcome::FetchFailed | Outcome::PullFailed => (5, "failed"),
        Outcome::Changed => (6, "skipped"),
        Outcome::NotStarted => (7, "not started"),
    }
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

/// The first line about a failed read or fetch: the one that the State column
/// shows.
fn reason(status: &RepoStatus) -> Option<&Clean> {
    let lines = match &status.push {
        Err(Block::ReadFailed(lines)) => lines,
        _ => status.fetch_failed.as_deref().unwrap_or_default(),
    };
    first_text(lines)
}

/// The first line that is not blank. Git can begin with an empty one.
fn first_text(lines: &[Clean]) -> Option<&Clean> {
    lines.iter().find(|line| !line.as_str().trim().is_empty())
}

/// Each reason for a failed read or fetch once, with the first repo it holds for.
fn reasons(statuses: &[RepoStatus]) -> Vec<String> {
    let mut found: Vec<(&Clean, &Clean, usize)> = Vec::new();
    for status in statuses {
        let Some(reason) = reason(status) else {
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
pub(crate) fn sort(statuses: &mut [RepoStatus]) {
    statuses.sort_by_cached_key(place);
}

/// What `sort` goes by.
pub(crate) fn place(status: &RepoStatus) -> impl Ord + use<> {
    let label = status.repo.label.as_str().to_lowercase();
    // The path only keeps the order fixed for labels that look the same.
    (Reverse(count(status)), label, status.repo.path.clone())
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
    let roots = config.roots.iter();
    let roots = roots.map(|root| (short_path(&root.path, &source.home), root.depth));
    let text = no_repos(roots, &short_path(&source.path, &source.home));
    text + "\n"
}

/// Where no repo was found: each folder with its depth, and the config file.
pub(crate) fn no_repos(roots: impl Iterator<Item = (Clean, u8)>, config: &Clean) -> String {
    let place = |(path, depth)| {
        let levels = if depth == 1 { "level" } else { "levels" };
        format!("{path}, {depth} {levels} deep")
    };
    let places: Vec<_> = roots.map(place).collect();
    let under = if places.is_empty() {
        String::new()
    } else {
        format!(" under {}", places.join(", or "))
    };
    format!("No repos found{under}. Check roots and depth in {config}")
}

/// A path with `~` for the home folder.
pub(crate) fn short_path(path: &Path, home: &Path) -> Clean {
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
    use crate::config::Root;

    /// What the arguments ask for, in words.
    fn describe(cli: &Cli) -> String {
        let (verb, names): (_, &[String]) = match &cli.command {
            None if cli.words.is_empty() => ("tui", &[]),
            None => ("words", &cli.words),
            Some(CliCommand::Status { .. }) => ("status", &[]),
            Some(CliCommand::Summary) => ("summary", &[]),
            Some(CliCommand::Pull { repos }) => ("pull", repos),
            Some(CliCommand::Push { repos }) => ("push", repos),
            Some(CliCommand::Completions { shell: Shell::Bash }) => ("completions bash", &[]),
            Some(CliCommand::Completions { shell: Shell::Fish }) => ("completions fish", &[]),
            Some(CliCommand::Completions { shell: Shell::Zsh }) => ("completions zsh", &[]),
            Some(CliCommand::Names) => ("__names", &[]),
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
    fn config_goes_before_or_after_every_command() {
        for (words, want) in [
            ("", "tui"),
            ("status", "status"),
            ("status --fetch", "status"),
            ("summary", "summary"),
            ("pull api", "pull api"),
            ("push api web", "push api web"),
            ("completions bash", "completions bash"),
            ("completions fish", "completions fish"),
            ("completions zsh", "completions zsh"),
        ] {
            for line in [
                format!("--config c {words}"),
                format!("{words} --config c"),
                format!("--config=c {words}"),
            ] {
                let cli =
                    Cli::try_parse_from(std::iter::once("outbox").chain(line.split_whitespace()))
                        .unwrap();
                assert_eq!(
                    (describe(&cli).as_str(), cli.config.as_deref()),
                    (want, Some(Path::new("c"))),
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn only_yes_and_enter_is_a_yes() {
        for typed in ["y\n", "Y\n", "yes\n", "YeS\r", " y \n"] {
            assert!(is_yes(typed.as_bytes()), "{typed:?}");
        }
        for typed in [
            "",
            "\n",
            "y",
            "yes",
            "n\n",
            "ye\n",
            "yy\n",
            "y y\n",
            "y\t",
            "y\u{3}",
            "\u{ff59}\n",
        ] {
            assert!(!is_yes(typed.as_bytes()), "{typed:?}");
        }
    }

    #[test]
    fn the_total_names_every_kind_of_end() {
        let mut counts = BTreeMap::new();
        for outcome in [
            Outcome::NotStarted,
            Outcome::Changed,
            Outcome::FetchFailed,
            Outcome::PullFailed,
            Outcome::PushFailed,
            Outcome::Unknown,
            Outcome::UpToDate,
            Outcome::Pulled(5),
            Outcome::AlreadyPushed,
            Outcome::Pushed(5),
            Outcome::Pushed(1),
        ] {
            *counts.entry(in_total(&outcome)).or_default() += 1;
        }
        let want = "2 pushed, 1 already pushed, 1 pulled, 1 up to date, \
                    1 unknown, 3 failed, 1 skipped, 1 not started.\n";
        assert_eq!(total(&counts), want);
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
