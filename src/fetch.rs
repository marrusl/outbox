//! Fetch repos from their remotes, and read many of them at once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::discover::Repo;
use crate::git::{End, FETCH_LIMIT, Git, GitOutput};
use crate::status::{RepoStatus, read, read_if_changed_within};
use crate::text::Clean;

/// How many repos are fetched or read at the same time.
pub const AT_ONCE: usize = 8;

/// A fetch over HTTP ends once it gets fewer bytes a second than this for
/// `STALL_SECONDS`. This low, because a server preparing a large answer sends
/// only a few bytes every 5 seconds.
const STALL_BYTES_PER_SECOND: &str = "1";
const STALL_SECONDS: &str = "20";
const SECONDS_PER_MINUTE: u64 = 60;

/// `RepoStatus::seen` by repo path.
pub type Seen = HashMap<PathBuf, u64>;

/// Fetch one repo if it has somewhere to fetch from, then read it.
///
/// A failed fetch is noted in `fetch_failed`, next to what the local data says.
/// So is one that a stop request ended, and then the data is from before it.
pub fn fetch_and_read(git: &Git, repo: &Repo) -> RepoStatus {
    let before = read(git, repo);
    let Some(remote) = &before.fetch_from else {
        return before;
    };
    let result = fetch(git, &repo.path, remote);
    let stopped = matches!(&result, Ok(out) if out.end == End::Stopped);
    // After a stop no git starts, so another read would only lose the counts.
    let mut status = if stopped { before } else { read(git, repo) };
    status.fetch_failed = problem(result);
    status
}

/// Read every repo from local data, keeping the order.
pub fn read_all(git: &Git, repos: &[Repo]) -> Vec<RepoStatus> {
    let (sender, receiver) = mpsc::channel();
    for_each(repos, &|index, repo| {
        // The receiver outlives every worker, so this cannot fail.
        let _ = sender.send((index, read(git, repo)));
    });
    drop(sender);
    let mut found: Vec<_> = receiver.into_iter().collect();
    found.sort_by_key(|&(index, _)| index);
    found.into_iter().map(|(_, status)| status).collect()
}

/// Run `read_if_changed_within` on every repo, calling `done` from worker threads
/// for each one that changed.
///
/// If `done` panics, so does this, as `fetch_all` does.
pub fn read_each(
    git: &Git,
    repos: &[Repo],
    seen: &Seen,
    limit: Duration,
    done: &(dyn Fn(RepoStatus) + Sync),
) {
    for_each(repos, &|_, repo| {
        let seen = seen.get(&repo.path).copied();
        if let Some(status) = read_if_changed_within(git, repo, seen, limit) {
            done(status);
        }
    });
}

/// Fetch and read every repo, calling `done` from worker threads as each finishes.
///
/// After a stop request the repos that are left are still reported, as ones that
/// could not be read, but no git is started for them. If `done` panics, so does
/// this, once the other workers have finished.
pub fn fetch_all(git: &Git, repos: &[Repo], done: &(dyn Fn(RepoStatus) + Sync)) {
    for_each(repos, &|_, repo| done(fetch_and_read(git, repo)));
}

/// Call `work` once with each repo and its index, on at most `AT_ONCE` threads.
///
/// This thread is one of them, so the work gets done even if no other can start.
fn for_each(repos: &[Repo], work: &(dyn Fn(usize, &Repo) + Sync)) {
    let next = AtomicUsize::new(0);
    let take_turns = || {
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(repo) = repos.get(index) else {
                return;
            };
            work(index, repo);
        }
    };
    thread::scope(|scope| {
        for _ in 1..repos.len().min(AT_ONCE) {
            // Unlike `Scope::spawn`, this does not panic without room for a thread.
            if thread::Builder::new()
                .spawn_scoped(scope, take_turns)
                .is_err()
            {
                break;
            }
        }
        take_turns();
    });
}

/// Fetch from this remote, with the time limits every fetch has.
///
/// `git` must not have the settings of a read, which would keep a partial clone
/// from getting what it needs.
pub(crate) fn fetch(git: &Git, dir: &Path, remote: &str) -> std::io::Result<GitOutput> {
    fetch_within(git, dir, remote, STALL_SECONDS, FETCH_LIMIT)
}

/// `fetch` with other limits, for tests.
fn fetch_within(
    git: &Git,
    dir: &Path,
    remote: &str,
    stall_seconds: &str,
    limit: Duration,
) -> std::io::Result<GitOutput> {
    // As variables, because these win over any config. In a config, a setting for
    // one address wins over a general one, even one given with `-c`.
    git.setting("GIT_HTTP_LOW_SPEED_LIMIT", STALL_BYTES_PER_SECOND)
        .setting("GIT_HTTP_LOW_SPEED_TIME", stall_seconds)
        .run(dir, &fetch_args(remote), Some(limit))
}

/// The arguments that fetch from this remote.
///
/// `remote` cannot be taken for an option: `git remote get-url` refuses a name
/// that begins with `-`, so `read` never gives one.
fn fetch_args(remote: &str) -> [&str; 6] {
    [
        "fetch",
        "--no-recurse-submodules",
        // A `git pull` running in the same repo reads that file.
        "--no-write-fetch-head",
        // Keeps git's cleanup from starting.
        "--no-auto-maintenance",
        // Wins over the person's own config, where pruning can delete a tag that
        // was never pushed. Tags are only pruned along with the rest, so this
        // covers `pruneTags` too.
        "--no-prune",
        remote,
    ]
}

/// Why a fetch failed, in at least one line. None if it did not.
fn problem(result: std::io::Result<GitOutput>) -> Option<Vec<Clean>> {
    let out = match result {
        Ok(out) if out.ok() => return None,
        Ok(out) => out,
        Err(error) => return Some(vec![Clean::new(&format!("Could not start git: {error}"))]),
    };
    let mut lines = Clean::lines(&out.stderr);
    match out.end {
        End::TimedOut => {
            let minutes = FETCH_LIMIT.as_secs() / SECONDS_PER_MINUTE;
            lines.push(Clean::new(&format!("Stopped after {minutes} minutes.")));
        }
        End::Stopped => lines.push(Clean::new("Stopped before git was done.")),
        End::Exited(code) if lines.is_empty() => {
            lines.push(Clean::new(&format!("git failed with exit code {code}.")));
        }
        End::Exited(_) => {}
    }
    Some(lines)
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};
    use std::net::TcpListener;
    use std::process::Command;

    use super::*;

    /// Tells `fetch_from_a_silent_server` which repo to fetch.
    const HELPER_DIR: &str = "OUTBOX_TEST_DIR";

    #[test]
    fn the_fetch_command() {
        assert_eq!(
            fetch_args("origin"),
            [
                "fetch",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                "--no-prune",
                "origin"
            ]
        );
    }

    #[test]
    fn no_other_setting_turns_the_stall_limit_off() {
        let dir = tempfile::tempdir().unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap(); // accepts, never answers
        let host = format!("http://{}", server.local_addr().unwrap());
        let config = dir.path().join("gitconfig");
        // The settings for one address win over general ones, even over `-c`.
        let text = format!(
            "[remote \"origin\"]\n\turl = {host}/x.git\n\
             [http]\n\tproxy =\n\
             [http \"{host}\"]\n\tlowSpeedLimit = 0\n\tlowSpeedTime = 1000\n"
        );
        std::fs::write(&config, text).unwrap();
        let env = [
            ("HOME", dir.path().as_os_str()),
            ("GIT_CONFIG_GLOBAL", config.as_os_str()),
            ("GIT_CONFIG_NOSYSTEM", "1".as_ref()),
            ("GIT_ALLOW_PROTOCOL", "http".as_ref()),
        ];
        let own = env.map(|(name, value)| (name.into(), value.into()));
        let made = Git::with_env(own.into()).run(dir.path(), &["init", "-q"], None);
        assert!(made.unwrap().ok());
        // Git has to inherit the last two, so a helper process gets them.
        let helper = "fetch::tests::fetch_from_a_silent_server";
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture", helper])
            .envs(env)
            .env(HELPER_DIR, dir.path())
            .env("GIT_HTTP_LOW_SPEED_LIMIT", "0")
            .env("GIT_HTTP_LOW_SPEED_TIME", "1000")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("1 passed"), "{out:?}");
    }

    #[test]
    #[ignore = "a helper process for no_other_setting_turns_the_stall_limit_off"]
    fn fetch_from_a_silent_server() {
        let dir = std::env::var_os(HELPER_DIR).expect("only another test runs this");
        let limit = Duration::from_secs(10);
        let out = fetch_within(&Git::default(), dir.as_ref(), "origin", "1", limit).unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.end, End::Exited(128), "{text}");
        assert!(text.contains("too slow"), "{text}");
    }

    #[test]
    fn a_failed_fetch_always_says_why() {
        let out = |end, stderr: &str| {
            Ok(GitOutput {
                end,
                stdout: Vec::new(),
                stderr: stderr.into(),
            })
        };
        let cases = [
            (out(End::Exited(0), "From x\n"), None),
            (out(End::Exited(1), "a\x1b[1m\nb\n"), Some("a[1m|b")),
            (
                out(End::Exited(128), ""),
                Some("git failed with exit code 128."),
            ),
            (
                out(End::TimedOut, "slow\n"),
                Some("slow|Stopped after 2 minutes."),
            ),
            (out(End::Stopped, ""), Some("Stopped before git was done.")),
            (
                Err(Error::new(ErrorKind::NotFound, "no such file")),
                Some("Could not start git: no such file"),
            ),
        ];
        for (result, expected) in cases {
            let lines = problem(result);
            let text = lines.map(|lines| {
                let lines: Vec<_> = lines.iter().map(Clean::as_str).collect();
                lines.join("|")
            });
            assert_eq!(text.as_deref(), expected);
        }
    }
}
