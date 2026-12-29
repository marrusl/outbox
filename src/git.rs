//! The one place that runs git: its environment, its session, its time limit,
//! and how it is stopped.

use std::ffi::{OsStr, OsString};
use std::io::{Error, ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, TryLockError,
};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::platform::GIT_LAUNCHER;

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

/// The program to run, found on the `PATH`.
const GIT: &str = "git";
/// The bits that let someone run a file.
const EXECUTABLE: u32 = 0o111;

/// The git that Apple's launcher starts, or None if it could not be found.
/// Empty until it was looked for, which happens once.
static REAL_GIT: OnceLock<Option<PathBuf>> = OnceLock::new();
/// Held by the one thread that looks for it.
static LOOKING: Mutex<()> = Mutex::new(());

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
    /// Whether the git work is over, so that any signal ends the program. Every
    /// git with this stop holds it for reading until it has ended, so it cannot
    /// be set while one runs, and no git starts once it is set.
    over: Arc<RwLock<bool>>,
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
            over: Arc::clone(&self.over),
        }
    }

    /// Says that the git work is over and only printing is left. From now on a
    /// signal that `listen` hears ends the program at once, even while a write
    /// waits for its reader.
    ///
    /// Waits for any git with this stop to end, and none starts afterwards. Look
    /// at the level after this call, not before: a signal is then either seen
    /// there or ends the program.
    pub fn exit_on_signal(&self) {
        // By trying, not by waiting in line: the listening thread and new gits
        // would then wait behind this, and a second Ctrl+C would go unheard.
        let mut over = loop {
            match self.over.try_write() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(TryLockError::WouldBlock) => thread::sleep(POLL),
            }
        };
        *over = true;
    }

    /// While this is held, no signal ends the program from the listening thread,
    /// which would skip every cleanup. Whoever holds it has to look at the level
    /// often, and must not call `exit_on_signal`, which would wait for ever.
    ///
    /// None if the git work is over or a signal is ending the program already.
    pub(crate) fn hold(&self) -> Option<impl Drop + '_> {
        self.git_may_run()
    }

    /// Permission to run a git, held for as long as it runs. None once the git
    /// work is over.
    fn git_may_run(&self) -> Option<RwLockReadGuard<'_, bool>> {
        // It is locked for writing only while it is being set, or while a signal
        // ends the program.
        let guard = match self.over.try_read() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        (!*guard).then_some(guard)
    }

    /// Ctrl+C calls `request()`; TERM and HUP call `now()`. After
    /// `exit_on_signal`, each of them ends the program with this code. So does
    /// one that comes when the level is `Now` already, unless a git runs, which
    /// has to be ended first, or something has a `hold`.
    pub fn listen(&self, code: u8) -> std::io::Result<()> {
        let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
        let stop = self.clone();
        thread::Builder::new().spawn(move || {
            for signal in signals.forever() {
                let repeated = stop.level() == StopLevel::Now;
                if signal == SIGINT {
                    stop.request();
                } else {
                    stop.now();
                }
                // After the level is set, which `exit_on_signal` relies on.
                let over = *stop.over.read().unwrap_or_else(PoisonError::into_inner);
                // Only when repeated, because a git that wants to start would
                // take the lock for the end of the work.
                let idle = repeated.then(|| stop.over.try_write());
                // Held until the program is gone, so that no git starts.
                let idle = idle.filter(|lock| !matches!(lock, Err(TryLockError::WouldBlock)));
                if over || idle.is_some() {
                    // Without the usual cleanup, which could wait for the very
                    // write that is stuck.
                    signal_hook::low_level::exit(code.into());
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
    skips_launcher: bool,
    /// Stands for the git behind the launcher, on any machine.
    #[cfg(test)]
    looked_up: Option<PathBuf>,
}

impl Git {
    /// A `Git` that sets these variables on every command.
    pub fn with_env(env: Vec<(OsString, OsString)>) -> Self {
        Self {
            env,
            ..Self::default()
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

    /// A copy that starts the real git itself where `git` is Apple's launcher.
    /// Only for local reads: a hook that a fetch, merge or push runs may rely
    /// on what the launcher sets.
    pub(crate) fn skipping_launcher(&self) -> Git {
        let mut git = self.clone();
        git.skips_launcher = true;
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
        let program = self.program(limit);
        // Until this returns, which is after git has ended, no signal can end
        // the program from the listening thread.
        let permits: Option<Vec<_>> = self.stops.iter().map(Stop::git_may_run).collect();
        let Some(_permits) = permits else {
            return Ok(GitOutput::never_started(End::Stopped));
        };
        let mut command = self.command(&program, dir, args)?;
        let mut child = {
            let _starting = match self.wait_to_start(started, limit) {
                Ok(guard) => guard,
                Err(end) => return Ok(GitOutput::never_started(end)),
            };
            match command.spawn() {
                // An update of Apple's tools can move the git that was looked
                // up. The launcher knows where it is now.
                Err(error) if error.kind() == ErrorKind::NotFound && program != Path::new(GIT) => {
                    self.command(Path::new(GIT), dir, args)?.spawn()?
                }
                started => started?,
            }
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

    /// What to run as git.
    fn program(&self, limit: Option<Duration>) -> PathBuf {
        if !self.skips_launcher {
            return GIT.into();
        }
        #[cfg(test)]
        if let Some(path) = &self.looked_up {
            return path.clone();
        }
        let launcher = GIT_LAUNCHER.map(Path::new);
        choose_program(self.first_on_path().as_deref(), launcher, || {
            self.real_git(limit)
        })
    }

    /// The `git` that would be run, going by the `PATH` it would be run with.
    fn first_on_path(&self) -> Option<PathBuf> {
        let own = self.env.iter().rev().find(|(name, _)| name == "PATH");
        let path = own.map_or_else(|| std::env::var_os("PATH"), |(_, path)| Some(path.clone()))?;
        std::env::split_paths(&path)
            .map(|folder| folder.join(GIT))
            .find(|file| is_executable(file))
    }

    /// The git behind the launcher. None if it was not found, or while another
    /// thread looks for it: the launcher does the same work in the meantime,
    /// and nobody waits where a stop would not be noticed.
    fn real_git(&self, limit: Option<Duration>) -> Option<PathBuf> {
        if let Some(found) = REAL_GIT.get() {
            return found.clone();
        }
        let _looking = LOOKING.try_lock().ok()?;
        // Another thread may have found it just before this one took its turn.
        if let Some(found) = REAL_GIT.get() {
            return found.clone();
        }
        // An empty value counts as none. Any other would be printed back.
        let mut plain = self.setting("GIT_EXEC_PATH", "");
        plain.skips_launcher = false;
        let out = plain.run(Path::new("/"), &["--exec-path"], limit);
        if matches!(&out, Ok(out) if out.end == End::Stopped) {
            // This says nothing about the launcher, so a later read may look.
            return None;
        }
        REAL_GIT.get_or_init(|| git_in_exec_path(out)).clone()
    }

    fn command(&self, program: &Path, dir: &Path, args: &[&str]) -> std::io::Result<Command> {
        let mut command = Command::new(program);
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

/// The real git in place of the launcher, if `find` has it, and `git` otherwise.
fn choose_program(
    first: Option<&Path>,
    launcher: Option<&Path>,
    find: impl FnOnce() -> Option<PathBuf>,
) -> PathBuf {
    let is_launcher = first.is_some() && first == launcher;
    is_launcher.then(find).flatten().unwrap_or(GIT.into())
}

/// The git in the folder that `git --exec-path` printed, if there is one.
fn git_in_exec_path(out: std::io::Result<GitOutput>) -> Option<PathBuf> {
    let out = out.ok().filter(GitOutput::ok)?;
    let folder = Path::new(OsStr::from_bytes(out.stdout.strip_suffix(b"\n")?));
    let git = folder.join(GIT);
    (git.is_absolute() && is_executable(&git)).then_some(git)
}

fn is_executable(file: &Path) -> bool {
    file.metadata()
        .is_ok_and(|data| data.is_file() && data.permissions().mode() & EXECUTABLE != 0)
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
    fn no_git_runs_once_a_signal_may_end_the_program() {
        let (dir, git) = reader_with("none");
        let stop = Stop::default();
        // Two views of one stop, as a batch can have.
        let git = git.ending_with(&stop).ending_with(&stop.eager());
        let (started, ended) = (dir.path().join("started"), dir.path().join("ended"));
        let script = format!(
            "alias.slow=!echo >'{}'; sleep 0.5; echo >'{}'",
            started.display(),
            ended.display()
        );
        let path = dir.path().to_owned();
        let slow = git.clone();
        let running = thread::spawn(move || slow.run(&path, &["-c", &script, "slow"], None));
        while !started.exists() {
            assert!(!running.is_finished(), "never started");
            thread::sleep(POLL);
        }
        stop.exit_on_signal();
        assert!(ended.exists(), "did not wait for the git that ran");
        assert!(running.join().unwrap().unwrap().ok());
        let late = git.run(dir.path(), &["init", "-q", "made"], None).unwrap();
        assert_eq!(late.end, End::Stopped);
        assert!(!dir.path().join("made").exists());
    }

    #[test]
    fn only_the_launcher_is_replaced() {
        let launcher = Path::new("/usr/bin/git");
        let real = || Some(PathBuf::from("/tools/git"));
        let unasked = || panic!("looked for the real git");
        let plain = Path::new("git");
        let other = Some(Path::new("/opt/bin/git"));
        assert_eq!(choose_program(other, Some(launcher), unasked), plain);
        assert_eq!(choose_program(None, Some(launcher), unasked), plain);
        assert_eq!(choose_program(Some(launcher), None, unasked), plain);
        assert_eq!(choose_program(None, None, unasked), plain);
        let found = choose_program(Some(launcher), Some(launcher), real);
        assert_eq!(found, Path::new("/tools/git"));
        let not_found = choose_program(Some(launcher), Some(launcher), || None);
        assert_eq!(not_found, plain);
    }

    #[test]
    fn the_real_git_has_to_be_there() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_str().unwrap();
        let printed = |end, stdout: &str| {
            let mut out = GitOutput::never_started(end);
            out.stdout = stdout.into();
            git_in_exec_path(Ok(out))
        };
        let good = format!("{folder}\n");
        assert_eq!(printed(End::Exited(0), &good), None, "no git there");
        let git = dir.path().join("git");
        std::fs::write(&git, "").unwrap();
        assert_eq!(printed(End::Exited(0), &good), None, "not executable");
        std::fs::set_permissions(&git, PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(printed(End::Exited(0), &good), Some(git));
        for (end, stdout) in [
            (End::Exited(1), good.as_str()),
            (End::TimedOut, &good),
            (End::Exited(0), ""),
            (End::Exited(0), "\n"),
        ] {
            assert_eq!(printed(end, stdout), None, "{end:?} {stdout:?}");
        }
        assert_eq!(git_in_exec_path(Err(ErrorKind::NotFound.into())), None);
    }

    /// A folder with one repo, and a `Git` for reads that takes this file in
    /// the folder for the git behind the launcher.
    fn reader_with(looked_up: &str) -> (tempfile::TempDir, Git) {
        let dir = tempfile::tempdir().unwrap();
        let mut git = Git::with_env(vec![
            ("HOME".into(), dir.path().into()),
            ("GIT_CONFIG_GLOBAL".into(), dir.path().join("none").into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_ALLOW_PROTOCOL".into(), "file".into()),
        ]);
        git.looked_up = Some(dir.path().join(looked_up));
        assert!(git.run(dir.path(), &["init", "-q"], None).unwrap().ok());
        (dir, crate::status::for_reading(&git))
    }

    #[test]
    fn a_read_runs_the_git_behind_the_launcher() {
        let (dir, mut git) = reader_with("real");
        // A shell writes it. If this process did, a git that another test
        // starts could hold it open, and Linux would refuse to run it.
        let script = r##"printf '#!/bin/sh\necho ran\n' >"$1" && chmod 755 "$1""##;
        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", script, "sh"])
            .arg(dir.path().join("real"));
        assert!(shell.status().unwrap().success());
        let run = |git: &Git| git.run(dir.path(), &["rev-parse", "--git-dir"], None);
        assert_eq!(run(&git).unwrap().stdout, b"ran\n");
        git.skips_launcher = false;
        assert_eq!(run(&git).unwrap().stdout, b".git\n");
    }

    #[test]
    fn a_read_survives_a_git_that_moved() {
        let (dir, git) = reader_with("moved");
        let run = |git: &Git| git.run(dir.path(), &["rev-parse", "--git-dir"], None);
        assert_eq!(run(&git).unwrap().stdout, b".git\n");
        let no_git = git.setting("PATH", "/nonexistent");
        assert_eq!(run(&no_git).unwrap_err().kind(), ErrorKind::NotFound);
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
