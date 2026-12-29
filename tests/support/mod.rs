//! Throwaway repos for the tests. Nothing here reaches a real repo or remote.

// Each test binary uses only part of this file.
#![allow(dead_code)]

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use outbox::config::Source;
use outbox::discover::Repo;
use outbox::git::{CommitId, Git, own_session};
use outbox::text::Clean;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use rustix::process::{Pid, Signal, kill_process};
use rustix::termios::{
    OptionalActions, SpecialCodeIndex, Winsize, tcgetattr, tcsetattr, tcsetwinsize,
};

/// Git settings for every test. No upkeep, so git leaves no process behind.
const GIT_CONFIG: &str = "\
[user]
\tname = Example
\temail = example@example.invalid
[gc]
\tauto = 0
[maintenance]
\tauto = false
";

/// How long a terminal test waits for a text or an exit before it fails.
const TERM_WAIT: Duration = Duration::from_secs(10);
const TERM_POLL: Duration = Duration::from_millis(10);

/// A temporary folder that holds repos, their bare remotes and a home folder.
/// It is deleted when dropped.
pub struct World {
    dir: tempfile::TempDir,
}

impl World {
    /// An empty world with its own git settings.
    pub fn new() -> Self {
        let world = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(world.home()).unwrap();
        std::fs::write(world.git_config(), GIT_CONFIG).unwrap();
        world
    }

    /// The temporary folder with symlinks resolved (macOS's is behind one).
    pub fn path(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    /// The variables that keep git away from the real home folder and network.
    pub fn env(&self) -> Vec<(OsString, OsString)> {
        vec![
            ("HOME".into(), self.home().into()),
            ("XDG_CONFIG_HOME".into(), OsString::new()),
            ("GIT_CONFIG_GLOBAL".into(), self.git_config().into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_ALLOW_PROTOCOL".into(), "file".into()),
        ]
    }

    /// A `Git` that uses this world's variables.
    pub fn git(&self) -> Git {
        Git::with_env(self.env())
    }

    /// Run git, panic on failure, return trimmed output.
    pub fn sh(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git().run(dir, args, None).unwrap();
        assert!(
            out.ok(),
            "git {args:?}: {:?}: {}",
            out.end,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// work/<name>, on main, with one commit pushed to remotes/example/<name>.git.
    /// The commit holds one file, `base`.
    pub fn repo(&self, name: &str) -> PathBuf {
        let repo = self.path().join("work").join(name);
        let remote = self.remote(name);
        let (repo_arg, remote_arg) = (repo.to_str().unwrap(), remote.to_str().unwrap());
        let root = self.path();
        self.sh(&root, &["init", "-q", "--bare", "-b", "main", remote_arg]);
        self.sh(&root, &["init", "-q", "-b", "main", repo_arg]);
        self.sh(&repo, &["remote", "add", "origin", remote_arg]);
        std::fs::write(repo.join("base"), "base\n").unwrap();
        self.sh(&repo, &["add", "base"]);
        self.commit(&repo, "one");
        self.sh(&repo, &["push", "-q", "-u", "origin", "main"]);
        repo
    }

    /// Add an empty commit to the current branch.
    pub fn commit(&self, repo: &Path, subject: &str) -> CommitId {
        self.sh(repo, &["commit", "-q", "--allow-empty", "-m", subject]);
        CommitId::parse(&self.sh(repo, &["rev-parse", "HEAD"])).unwrap()
    }

    /// The bare remote's commit for a branch, or "" if it has none.
    pub fn remote_tip(&self, name: &str, branch: &str) -> String {
        let full_ref = format!("refs/heads/{branch}");
        self.sh(
            &self.remote(name),
            &["for-each-ref", "--format=%(objectname)", &full_ref],
        )
    }

    /// Write an executable .git/hooks/<name>.
    pub fn hook(&self, repo: &Path, name: &str, script: &str) {
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        executable(&hooks.join(name), &format!("#!/bin/sh\n{script}\n"));
    }

    /// Write a config whose text may use `{w}` for the world's folder; return its path.
    pub fn config(&self, text: &str) -> PathBuf {
        let path = self.path().join("config.toml");
        let text = text.replace("{w}", self.path().to_str().unwrap());
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Where the config is that `config` writes.
    pub fn source(&self) -> Source {
        Source {
            path: self.path().join("config.toml"),
            home: self.home(),
        }
    }

    /// Write a config with every repo under `work`, and a rule that this one is
    /// never pushed.
    pub fn never_push(&self, name: &str) {
        self.config(&format!(
            "roots = [\"{{w}}/work\"]\n[[rule]]\npath = \"{{w}}/work/{name}\"\npush = false\n"
        ));
    }

    /// The binary with this world's environment and no terminal, not yet started.
    /// It gets no config here, and a debug build refuses to run without one.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_outbox"));
        command
            .args(args)
            .envs(self.env())
            .current_dir(self.path())
            .stdin(Stdio::null());
        own_session(&mut command);
        command
    }

    /// Run the binary with this world's environment and no terminal.
    pub fn outbox(&self, args: &[&str]) -> std::process::Output {
        self.command(args).output().unwrap()
    }

    fn home(&self) -> PathBuf {
        self.path().join("home")
    }

    fn git_config(&self) -> PathBuf {
        self.home().join("gitconfig")
    }

    fn remote(&self, name: &str) -> PathBuf {
        self.path()
            .join("remotes/example")
            .join(format!("{name}.git"))
    }
}

/// The repo at this path, as `discover` would list it with no rule against it.
pub fn repo_at(path: &Path) -> Repo {
    Repo {
        path: path.to_owned(),
        label: Clean::new(&path.file_name().unwrap().to_string_lossy()),
        may_push: true,
        missing: false,
    }
}

/// A repo whose remote is one commit ahead. That commit changes `file`, and
/// nothing on the local side knows of it.
pub fn behind(w: &World, name: &str, file: &str) -> PathBuf {
    let repo = w.repo(name);
    let remote = w.remote(name);
    let other = w.path().join("elsewhere").join(name);
    let (remote_arg, other_arg) = (remote.to_str().unwrap(), other.to_str().unwrap());
    w.sh(&w.path(), &["clone", "-q", remote_arg, other_arg]);
    std::fs::write(other.join(file), "theirs\n").unwrap();
    w.sh(&other, &["add", file]);
    w.commit(&other, "theirs");
    w.sh(&other, &["push", "-q"]);
    repo
}

/// Records every contact with this repo's remote, which still works.
/// Returns the number of contacts since its last call.
pub fn tripwire(w: &World, repo: &Path) -> impl Fn() -> usize {
    let log = w.path().join("contacts");
    for (key, service) in [
        ("uploadpack", "upload-pack"),
        ("receivepack", "receive-pack"),
    ] {
        w.hook(
            repo,
            key,
            &format!("echo x >> {}\nexec git {service} \"$@\"", log.display()),
        );
        let script = repo.join(".git/hooks").join(key);
        w.sh(
            repo,
            &[
                "config",
                &format!("remote.origin.{key}"),
                script.to_str().unwrap(),
            ],
        );
    }
    move || {
        let contacts = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count();
        std::fs::remove_file(&log).ok();
        contacts
    }
}

/// A git that notes every start before it runs the real one, and a function that
/// returns the starts since its last call.
pub fn counting_git(world: &World) -> (Git, impl Fn() -> usize) {
    scripted_git(world, "")
}

/// `counting_git` with a line of shell that runs before the real git.
pub fn scripted_git(world: &World, line: &str) -> (Git, impl Fn() -> usize) {
    let (git, commands) = listing_git(world, line);
    (git, move || commands().len())
}

/// `scripted_git`, but the function returns the arguments of each start.
pub fn listing_git(world: &World, line: &str) -> (Git, impl Fn() -> Vec<String>) {
    let bin = world.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = world.path().join("starts");
    let path = std::env::var("PATH").unwrap();
    let script = format!(
        "#!/bin/sh\necho \"$*\" >>'{}'\n{line}\nPATH='{path}' exec git \"$@\"\n",
        log.display()
    );
    executable(&bin.join("git"), &script);
    let mut env = world.env();
    env.push(("PATH".into(), format!("{}:{path}", bin.display()).into()));
    let commands = move || {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        std::fs::remove_file(&log).ok();
        text.lines().map(str::to_owned).collect()
    };
    (Git::with_env(env), commands)
}

/// Write an executable file.
///
/// A shell writes it, not this process. Tests run in threads, and a git that
/// another thread starts would briefly hold a copy of our open file. Linux
/// refuses to run a file that is open for writing ("Text file busy").
pub fn executable(path: &Path, text: &str) {
    let mut shell = Command::new("/bin/sh")
        .args(["-c", r#"cat >"$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = shell.stdin.take().unwrap();
    input.write_all(text.as_bytes()).unwrap();
    drop(input);
    assert!(shell.wait().unwrap().success());
}

/// A program in a real terminal.
pub struct Term {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Option<Box<dyn Write + Send>>,
    seen: Arc<Mutex<Vec<u8>>>,
    /// Ends when the terminal does, or at the next output once `closing` is set.
    reader: Option<JoinHandle<()>>,
    closing: Arc<AtomicBool>,
    /// The program's side of the terminal.
    tty: PathBuf,
    cols: u16,
    rows: u16,
}

impl Term {
    /// The binary with this world's environment, in a terminal of this size.
    /// It gets no config here, and a debug build refuses to run without one.
    pub fn outbox(
        world: &World,
        args: &[&str],
        cols: u16,
        rows: u16,
        env: &[(&str, &str)],
    ) -> Self {
        let command = [&[env!("CARGO_BIN_EXE_outbox")], args].concat();
        Self::program(world, &command, cols, rows, env)
    }

    /// Any program, such as a shell that starts the binary, in the same way.
    pub fn program(
        world: &World,
        command: &[&str],
        cols: u16,
        rows: u16,
        env: &[(&str, &str)],
    ) -> Self {
        let mut builder = CommandBuilder::new(command[0]);
        builder.args(&command[1..]);
        for (name, value) in world.env() {
            builder.env(name, value);
        }
        for (name, value) in env {
            builder.env(name, value);
        }
        builder.cwd(world.path());
        let size = PtySize {
            rows,
            cols,
            ..PtySize::default()
        };
        let pty = native_pty_system().openpty(size).unwrap();
        let tty = pty.master.tty_name().unwrap();
        let child = pty.slave.spawn_command(builder).unwrap();
        let writer = pty.master.take_writer().unwrap();
        let mut output = pty.master.try_clone_reader().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let closing = Arc::new(AtomicBool::new(false));
        let (seen_too, closing_too) = (Arc::clone(&seen), Arc::clone(&closing));
        let reader = thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(count @ 1..) = output.read(&mut chunk) {
                seen_too.lock().unwrap().extend(&chunk[..count]);
                if closing_too.load(Ordering::SeqCst) {
                    break;
                }
            }
        });
        // The rest of `pty` is dropped here. An open program's side would hide
        // the end of the program, and an open master would prevent a hang-up.
        Self {
            child,
            writer: Some(writer),
            seen,
            reader: Some(reader),
            closing,
            tty,
            cols,
            rows,
        }
    }

    /// Wait up to 10 seconds for text to appear in the raw output, or panic with what did.
    pub fn wait_for(&self, text: &str) {
        let started = Instant::now();
        while !self.raw().contains(text) {
            assert!(
                started.elapsed() < TERM_WAIT,
                "no {text:?} in: {}",
                self.raw()
            );
            thread::sleep(TERM_POLL);
        }
    }

    /// What the terminal shows now. After `resize`, right only once the program
    /// has drawn everything again.
    pub fn screen(&self) -> vt100::Screen {
        let size = |cells| NonZero::new(cells).unwrap();
        let mut parser = vt100::Parser::new(size(self.rows), size(self.cols), 0);
        parser.process(&self.seen.lock().unwrap());
        parser.screen().clone()
    }

    /// Wait up to 10 seconds for text to be on the drawn screen, or panic with what is.
    pub fn wait_screen(&self, text: &str) {
        self.wait_screen_for(text, TERM_WAIT);
    }

    /// `wait_screen` with another limit.
    pub fn wait_screen_for(&self, text: &str, limit: Duration) {
        let started = Instant::now();
        while !self.screen().contents().contains(text) {
            assert!(
                started.elapsed() < limit,
                "no {text:?} on the screen:\n{}\nraw: {:?}",
                self.screen().contents(),
                self.raw()
            );
            thread::sleep(TERM_POLL);
        }
    }

    /// Give the window another size, as dragging its edge does.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let tty = File::open(&self.tty).unwrap();
        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        (self.cols, self.rows) = (cols, rows);
        tcsetwinsize(tty, size).unwrap();
    }

    /// The program's process id.
    pub fn pid(&self) -> u32 {
        self.child.process_id().unwrap()
    }

    /// Send the program a signal. It may be gone already.
    pub fn signal(&self, signal: Signal) {
        let pid = Pid::from_raw(self.pid().try_into().unwrap()).unwrap();
        let _ = kill_process(pid, signal);
    }

    /// Type these keys.
    pub fn send(&mut self, keys: &str) {
        self.send_bytes(keys.as_bytes());
    }

    /// Type these bytes, which need not be text.
    pub fn send_bytes(&mut self, keys: &[u8]) {
        let writer = self.writer.as_mut().expect("the terminal is open");
        writer.write_all(keys).unwrap();
        writer.flush().unwrap();
    }

    /// Everything printed so far, with what the terminal echoed.
    pub fn raw(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }

    /// Close the terminal, as closing its window does: every copy of the master side, the reader thread's too.
    pub fn hang_up(&mut self) {
        let mut tty = File::options()
            .read(true)
            .write(true)
            .open(&self.tty)
            .unwrap();
        // Works around the writer of portable-pty, which types a newline and
        // the end-of-input key when it is dropped, unless there is no such key.
        // A closing window types nothing, and the newline would be an answer.
        let mut modes = tcgetattr(&tty).unwrap();
        modes.special_codes[SpecialCodeIndex::VEOF] = 0;
        tcsetattr(&tty, OptionalActions::Now, &modes).unwrap();
        self.writer = None;
        self.closing.store(true, Ordering::SeqCst);
        // Wakes the reader. An error means that it was awake and is gone.
        let _ = tty.write_all(b".");
        self.reader.take().unwrap().join().unwrap();
    }

    /// Wait up to 10 seconds for the exit code.
    pub fn exit_code(&mut self) -> u32 {
        self.end().exit_code()
    }

    /// Wait up to 10 seconds for the program to end, and say how it did.
    pub fn end(&mut self) -> portable_pty::ExitStatus {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                started.elapsed() < TERM_WAIT,
                "still running: {}",
                self.raw()
            );
            thread::sleep(TERM_POLL);
        };
        // So that `raw` has all of the output.
        while self.reader.as_ref().is_some_and(|r| !r.is_finished()) {
            assert!(started.elapsed() < TERM_WAIT, "the terminal is still open");
            thread::sleep(TERM_POLL);
        }
        status
    }
}

impl Drop for Term {
    /// Leaves no program behind when a test fails.
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
