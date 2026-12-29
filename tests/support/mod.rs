//! Throwaway repos for the tests. Nothing here reaches a real repo or remote.

// Each test binary uses only part of this file.
#![allow(dead_code)]

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use outbox::discover::Repo;
use outbox::git::{CommitId, Git, own_session};
use outbox::text::Clean;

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

    /// The binary with this world's environment and no terminal, not yet started.
    /// It gets no config here, and a debug build refuses to run without one.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_outbox"));
        command
            .args(args)
            .envs(self.env())
            .env_remove("XDG_CONFIG_HOME")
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
