//! The plain commands, run as a person runs them. Every run names a throwaway
//! config.

mod support;

use std::fs::{File, FileTimes};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use support::{Term, World, behind};

/// What `summary` prints when something is wrong with the setup.
const PROBLEM: &str = "outbox: setup problem, run \"outbox status\"\n";
/// How long a command gets with a config that could keep it waiting.
const CONFIG_WAIT: Duration = Duration::from_secs(10);

/// What it wrote to stdout.
fn text(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

/// What it wrote to stderr.
fn errors(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

/// Its exit code.
fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

#[test]
fn status_prints_the_table() {
    let w = World::new();
    let r = w.repo("api");
    w.repo("website");
    w.commit(&r, "two");
    let c = w.config("roots = [\"{w}/work\"]\nrepos = [\"{w}/gone\"]");
    let out = w.outbox(&["status", "--config", c.to_str().unwrap()]);
    let want = [
        "  Repo     push pull  State",
        "  api         1",
        "  gone                not found",
        "  website",
        "",
    ];
    assert_eq!(text(&out), want.join("\n"));
    assert_eq!(code(&out), 0);
}

#[test]
fn status_fetch_reports_failures() {
    let w = World::new();
    w.repo("api");
    std::fs::remove_dir_all(w.path().join("remotes")).unwrap();
    let c = w.config("roots = [\"{w}/work\"]");
    let c = c.to_str().unwrap();
    assert_eq!(code(&w.outbox(&["status", "--config", c])), 0);
    let out = w.outbox(&["status", "--fetch", "--config", c]);
    assert!(text(&out).contains("fetch failed"));
    assert_eq!(code(&out), 1);
}

#[test]
fn summary_never_fails_a_greeting() {
    let w = World::new();
    let r = w.repo("api");
    let run = |config: &str| {
        let c = w.config(config);
        let out = w.outbox(&["summary", "--config", c.to_str().unwrap()]);
        assert_eq!((code(&out), out.stderr.len()), (0, 0));
        text(&out)
    };
    assert_eq!(run("roots = [\"{w}/work\"]"), "");
    assert_eq!(run("rots = []"), PROBLEM);
    w.commit(&r, "two");
    assert_eq!(run("roots = [\"{w}/work\"]"), "1 repo, 1 commit to push\n");
    assert_eq!(
        run("roots = [\"{w}/work\", \"{w}/gone\"]"),
        format!("1 repo, 1 commit to push\n{PROBLEM}")
    );
}

/// Run it, and kill it if it takes too long. Its input stays open until it ends.
fn output_in_time(mut command: Command) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > CONFIG_WAIT {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("still waiting after {CONFIG_WAIT:?}: {command:?}");
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

/// What `__names`, `status` and `summary` make of a config that is refused.
/// Each gets a pipe for its input, which nothing is written to or closes.
fn check_refused(w: &World, config: &str) {
    let run = |verb: &str| {
        let mut command = w.command(&[verb, "--config", config]);
        command.stdin(Stdio::piped());
        let out = output_in_time(command);
        (code(&out), text(&out), errors(&out))
    };
    assert_eq!(run("__names"), (0, String::new(), String::new()));
    let reason = format!("outbox: cannot read {config}: not a regular file\n");
    assert_eq!(run("status"), (2, String::new(), reason));
    assert_eq!(run("summary"), (0, PROBLEM.to_owned(), String::new()));
}

fn fifo(w: &World) -> PathBuf {
    let path = w.path().join("fifo.toml");
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    path
}

#[test]
fn a_fifo_config_with_a_writer_is_refused() {
    let w = World::new();
    let path = fifo(&w);
    // For reading too, so that opening it does not wait for a reader.
    let _writer = File::options().read(true).write(true).open(&path).unwrap();
    check_refused(&w, path.to_str().unwrap());
}

#[test]
fn a_fifo_config_without_a_writer_is_refused() {
    let w = World::new();
    check_refused(&w, fifo(&w).to_str().unwrap());
}

#[test]
fn standard_input_as_a_config_is_refused() {
    check_refused(&World::new(), "/dev/stdin");
}

#[test]
fn a_folder_as_a_config_is_refused() {
    let w = World::new();
    check_refused(&w, w.path().to_str().unwrap());
}

#[test]
fn a_config_behind_a_symlink_is_read() {
    let w = World::new();
    w.repo("api");
    let link = w.path().join("link.toml");
    symlink(w.config("roots = [\"{w}/work\"]"), &link).unwrap();
    let out = output_in_time(w.command(&["__names", "--config", link.to_str().unwrap()]));
    assert_eq!((code(&out), text(&out)), (0, "api\n".to_owned()));
}

#[test]
fn names_without_a_verb_run_nothing() {
    let w = World::new();
    let r = w.repo("api");
    w.repo("website");
    w.commit(&r, "two");
    let c = w.config("roots = [\"{w}/work\"]");
    for (words, want) in [
        (
            &["API", "website"][..],
            "outbox: say what to do with them, for example: outbox push API website\n",
        ),
        (
            &["psuh"],
            "outbox: unknown command \"psuh\". Did you mean push?\n",
        ),
        (&["api", "push"], "outbox: unknown command \"api\".\n"),
    ] {
        let out = w.outbox(&[words, &["--config", c.to_str().unwrap()]].concat());
        assert_eq!(
            (
                code(&out),
                text(&out).as_str(),
                String::from_utf8_lossy(&out.stderr).as_ref()
            ),
            (2, "", want)
        );
    }
}

#[test]
fn config_problems_stop_other_commands() {
    let w = World::new();
    let bad = w.config("depth = 3\nrots = []");
    let out = w.outbox(&["status", "--config", bad.to_str().unwrap()]);
    assert_eq!(code(&out), 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("line 2"));
    let out = w.outbox(&["status", "--config", "/nope.toml"]);
    assert_eq!(code(&out), 2);
    let none = w.config("");
    let out = w.outbox(&["status", "--config", none.to_str().unwrap()]);
    assert_eq!(
        (code(&out), text(&out).starts_with("No repos found")),
        (0, true)
    );
    // Debug builds, which is what tests run, never fall back to the real config.
    let out = w.outbox(&["status"]);
    assert_eq!(code(&out), 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("--config"));
}

#[test]
fn an_unreadable_repo_is_a_failure_and_a_setup_problem() {
    let w = World::new();
    let r = w.repo("api");
    std::fs::write(r.join(".git/HEAD"), "nonsense").unwrap();
    let c = w.config("roots = [\"{w}/work\"]");
    let c = c.to_str().unwrap();
    let out = w.outbox(&["status", "--config", c]);
    assert!(text(&out).contains("read failed"));
    assert_eq!(code(&out), 1);
    let out = w.outbox(&["summary", "--config", c]);
    assert_eq!(text(&out), "outbox: setup problem, run \"outbox status\"\n");
    assert_eq!(code(&out), 0);
}

#[test]
fn pull_only_repos_count_for_nothing() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let c = w.config("roots = [\"{w}/work\"]\n[[rule]]\npath = \"{w}/work/api\"\npush = false");
    let c = c.to_str().unwrap();
    assert_eq!(text(&w.outbox(&["summary", "--config", c])), "");
    let table = text(&w.outbox(&["status", "--config", c]));
    assert_eq!(
        table,
        "  Repo  push pull  State\n  api              pull only\n"
    );
}

#[test]
fn most_commits_come_first_and_wide_names_line_up() {
    let w = World::new();
    w.repo("api");
    // Each of these two characters takes two columns.
    for (name, commits) in [("\u{65e5}\u{8a18}", 1), ("notes", 2)] {
        let r = w.repo(name);
        for _ in 0..commits {
            w.commit(&r, "more");
        }
    }
    // An escape sequence, which must not reach the terminal.
    w.repo("web\u{1b}[31msite");
    let c = w.config("roots = [\"{w}/work\"]");
    let out = w.outbox(&["status", "--config", c.to_str().unwrap()]);
    let want = [
        "  Repo         push pull  State",
        "  notes           2",
        "  \u{65e5}\u{8a18}            1",
        "  api",
        "  web[31msite",
        "",
    ];
    assert_eq!(text(&out), want.join("\n"));
}

#[test]
fn a_reader_that_left_is_not_an_error() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let c = w.config("roots = [\"{w}/work\"]");
    for command in ["status", "summary"] {
        let (reader, writer) = UnixStream::pair().unwrap();
        drop(reader);
        let out = w
            .command(&[command, "--config", c.to_str().unwrap()])
            .stdout(std::os::fd::OwnedFd::from(writer))
            .output()
            .unwrap();
        assert_eq!((code(&out), errors(&out).as_str()), (0, ""), "{command}");
    }
}

#[test]
fn output_that_cannot_be_written_is_an_error_only_for_status() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let c = w.config("roots = [\"{w}/work\"]");
    for (command, want) in [("status", 1), ("summary", 0)] {
        // A socket that is full and does not wait.
        let (_reader, writer) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        while std::io::Write::write(&mut &writer, &[0; 1024]).is_ok() {}
        let out = w
            .command(&[command, "--config", c.to_str().unwrap()])
            .stdout(std::os::fd::OwnedFd::from(writer))
            .output()
            .unwrap();
        assert_eq!(code(&out), want, "{command}");
        assert_eq!(errors(&out).lines().count(), want as usize, "{command}");
    }
}

#[test]
fn one_interrupt_ends_a_stalled_read() {
    let w = World::new();
    let r = w.repo("api");
    let mark = w.path().join("stalled");
    w.hook(&r, "stall", &format!("echo >{}; sleep 60", mark.display()));
    let hook = r.join(".git/hooks/stall");
    w.sh(&r, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    let c = w.config("roots = [\"{w}/work\"]");
    for (command, want) in [("status", 130), ("summary", 0)] {
        let mut child = w
            .command(&[command, "--config", c.to_str().unwrap()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&mark);
        std::fs::remove_file(&mark).unwrap();
        let interrupted = Instant::now();
        let pid = child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success()
        );
        let status = child.wait().unwrap();
        assert!(interrupted.elapsed() < Duration::from_secs(5), "{command}");
        let mut printed = String::new();
        child.stdout.unwrap().read_to_string(&mut printed).unwrap();
        child.stderr.unwrap().read_to_string(&mut printed).unwrap();
        assert_eq!(
            (status.code(), printed.as_str()),
            (Some(want), ""),
            "{command}"
        );
    }
}

#[test]
fn an_interrupt_during_the_folder_search_ends_it_at_once() {
    use std::os::unix::process::ExitStatusExt;
    const SIGINT: i32 = 2;

    let w = World::new();
    let c = w.path().join("slow.toml");
    // Telling this many entries with one name apart takes far longer than the
    // test waits. It stands in for a folder that does not answer.
    let names: String = (0..2000).map(|n| format!("\"/gone/{n}/api\",")).collect();
    for command in ["status", "summary"] {
        std::fs::write(&c, format!("repos = [{names}]")).unwrap();
        // A read moves an access time that is older than the last change, on
        // macOS and on Linux as usually mounted. So this shows the read.
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        let times = FileTimes::new().set_accessed(long_ago);
        let file = File::options().write(true).open(&c).unwrap();
        file.set_times(times).unwrap();
        let accessed = || std::fs::metadata(&c).unwrap().accessed().unwrap();
        let before = accessed();
        let command_line = w.command(&[command, "--config", c.to_str().unwrap()]);
        let mut child = with_default_interrupt(&command_line)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while accessed() == before {
            if started.elapsed() > CONFIG_WAIT {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!(
                    "no sign that {command} read the config: it did not, or this \
                     filesystem keeps no access times (mounted with noatime)"
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(300));
        let interrupted = Instant::now();
        let pid = child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success()
        );
        while child.try_wait().unwrap().is_none() && interrupted.elapsed() < Duration::from_secs(5)
        {
            thread::sleep(Duration::from_millis(10));
        }
        // Does nothing if it has ended.
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(SIGINT), "{command}");
    }
}

#[test]
fn status_says_once_that_git_is_missing() {
    let w = World::new();
    for name in ["api", "notes", "website"] {
        w.repo(name);
    }
    let c = w.config("roots = [\"{w}/work\"]");
    let run = |command: &str| {
        let mut command = w.command(&[command, "--config", c.to_str().unwrap()]);
        command.env("PATH", "/nonexistent").output().unwrap()
    };
    let out = run("status");
    assert_eq!(text(&out).matches("read failed").count(), 3);
    let start = "outbox: api and 2 more: Could not start git: ";
    assert!(errors(&out).starts_with(start), "{}", errors(&out));
    assert_eq!((code(&out), errors(&out).lines().count()), (1, 1));
    assert_eq!(errors(&run("summary")), "");
}

#[test]
fn status_gives_each_reason_once_in_the_order_of_the_table() {
    let w = World::new();
    for name in ["api", "notes", "website", "zebra"] {
        let r = w.repo(name);
        if name != "notes" {
            w.sh(&r, &["remote", "set-url", "origin", "/gone"]);
        }
        if name == "zebra" {
            w.commit(&r, "two"); // comes first in the table
        }
    }
    let c = w.config("roots = [\"{w}/work\"]");
    let c = c.to_str().unwrap();
    let shared = "'/gone' does not appear to be a git repository\n";
    let out = w.outbox(&["status", "--fetch", "--config", c]);
    assert_eq!(
        errors(&out),
        format!("outbox: zebra and 2 more: fatal: {shared}")
    );
    assert_eq!(code(&out), 1);

    std::fs::write(w.path().join("work/api/.git/HEAD"), "nonsense").unwrap();
    let out = w.outbox(&["status", "--fetch", "--config", c]);
    let lines = errors(&out);
    let lines: Vec<_> = lines.lines().collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].starts_with("outbox: zebra and 1 more: "),
        "{lines:?}"
    );
    assert!(lines[1].starts_with("outbox: api: fatal: "), "{lines:?}");
}

#[test]
fn a_shared_name_without_a_verb_lists_its_matches() {
    let w = World::new();
    w.repo("one/api");
    w.repo("two/api");
    let c = w.config("roots = [\"{w}/work\"]");
    let out = w.outbox(&["api", "--config", c.to_str().unwrap()]);
    let want = "outbox: \"api\" matches one/api, two/api\n";
    assert_eq!(
        (code(&out), text(&out).as_str(), errors(&out).as_str()),
        (2, "", want)
    );
}

/// A socket that nobody reads and that takes no more, so a write to it waits.
/// The first end has to be kept, or the write would fail instead.
fn full_socket() -> (UnixStream, Stdio) {
    let (reader, writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    for size in [1024, 1] {
        while std::io::Write::write(&mut &writer, &vec![0; size]).is_ok() {}
    }
    writer.set_nonblocking(false).unwrap();
    (reader, std::os::fd::OwnedFd::from(writer).into())
}

/// Send it a signal, such as `-INT`.
fn signal(child: &Child, name: &str) {
    let pid = child.id().to_string();
    let kill = Command::new("kill").args([name, &pid]).status();
    assert!(kill.unwrap().success());
}

/// Interrupt it once. Its exit code, or None if it had to be killed.
fn code_after_interrupt(mut child: Child) -> Option<i32> {
    signal(&child, "-INT");
    let interrupted = Instant::now();
    while child.try_wait().unwrap().is_none() && interrupted.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    // Does nothing if it has ended.
    child.kill().unwrap();
    child.wait().unwrap().code()
}

#[test]
fn one_interrupt_ends_a_blocked_write() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let mark = w.path().join("reading");
    w.hook(&r, "mark", &format!("echo >{}; exit 1", mark.display()));
    let hook = r.join(".git/hooks/mark");
    w.sh(&r, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    std::fs::remove_file(&mark).ok();
    let c = w.config("roots = [\"{w}/work\"]");
    for (command, want) in [("status", 130), ("summary", 0)] {
        let (_reader, full) = full_socket();
        let mut child = w
            .command(&[command, "--config", c.to_str().unwrap()])
            .stdout(full)
            .spawn()
            .unwrap();
        // It listens for signals by now. The pause lets it get to the write.
        wait_for(&mark);
        thread::sleep(Duration::from_secs(1));
        std::fs::remove_file(&mark).unwrap();
        assert!(
            child.try_wait().unwrap().is_none(),
            "{command} did not wait"
        );
        assert_eq!(code_after_interrupt(child), Some(want), "{command}");
    }
}

#[test]
fn an_interrupt_after_a_full_stop_ends_blocked_output_between_jobs() {
    let w = World::new();
    let marks = ["api", "website"].map(|name| {
        let r = w.repo(name);
        let mark = w.path().join(name);
        let marked = format!("echo >{}; git-upload-pack", mark.display());
        w.sh(&r, &["config", "remote.origin.uploadpack", &marked]);
        mark
    });
    let c = w.config("roots = [\"{w}/work\"]");
    for before in [&["-INT", "-INT"][..], &["-TERM"], &["-HUP"]] {
        let (_reader, full) = full_socket();
        let mut child = w
            .command(&["pull", "--config", c.to_str().unwrap()])
            .stdout(full)
            .spawn()
            .unwrap();
        // The pause lets it get from the fetch to the write.
        wait_for(&marks[0]);
        thread::sleep(Duration::from_secs(1));
        std::fs::remove_file(&marks[0]).unwrap();
        for name in before {
            signal(&child, name);
            thread::sleep(Duration::from_millis(200));
        }
        assert!(child.try_wait().unwrap().is_none(), "{before:?}");
        assert_eq!(code_after_interrupt(child), Some(130), "{before:?}");
        assert!(!marks[1].exists(), "started another: {before:?}");
    }
}

#[test]
fn any_number_of_interrupts_leaves_summary_at_zero() {
    let w = World::new();
    let r = w.repo("api");
    let mark = w.path().join("stalled");
    w.hook(&r, "stall", &format!("echo >{}; sleep 60", mark.display()));
    let hook = r.join(".git/hooks/stall");
    w.sh(&r, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    let c = w.config("roots = [\"{w}/work\"]");
    let mut child = w
        .command(&["summary", "--config", c.to_str().unwrap()])
        .spawn()
        .unwrap();
    wait_for(&mark);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        signal(&child, "-INT");
    };
    assert_eq!(status.code(), Some(0));
}

#[test]
fn one_interrupt_ends_a_blocked_error_message() {
    let w = World::new();
    let r = w.repo("api");
    std::fs::write(r.join(".git/HEAD"), "nonsense").unwrap();
    let c = w.config("roots = [\"{w}/work\"]");
    let (_reader, full) = full_socket();
    let mut child = w
        .command(&["status", "--config", c.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(full)
        .spawn()
        .unwrap();
    // Once the whole table is here, only the reason is left to print.
    let table = BufReader::new(child.stdout.take().unwrap());
    let row = table.lines().nth(1).unwrap().unwrap();
    assert!(row.ends_with("read failed"), "{row}");
    assert_eq!(code_after_interrupt(child), Some(130));
}

/// The same command, started with the default action for SIGINT. A test run in
/// the background of a shell inherits an ignored one, and so would the command.
/// Perl can change that before it turns into the command; `sh` cannot.
fn with_default_interrupt(command: &Command) -> Command {
    let mut perl = Command::new("perl");
    perl.args(["-e", "$SIG{INT} = 'DEFAULT'; exec @ARGV or die"])
        .arg(command.get_program())
        .args(command.get_args())
        .stdin(Stdio::null());
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => perl.env(name, value),
            None => perl.env_remove(name),
        };
    }
    perl
}

/// Wait until this file is there.
fn wait_for(file: &Path) {
    let started = Instant::now();
    while !file.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "never appeared"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_full_screen_view_needs_a_terminal() {
    let w = World::new();
    let c = w.config("");
    let out = w.outbox(&["--config", c.to_str().unwrap()]);
    let want =
        "outbox: the full screen view needs a terminal. Without one, try \"outbox status\".\n";
    assert_eq!(
        (code(&out), text(&out).as_str(), errors(&out).as_str()),
        (2, "", want)
    );
}

#[test]
fn push_needs_a_terminal() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let c = w.config("roots = [\"{w}/work\"]");
    for args in [&["push", "api"][..], &["push"]] {
        let out = w.outbox(&[args, &["--config", c.to_str().unwrap()]].concat());
        assert_eq!(code(&out), 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("terminal"));
    }
    assert_ne!(
        w.remote_tip("api", "main"),
        w.sh(&r, &["rev-parse", "HEAD"])
    );
}

#[test]
fn pull_reports_each_repo() {
    let w = World::new();
    behind(&w, "api", "theirs");
    let lone = w.repo("lone");
    let c = w.config("roots = [\"{w}/work\"]");
    let c = c.to_str().unwrap();
    let out = w.outbox(&["pull", "API", "--config", c]);
    assert!(text(&out).contains("api: pulled 1"));
    assert_eq!(code(&out), 0);
    w.sh(&lone, &["remote", "remove", "origin"]);
    let out = w.outbox(&["pull", "--config", c]);
    assert!(text(&out).contains("Skipping lone: no remote"));
    assert_eq!(code(&out), 1);
    let out = w.outbox(&["pull", "api", "lnoe", "--config", c]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("Did you mean lone?"));
    assert_eq!((code(&out), text(&out).as_str()), (2, ""));
}

#[test]
fn a_pull_says_what_became_of_everything() {
    let w = World::new();
    let config = "roots = [\"{w}/work\"]";
    let pull = |names: &[&str]| {
        let c = w.config(config);
        let out = w.outbox(&[&["pull"], names, &["--config", c.to_str().unwrap()]].concat());
        (code(&out), text(&out), errors(&out))
    };
    std::fs::create_dir(w.path().join("work")).unwrap();
    let (code, printed, _) = pull(&[]);
    assert!(printed.starts_with("No repos found under "), "{printed}");
    assert_eq!(code, 0);

    w.repo("api");
    w.repo("website");
    let current = "api: up to date\nwebsite: up to date\n2 up to date.\n";
    assert_eq!(pull(&[]), (0, current.into(), String::new()));

    let notes = behind(&w, "notes", "theirs");
    w.sh(&notes, &["fetch", "-q"]);
    std::fs::write(notes.join("theirs"), "mine\n").unwrap();
    let lone = w.repo("lone");
    w.sh(&lone, &["remote", "remove", "origin"]);
    // In the order given, and each repo once.
    let (code, printed, _) = pull(&["website", "notes", "WEBSITE", "lone"]);
    let start = "Skipping lone: no remote\nwebsite: up to date\nnotes: pull failed\n  ";
    assert!(printed.starts_with(start), "{printed}");
    assert!(
        printed.ends_with("\n1 up to date, 1 failed.\n"),
        "{printed}"
    );
    assert_eq!(code, 1);

    let blocked = "Nothing to pull.\nSkipping lone: no remote\n";
    assert_eq!(pull(&["lone"]), (1, blocked.into(), String::new()));

    std::fs::write(lone.join(".git/HEAD"), "nonsense").unwrap();
    let (code, printed, errors) = pull(&["lone"]);
    let blocked = "Nothing to pull.\nSkipping lone: read failed\n";
    assert_eq!((code, printed.as_str()), (1, blocked));
    assert!(errors.starts_with("outbox: lone: fatal: "), "{errors}");
}

#[test]
fn an_interrupted_pull_starts_no_more() {
    let w = World::new();
    let r = w.repo("api");
    w.repo("website");
    let mark = w.path().join("fetching");
    let slow = format!("echo >{}; sleep 2; git-upload-pack", mark.display());
    w.sh(&r, &["config", "remote.origin.uploadpack", &slow]);
    let c = w.config("roots = [\"{w}/work\"]");
    let child = w
        .command(&["pull", "--config", c.to_str().unwrap()])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&mark);
    let pid = child.id().to_string();
    let kill = Command::new("kill").args(["-INT", &pid]).status();
    assert!(kill.unwrap().success());
    let out = child.wait_with_output().unwrap();
    let want = "api: up to date\nwebsite: not started\n1 up to date, 1 not started.\n";
    assert_eq!((code(&out), text(&out).as_str()), (130, want));
}

#[test]
fn only_plain_outbox_in_a_terminal_asks() {
    let w = World::new();
    w.repo("api");
    let path = w.path().join(".config/outbox/config.toml");
    let p = path.to_str().unwrap();
    // Without a terminal.
    for args in [&["--first-run", p][..], &["--first-run", p, "status"]] {
        let out = w.outbox(args);
        assert_eq!(code(&out), 2);
        assert!(
            errors(&out).starts_with("No config yet. Create "),
            "{}",
            errors(&out)
        );
        assert_eq!(text(&out), "");
    }
    let mut t = Term::outbox(&w, &["--config", p], 100, 30, &[]);
    assert_eq!(t.exit_code(), 2);
    assert!(
        t.raw().contains("No config yet. Create ") && !t.raw().contains("Folders"),
        "{}",
        t.raw()
    );
    assert!(!w.path().join(".config").exists());
}

#[test]
fn a_greeting_and_the_completion_script_need_no_config() {
    let w = World::new();
    let path = w.path().join("none.toml");
    let out = w.outbox(&["--first-run", path.to_str().unwrap(), "summary"]);
    assert_eq!((code(&out), out.stdout.len(), out.stderr.len()), (0, 0, 0));
    for args in [
        &["completions", "fish"][..],
        &["completions", "fish", "--config", path.to_str().unwrap()],
    ] {
        let out = w.outbox(args);
        assert_eq!(
            (
                code(&out),
                text(&out).starts_with("# fish completion for outbox")
            ),
            (0, true)
        );
    }
}

#[test]
fn a_debug_build_never_looks_for_the_real_config() {
    let w = World::new();
    let home = w.path();
    let path = home.join(".config/outbox/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Reading it would end with another message, "cannot read".
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    for args in [&[][..], &["status"], &["summary"], &["api"]] {
        let mut t = Term::outbox(&w, args, 100, 30, &[("HOME", home.to_str().unwrap())]);
        assert_eq!(t.exit_code(), 2, "{args:?}");
        assert!(t.raw().contains("--config"), "{}", t.raw());
    }
}

#[test]
fn every_command_takes_the_first_run_path_for_the_default_one() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let c = w.config("roots = [\"{w}/work\"]");
    for (command, want) in [
        ("__names", "api\n"),
        ("summary", "1 repo, 1 commit to push\n"),
        ("status", "  Repo  push pull  State\n  api      1\n"),
        ("pull", "api: up to date\n1 up to date.\n"),
    ] {
        let out = w.outbox(&["--first-run", c.to_str().unwrap(), command]);
        assert_eq!((code(&out), text(&out).as_str()), (0, want), "{command}");
    }
}
