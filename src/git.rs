//! The one place that runs git: its environment, its session, its time limit,
//! and how it is stopped.

use std::ffi::OsString;
use std::io::{Error, ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

/// How long a fetch may take.
pub const FETCH_LIMIT: Duration = Duration::from_secs(120);
/// How long a stopped command gets to end by itself before it is killed.
pub const KILL_AFTER: Duration = Duration::from_secs(2);
/// How long to wait for output that git's leftover children keep open.
pub const PIPE_GRACE: Duration = Duration::from_millis(500);

/// The longest wait between two looks at a running command.
const POLL: Duration = Duration::from_millis(10);
/// The first such wait. Short, because one row of the table takes about ten
/// gits, one after another, and every wait past the end of one adds up.
const FIRST_POLL: Duration = Duration::from_millis(1);
/// The exit code reported for a command that a signal ended.
const ENDED_BY_SIGNAL: i32 = -1;
const READ_CHUNK_BYTES: usize = 8 * 1024;

/// Lengths of a full commit id: SHA-1 and SHA-256.
const COMMIT_ID_LENGTHS: [usize; 2] = [40, 64];
const SHORT_ID_LENGTH: usize = 7;

/// Variables that would point git at another repo or change its settings, as
/// they do when a git alias or hook starts this tool.
const REMOVED_VARIABLES: [&str; 14] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
];

/// Variables that keep git from asking questions or taking optional locks.
const SET_VARIABLES: [(&str, &str); 4] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
    ("GIT_OPTIONAL_LOCKS", "0"),
];

/// Held while a git or the link opener is started, so that only one starts at
/// a time.
///
/// Works around the standard library on macOS, which has no `pipe2`: it opens a
/// pipe and marks it close-on-exec in two steps. A git started by another
/// thread in between inherits the pipe and keeps it open for its whole life,
/// and `spawn` or the wait for output here would then last as long as that git.
/// The two steps are in its `library/std/src/sys/pipe/unix.rs`.
pub(crate) static STARTING: Mutex<()> = Mutex::new(());

/// A full commit id: 40 or 64 lowercase hex characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CommitId(String);

impl CommitId {
    /// Accepts a full id and nothing else.
    pub fn parse(text: &str) -> Option<Self> {
        let is_hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        (COMMIT_ID_LENGTHS.contains(&text.len()) && text.bytes().all(is_hex))
            .then(|| Self(text.to_owned()))
    }

    /// The full id.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first 7 characters.
    pub fn short(&self) -> &str {
        &self.0[..SHORT_ID_LENGTH]
    }
}

/// How urgently work should stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StopLevel {
    /// Keep going.
    Run,
    /// Finish the current action, then start no more.
    AfterCurrent,
    /// End the current action too.
    Now,
}

/// A shared stop request. Clones share one level.
#[derive(Clone, Debug, Default)]
pub struct Stop {
    /// A `StopLevel` as a number. It only ever goes up.
    level: Arc<AtomicU8>,
    eager: bool,
}

impl Stop {
    /// First call asks for `AfterCurrent`, the next for `Now`.
    pub fn request(&self) {
        let first = self.level.compare_exchange(
            StopLevel::Run as u8,
            StopLevel::AfterCurrent as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        if first.is_err() {
            self.now();
        }
    }

    /// Asks for `Now` at once.
    pub fn now(&self) {
        self.level.fetch_max(StopLevel::Now as u8, Ordering::SeqCst);
    }

    /// The level asked for so far.
    pub fn level(&self) -> StopLevel {
        let level = self.level.load(Ordering::SeqCst);
        if level == StopLevel::Run as u8 {
            StopLevel::Run
        } else if level == StopLevel::AfterCurrent as u8 && !self.eager {
            StopLevel::AfterCurrent
        } else {
            StopLevel::Now
        }
    }

    /// A view of the same request that reads any stop as `Now`.
    pub fn eager(&self) -> Stop {
        Stop {
            level: Arc::clone(&self.level),
            eager: true,
        }
    }

    /// Ctrl+C calls `request()`; TERM and HUP call `now()`.
    pub fn listen(&self) -> std::io::Result<()> {
        let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
        let stop = self.clone();
        thread::Builder::new().spawn(move || {
            for signal in signals.forever() {
                if signal == SIGINT {
                    stop.request();
                } else {
                    stop.now();
                }
            }
        })?;
        Ok(())
    }
}

/// How a command ended.
///
/// A command that was stopped or timed out may already have done its work: a
/// push can reach the remote just before it is ended. Neither value means that
/// nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// By itself, with this exit code, or -1 if a signal ended it. A command
    /// that still finished with success while it was being ended counts too.
    Exited(i32),
    /// It ran past its time limit and was stopped.
    TimedOut,
    /// A stop request ended it, or kept it from starting.
    Stopped,
}

/// What a git command printed and how it ended.
#[derive(Debug)]
pub struct GitOutput {
    /// How it ended.
    pub end: End,
    /// Its standard output. Untrusted text.
    pub stdout: Vec<u8>,
    /// Its standard error. Untrusted text.
    pub stderr: Vec<u8>,
}

impl GitOutput {
    /// Whether git ended by itself and reported success.
    pub fn ok(&self) -> bool {
        self.end == End::Exited(0)
    }

    fn never_started(end: End) -> Self {
        Self {
            end,
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }
}

/// Runs git, with extra environment variables in tests.
#[derive(Clone, Debug, Default)]
pub struct Git {
    env: Vec<(OsString, OsString)>,
    stops: Vec<Stop>,
}

impl Git {
    /// A `Git` that sets these variables on every command.
    pub fn with_env(env: Vec<(OsString, OsString)>) -> Self {
        Self {
            env,
            stops: Vec::new(),
        }
    }

    /// A copy that also ends its commands, and starts no more, once `stop`
    /// reads `Now`.
    pub fn ending_with(&self, stop: &Stop) -> Git {
        let mut git = self.clone();
        git.stops.push(stop.clone());
        git
    }

    /// A copy that also sets this variable on every command.
    pub(crate) fn setting(&self, name: &str, value: &str) -> Git {
        let mut git = self.clone();
        git.env.push((name.into(), value.into()));
        git
    }

    /// Whether any of its stops reads `Now`.
    pub fn stopped(&self) -> bool {
        self.stops.iter().any(|stop| stop.level() == StopLevel::Now)
    }

    /// Run git in `dir` and wait for it. An error means git could not be
    /// started or watched; a git that ran and failed is a `GitOutput`. The time
    /// limit includes any wait for other gits to start.
    ///
    /// A folder whose real parent path contains `:` is refused with
    /// `InvalidInput`, because git could not be kept inside it.
    pub fn run(
        &self,
        dir: &Path,
        args: &[&str],
        limit: Option<Duration>,
    ) -> std::io::Result<GitOutput> {
        // Also checked before the start below. Here it comes ahead of any
        // complaint about the folder.
        if self.stopped() {
            return Ok(GitOutput::never_started(End::Stopped));
        }
        let started = Instant::now();
        let mut command = self.command(dir, args)?;
        let mut child = {
            let _starting = match self.wait_to_start(started, limit) {
                Ok(guard) => guard,
                Err(end) => return Ok(GitOutput::never_started(end)),
            };
            command.spawn()?
        };
        let readers = Reader::start(child.stdout.take())
            .and_then(|stdout| Ok((stdout, Reader::start(child.stderr.take())?)));
        let (stdout, stderr) = match readers {
            Ok(readers) => readers,
            Err(error) => {
                // The first error is the one to report.
                let _ = stop_group(&mut child);
                return Err(error);
            }
        };
        let end = self.watch(&mut child, started, limit)?;
        // The group is not signalled when git ends by itself: git's credential
        // cache daemon lives in it and is meant to outlive the command.
        let deadline = Instant::now() + PIPE_GRACE;
        Ok(GitOutput {
            end,
            stdout: stdout.finish(deadline),
            stderr: stderr.finish(deadline),
        })
    }

    /// Take the turn to start a git, or say why there is no longer a reason to.
    fn wait_to_start(
        &self,
        started: Instant,
        limit: Option<Duration>,
    ) -> Result<MutexGuard<'static, ()>, End> {
        let mut pause = Pause::default();
        loop {
            let turn = match STARTING.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            // After the try, so that a turn is never used without a fresh look.
            if let Some(end) = self.cut_short(started, limit) {
                return Err(end);
            }
            if let Some(guard) = turn {
                return Ok(guard);
            }
            pause.sleep();
        }
    }

    /// Why a command that began at `started` should end now, if it should.
    fn cut_short(&self, started: Instant, limit: Option<Duration>) -> Option<End> {
        if self.stopped() {
            Some(End::Stopped)
        } else if limit.is_some_and(|limit| started.elapsed() >= limit) {
            Some(End::TimedOut)
        } else {
            None
        }
    }

    fn command(&self, dir: &Path, args: &[&str]) -> std::io::Result<Command> {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args(["-c", "core.askPass="])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in REMOVED_VARIABLES {
            command.env_remove(name);
        }
        command.envs(SET_VARIABLES);
        // Git compares this with the real path of the folder it is in, so the
        // parent has to be the real one too, not the parent of a symlink.
        let real_dir = dir.canonicalize();
        if let Some(parent) = real_dir.as_deref().unwrap_or(dir).parent() {
            // The variable is a list separated by colons, with no way to quote one.
            if parent.as_os_str().as_bytes().contains(&b':') {
                let problem = format!(
                    "cannot run git in {}: the path of its parent folder contains \":\"",
                    dir.display()
                );
                return Err(Error::new(ErrorKind::InvalidInput, problem));
            }
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        command.envs(self.env.iter().map(|(name, value)| (name, value)));
        own_session(&mut command);
        Ok(command)
    }

    /// Wait for the child to end, or end it. An error comes from the wait
    /// itself: the child can no longer be waited for, so its id may belong to
    /// something else by now, and nothing may be signalled after it.
    fn watch(
        &self,
        child: &mut Child,
        started: Instant,
        limit: Option<Duration>,
    ) -> std::io::Result<End> {
        let mut pause = Pause::default();
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(exited(status));
            }
            if let Some(end) = self.cut_short(started, limit) {
                let status = stop_group(child)?;
                return Ok(if status.success() {
                    exited(status)
                } else {
                    end
                });
            }
            pause.sleep();
        }
    }
}

/// The waits between looks at something: `FIRST_POLL`, then twice as long each
/// time, up to `POLL`.
struct Pause(Duration);

impl Default for Pause {
    fn default() -> Self {
        Self(FIRST_POLL)
    }
}

impl Pause {
    fn sleep(&mut self) {
        thread::sleep(self.0);
        self.0 = (self.0 * 2).min(POLL);
    }
}

fn exited(status: ExitStatus) -> End {
    End::Exited(status.code().unwrap_or(ENDED_BY_SIGNAL))
}

/// Start this command in its own session, away from the terminal. The crate's
/// only `unsafe`.
///
/// The child's id is then also its process group's id.
pub fn own_session(command: &mut Command) {
    // SAFETY: the closure runs in the child between fork and exec, where only
    // async-signal-safe calls are allowed. It makes one system call, setsid,
    // which is on that list, and turns its error number into an `io::Error`,
    // which neither allocates nor takes a lock.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            Ok(())
        });
    }
}

/// End everything in the child's group and reap the child: TERM first, then
/// KILL for whatever is left after `KILL_AFTER`. Returns how the child ended.
///
/// The child must not have been reaped yet, and is reaped here only after the
/// last signal. Until then its id, which is also the group's, cannot be given
/// to a new process, so a signal cannot reach a stranger. The cost is on Linux,
/// where a dead, unreaped child still counts as a member: every stop there
/// lasts the full `KILL_AFTER`.
fn stop_group(child: &mut Child) -> std::io::Result<ExitStatus> {
    let group = Pid::from_child(child);
    // Signals can fail only because the group is already gone.
    let _ = kill_process_group(group, Signal::TERM);
    let deadline = Instant::now() + KILL_AFTER;
    loop {
        // Any error means nothing in the group is alive: macOS answers EPERM
        // for a group of dead processes.
        if test_kill_process_group(group).is_err() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = kill_process_group(group, Signal::KILL);
            break;
        }
        thread::sleep(POLL);
    }
    child.wait()
}

/// Reads one pipe on its own thread, so that a pipe someone keeps open cannot
/// hold up the caller.
struct Reader {
    /// `None` once the caller has taken the output. Later bytes are dropped.
    buffer: Arc<Mutex<Option<Vec<u8>>>>,
    /// Never gets a message. The thread closes it when it ends. `None` if there
    /// was no pipe to read.
    ended: Option<Receiver<()>>,
}

impl Reader {
    fn start(pipe: Option<impl Read + Send + 'static>) -> std::io::Result<Self> {
        let buffer = Arc::new(Mutex::new(Some(Vec::new())));
        let shared = Arc::clone(&buffer);
        let read = |pipe| {
            let (sender, ended) = mpsc::channel();
            thread::Builder::new().spawn(move || {
                read_into(pipe, &shared);
                drop(sender);
            })?;
            Ok::<_, Error>(ended)
        };
        let ended = pipe.map(read).transpose()?;
        Ok(Self { buffer, ended })
    }

    /// What arrived by the end of the pipe or by the deadline. After the
    /// deadline the thread stays behind, still emptying the pipe, so whoever
    /// holds the other end is not disturbed.
    fn finish(self, deadline: Instant) -> Vec<u8> {
        if let Some(ended) = &self.ended {
            // Both outcomes lead on: the thread has ended, or time is up.
            let _ = ended.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
        lock(&self.buffer).take().unwrap_or_default()
    }
}

fn read_into(mut pipe: impl Read, buffer: &Mutex<Option<Vec<u8>>>) {
    let mut chunk = [0; READ_CHUNK_BYTES];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => return,
            Ok(count) => {
                if let Some(bytes) = lock(buffer).as_mut() {
                    bytes.extend_from_slice(&chunk[..count]);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// The data stays usable if another thread panicked while holding the lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn a_git_waiting_to_start_can_be_stopped_or_time_out() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().as_os_str();
        let git = Git::with_env(vec![
            ("HOME".into(), home.into()),
            ("GIT_CONFIG_GLOBAL".into(), dir.path().join("none").into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_ALLOW_PROTOCOL".into(), "file".into()),
        ]);
        let stop = Stop::default();
        let short = Some(Duration::from_millis(50));
        let cases = [
            (git.ending_with(&stop), None, End::Stopped),
            (git, short, End::TimedOut),
        ];

        let starting = lock(&STARTING);
        for (git, limit, expected) in cases {
            let (sender, receiver) = mpsc::channel();
            let path = dir.path().to_owned();
            thread::spawn(move || sender.send(git.run(&path, &["init", "-q", "made"], limit)));
            thread::sleep(POLL * 3);
            stop.now();
            let out = receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("still waiting to start");
            assert_eq!(out.unwrap().end, expected);
        }
        drop(starting);
        assert!(!dir.path().join("made").exists());
    }

    #[test]
    fn a_commit_id_is_a_full_lowercase_hash() {
        for length in COMMIT_ID_LENGTHS {
            let text = "0123456789abcdef".repeat(4)[..length].to_owned();
            let id = CommitId::parse(&text).unwrap();
            assert_eq!((id.as_str(), id.short()), (text.as_str(), "0123456"));
        }
        let refused = ["", "0123456", "HEAD", &"A".repeat(40), &"g".repeat(40)];
        for text in refused {
            assert_eq!(CommitId::parse(text), None, "{text}");
        }
    }
}
