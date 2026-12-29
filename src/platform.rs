//! Everything that differs between macOS and Linux.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::PoisonError;
use std::thread;
use std::time::Duration;

use rustix::process::Pid;
use rustix::time::{ClockId, clock_gettime};

use crate::git::{STARTING, own_session};
use crate::remote::PageUrl;

/// The program that opens a link in the default browser.
const OPENER: &str = if cfg!(target_os = "macos") {
    "/usr/bin/open"
} else {
    "xdg-open"
};

/// Apple's git, which only starts the real one and takes longer than it does.
pub(crate) const GIT_LAUNCHER: Option<&str> = if cfg!(target_os = "macos") {
    Some("/usr/bin/git")
} else {
    None
};

/// The clock that counts time asleep, which `Instant` does on neither system.
#[cfg(target_os = "macos")]
const CLOCK: ClockId = ClockId::Monotonic;
#[cfg(not(target_os = "macos"))]
const CLOCK: ClockId = ClockId::Boottime;

/// Where the config file is, under whichever folder holds it.
const CONFIG_FILE: &str = "outbox/config.toml";

/// --config wins, then XDG_CONFIG_HOME if it is a full path, then ~/.config.
pub fn config_path(explicit: Option<&Path>, home: &Path, xdg: Option<&OsStr>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_owned();
    }
    xdg.map(Path::new)
        .filter(|folder| folder.is_absolute())
        .map_or_else(|| home.join(".config"), Path::to_owned)
        .join(CONFIG_FILE)
}

/// Time since the machine started, counting time asleep.
pub fn clock() -> Duration {
    // Neither part is ever negative. If one were, zero is as good as any time.
    clock_gettime(CLOCK).try_into().unwrap_or_default()
}

/// The program that opens links here, with the page as its one argument.
pub fn opener(page: &PageUrl) -> Command {
    let mut command = Command::new(OPENER);
    command.arg(page.as_str());
    command
}

/// Whether a browser could appear. `var` reads the environment.
pub fn has_desktop(var: &dyn Fn(&str) -> Option<OsString>) -> bool {
    if cfg!(target_os = "macos") {
        var("SSH_CONNECTION").is_none()
    } else {
        ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|name| var(name).is_some_and(|value| !value.is_empty()))
    }
}

/// Open the page without waiting. False means show the address instead.
pub fn open_page(page: &PageUrl) -> bool {
    has_desktop(&|name| std::env::var_os(name)) && launch(opener(page)).is_some()
}

/// Start a command in its own session with no input or output. None if it did not start.
fn launch(mut command: Command) -> Option<Pid> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    own_session(&mut command);
    let mut child = {
        // In turn with the gits, or one of them and the opener could each be
        // left holding the other's pipe. See `STARTING`.
        let _starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
        command.spawn().ok()?
    };
    let pid = Pid::from_child(&child);
    // Only so that the ended child is cleared away. Without a thread it stays
    // listed until this program ends, and the page has opened all the same.
    let _ = thread::Builder::new().spawn(move || child.wait());
    Some(pid)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;
    use crate::remote::RemoteAddr;

    #[test]
    fn finds_the_config() {
        let home = Path::new("/h");
        let xdg = |s: &'static str| Some(OsStr::new(s));
        assert_eq!(
            config_path(None, home, None),
            Path::new("/h/.config/outbox/config.toml")
        );
        assert_eq!(
            config_path(None, home, xdg("/x")),
            Path::new("/x/outbox/config.toml")
        );
        assert_eq!(
            config_path(None, home, xdg("rel")),
            Path::new("/h/.config/outbox/config.toml")
        );
        assert_eq!(
            config_path(Some(Path::new("c.toml")), home, xdg("/x")),
            Path::new("c.toml")
        );
    }

    #[test]
    fn opens_with_one_argument() {
        let page = RemoteAddr::parse("https://github.com/example/api")
            .page(None)
            .unwrap();
        let command = opener(&page);
        assert_eq!(
            command.get_program(),
            if cfg!(target_os = "macos") {
                "/usr/bin/open"
            } else {
                "xdg-open"
            }
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["https://github.com/example/api"]
        );
    }

    #[test]
    fn the_opener_runs_apart_and_a_missing_one_is_noticed() {
        let mut command = Command::new("sleep");
        command.arg("5");
        let pid = launch(command).unwrap();
        assert_eq!(rustix::process::getsid(Some(pid)).unwrap(), pid);
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
        assert_eq!(launch(Command::new("/nonexistent/opener")), None);
    }

    #[test]
    fn the_opener_waits_its_turn_to_start() {
        let turn = STARTING.lock().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(launch(Command::new("/nonexistent/opener"))));
        let early = receiver.recv_timeout(Duration::from_millis(100));
        assert!(early.is_err(), "started out of turn");
        drop(turn);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(None));
    }

    #[test]
    fn knows_when_no_browser_can_appear() {
        let only = |name: &'static str| move |var: &str| (var == name).then(|| OsString::from("x"));
        let mac = cfg!(target_os = "macos");
        assert_eq!(has_desktop(&|_| None), mac);
        assert!(!has_desktop(&only("SSH_CONNECTION")));
        assert!(has_desktop(&only("WAYLAND_DISPLAY")));
        assert!(has_desktop(&only("DISPLAY")));
    }

    #[test]
    fn an_empty_display_variable_is_no_display() {
        let vars = |display: &'static str, wayland: &'static str| {
            move |var: &str| match var {
                "DISPLAY" => Some(OsString::from(display)),
                "WAYLAND_DISPLAY" => Some(OsString::from(wayland)),
                _ => None,
            }
        };
        // macOS does not look at these, so there the answer is always yes.
        let mac = cfg!(target_os = "macos");
        assert_eq!(has_desktop(&vars("", "")), mac);
        assert!(has_desktop(&vars("", "x")));
        assert!(has_desktop(&vars("x", "")));
    }

    #[test]
    fn the_clock_goes_on() {
        let before = clock();
        thread::sleep(Duration::from_millis(20));
        let passed = clock() - before;
        assert!(passed >= Duration::from_millis(20), "{passed:?}");
        assert!(passed < Duration::from_secs(10), "{passed:?}");
    }
}
