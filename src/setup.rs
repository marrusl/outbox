//! The questions on the first run, and writing the config.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process;

use toml::Value;

use crate::config::{Config, DEFAULT_DEPTH, Root, Source};
use crate::discover::{Repo, discover, is_repo};
use crate::text::{Clean, width};

/// What the first question begins with.
const INTRO: &str = "\
No config yet. Which folders should outbox look in for repos?
Separate several with commas.

";
/// The start of the config file.
const FILE_INTRO: &str =
    "# Where outbox looks for repos. The README explains the other settings.\n";
/// Stands for the home folder, at the start of a path.
const HOME_MARK: &str = "~";

/// Ask which folders to look in, show the repos found, and save a new config after a yes.
///
/// `Ok(true)`: saved. `Ok(false)`: no yes, so nothing was written. An error: it
/// could not be saved.
///
/// `discard` drops input that is waiting to be read. It is called once the save
/// question is shown, so that an Enter typed before that is not taken for a yes.
/// It cannot reach what `input` keeps in a buffer, so `input` must keep nothing
/// after the end of a line.
///
/// Call it before anything listens for Ctrl+C, which then ends the program the
/// normal way. Nothing is written before the last answer.
pub fn setup(
    source: &Source,
    cwd: Option<&Path>,
    input: &mut dyn BufRead,
    discard: &mut dyn FnMut() -> io::Result<()>,
    out: &mut dyn Write,
) -> io::Result<bool> {
    let places = Places::new(&source.home, cwd);
    let prompt = places.prompt();
    out.write_all(INTRO.as_bytes())?;
    let choice = loop {
        show(&prompt, out)?;
        let Some(typed) = read_answer(input)? else {
            return nothing_saved("\n", out);
        };
        let folders = places.folders(&typed);
        if folders.is_empty() {
            continue;
        }
        match places.check(folders) {
            Ok(choice) => break choice,
            Err(problem) => writeln!(out, "{problem}")?,
        }
    };
    let found = places.found(&discover(&choice.config));
    let path = places.shown(&source.path);
    show(&format!("\n{found}\nSave to {path}? [Y/n] "), out)?;
    discard()?;
    match read_answer(input)? {
        None => nothing_saved("\n", out),
        Some(typed) if is_yes(&typed) => {
            save(&source.path, |file| {
                file.write_all(choice.file_text().as_bytes())
            })?;
            Ok(true)
        }
        Some(_) => nothing_saved("", out),
    }
}

/// Say so. `start` ends the line of a question that got no newline.
fn nothing_saved(start: &str, out: &mut dyn Write) -> io::Result<bool> {
    writeln!(out, "{start}Nothing was saved.")?;
    Ok(false)
}

/// Print a question.
fn show(question: &str, out: &mut dyn Write) -> io::Result<()> {
    out.write_all(question.as_bytes())?;
    out.flush()
}

/// Read a line, without the spaces around it. None if the input ended before
/// the newline.
fn read_answer(input: &mut dyn BufRead) -> io::Result<Option<Vec<u8>>> {
    // Bytes, because a folder name need not be UTF-8 and `read_line` would fail.
    let mut line = Vec::new();
    input.read_until(b'\n', &mut line)?;
    Ok(line.ends_with(b"\n").then(|| line.trim_ascii().to_vec()))
}

/// Whether this is Enter alone, `y` or `yes`, in any case.
fn is_yes(typed: &[u8]) -> bool {
    [&b""[..], b"y", b"yes"]
        .iter()
        .any(|yes| typed.eq_ignore_ascii_case(yes))
}

/// The folders that passed the checks.
#[derive(Default)]
struct Choice {
    config: Config,
    /// The paths of `config.roots`, as the file holds them.
    roots: Vec<String>,
    /// The paths of `config.repos`, as the file holds them.
    repos: Vec<String>,
}

impl Choice {
    /// The config file.
    fn file_text(&self) -> String {
        let mut text = FILE_INTRO.to_owned();
        for (key, paths) in [("roots", &self.roots), ("repos", &self.repos)] {
            if paths.is_empty() {
                continue;
            }
            text += &format!("{key} = [\n");
            for path in paths {
                text += &format!("  {},\n", Value::String(path.clone()));
            }
            text += "]\n";
        }
        text
    }
}

/// What typed and shown paths start from.
struct Places<'a> {
    home: &'a Path,
    /// `home` with symlinks resolved.
    real_home: PathBuf,
    cwd: Option<&'a Path>,
    /// The folder that an empty answer takes.
    suggestion: Option<PathBuf>,
}

impl<'a> Places<'a> {
    fn new(home: &'a Path, cwd: Option<&'a Path>) -> Self {
        let real_home = resolved(home);
        Self {
            home,
            suggestion: cwd.and_then(|cwd| suggestion(&resolved(cwd), &real_home)),
            real_home,
            cwd,
        }
    }

    /// The question for the folders.
    fn prompt(&self) -> String {
        match &self.suggestion {
            Some(folder) => format!("Folders [{}]: ", self.shown(folder)),
            None => "Folders: ".to_owned(),
        }
    }

    /// The folders in an answer. Empty if it names none and leaves nothing to take.
    fn folders(&self, typed: &[u8]) -> Vec<PathBuf> {
        if typed.is_empty() {
            return self.suggestion.iter().cloned().collect();
        }
        typed
            .split(|&byte| byte == b',')
            .map(<[u8]>::trim_ascii)
            .filter(|part| !part.is_empty())
            .map(|part| self.typed_path(Path::new(OsStr::from_bytes(part))))
            .collect()
    }

    /// The path that a person means. It stays relative without a current folder.
    fn typed_path(&self, typed: &Path) -> PathBuf {
        let path = match (typed.strip_prefix(HOME_MARK), self.cwd) {
            (Ok(rest), _) => self.home.join(rest),
            (Err(_), Some(cwd)) if typed.is_relative() => resolved(&cwd.join(typed)),
            _ => typed.to_owned(),
        };
        // Drops a slash at the end.
        path.components().collect()
    }

    /// Sort the folders into repos and folders of repos, each once. Or say what
    /// is wrong with the first that cannot be used.
    fn check(&self, folders: Vec<PathBuf>) -> Result<Choice, String> {
        let mut choice = Choice::default();
        let mut seen = BTreeSet::new();
        for path in folders {
            let shown = self.shown(&path);
            let Some(written) = self.short(&path).to_str().map(str::to_owned) else {
                return Err(format!(
                    "Cannot save {shown}: its name is not valid UTF-8, so the config cannot hold it."
                ));
            };
            if path.is_relative() {
                return Err(format!(
                    "Cannot look in {shown}: there is no current folder"
                ));
            }
            let real = fs::read_dir(&path)
                .and_then(|_| path.canonicalize())
                .map_err(|error| format!("Cannot look in {shown}: {error}"))?;
            if !seen.insert(real) {
                continue;
            }
            if is_repo(&path) {
                choice.config.repos.push(path);
                choice.repos.push(written);
                continue;
            }
            let root = Root {
                path,
                depth: DEFAULT_DEPTH,
            };
            let alone = Config {
                roots: vec![root.clone()],
                ..Config::default()
            };
            if discover(&alone).iter().all(|repo| repo.missing) {
                return Err(format!(
                    "No repos in {shown}, looking {DEFAULT_DEPTH} levels deep."
                ));
            }
            choice.config.roots.push(root);
            choice.roots.push(written);
        }
        Ok(choice)
    }

    /// The list of repos found, one to a line.
    fn found(&self, repos: &[Repo]) -> String {
        let word = if repos.len() == 1 { "repo" } else { "repos" };
        let mut text = format!("Found {} {word}:\n", repos.len());
        let widths = repos.iter().map(|repo| width(repo.label.as_str()));
        let widest = widths.max().unwrap_or_default();
        for repo in repos {
            let label = repo.label.as_str();
            let gap = " ".repeat(widest - width(label));
            text += &format!("  {label}{gap}  {}\n", self.shown(&repo.path));
        }
        text
    }

    /// The path with `~` for the home folder, as the config holds it.
    fn short(&self, path: &Path) -> PathBuf {
        [self.home, &self.real_home]
            .iter()
            .find_map(|home| path.strip_prefix(home).ok())
            // For the home folder itself this gives `~/`, which the config needs.
            .map_or_else(|| path.to_owned(), |rest| Path::new(HOME_MARK).join(rest))
    }

    /// `short`, safe to print.
    fn shown(&self, path: &Path) -> Clean {
        Clean::new(&self.short(path).to_string_lossy())
    }
}

/// The path with symlinks resolved, or as it is if that fails.
fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

/// The folder to offer: `cwd`, or the folder holding the repo that `cwd` is in.
/// None if that is `home` or any folder above it. Both paths have symlinks resolved.
fn suggestion(cwd: &Path, home: &Path) -> Option<PathBuf> {
    let too_much = |folder: &Path| home.starts_with(folder);
    // Not up to the home folder, which may itself be kept in git.
    let mut below_home = cwd.ancestors().take_while(|folder| !too_much(folder));
    let folder = match below_home.find(|folder| is_repo(folder)) {
        Some(repo) => repo.parent()?,
        None => cwd,
    };
    (!too_much(folder)).then(|| folder.to_owned())
}

/// Create `path` with what `write` puts in it, whole or not at all, and never over something else.
fn save(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let temporary = path.with_file_name(format!("config.{}.tmp", process::id()));
    let mut file = File::create_new(&temporary)?;
    let saved = write(&mut file)
        .and_then(|()| file.sync_all())
        // Unlike a rename, this fails if anything is at `path`.
        .and_then(|()| fs::hard_link(&temporary, path));
    // Whether or not it worked. If this fails, a stray file is left, which does no harm.
    let _ = fs::remove_file(&temporary);
    saved
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::ops::Deref;

    use tempfile::TempDir;

    use super::*;

    struct Run {
        saved: std::io::Result<bool>,
        shown: String,
        config: PathBuf,
    }

    /// A home folder that is deleted when dropped.
    struct Home {
        _dir: TempDir,
        path: PathBuf,
    }

    impl Deref for Home {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.path
        }
    }

    /// A home with repos at `Work/api`, `Work/group/website` and `notes`, an empty folder and a file.
    fn home() -> Home {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        for folder in [
            "Work/api/.git",
            "Work/group/website/.git",
            "notes/.git",
            "empty",
        ] {
            std::fs::create_dir_all(path.join(folder)).unwrap();
        }
        std::fs::write(path.join("file"), "").unwrap();
        Home { _dir: dir, path }
    }

    /// Run setup from `cwd`, with `typed` as everything typed.
    fn run(home: &Path, cwd: &Path, typed: &str) -> Run {
        run_bytes(home, Some(cwd), typed.as_bytes())
    }

    fn load(home: &Path, run: &Run) -> Config {
        Source {
            path: run.config.clone(),
            home: home.into(),
        }
        .load()
        .unwrap()
    }

    #[test]
    fn asks_shows_and_saves() {
        let h = home();
        let r = run(&h, &h.join("Work"), "~/Work, ~/notes/\n\n");
        assert_eq!(
            r.shown,
            "\
No config yet. Which folders should outbox look in for repos?
Separate several with commas.

Folders [~/Work]: 
Found 3 repos:
  api      ~/Work/api
  notes    ~/notes
  website  ~/Work/group/website

Save to ~/.config/outbox/config.toml? [Y/n] "
        );
        assert!(r.saved.as_ref().unwrap());
        let c = load(&h, &r);
        assert_eq!(
            (&c.roots[..], &c.repos[..]),
            (
                &[Root {
                    path: h.join("Work"),
                    depth: DEFAULT_DEPTH
                }][..],
                &[h.join("notes")][..]
            )
        );
        let text = std::fs::read_to_string(&r.config).unwrap();
        assert!(
            text.contains("\"~/Work\"") && text.contains("\"~/notes\""),
            "{text}"
        );
    }

    #[test]
    fn asks_again_until_every_folder_has_a_repo() {
        let h = home();
        let r = run(&h, &h, "\n~/Work, ~/gone\n~/file\n~/empty\n~/Work\ny\n");
        assert_eq!(r.shown.matches("Folders: ").count(), 5, "{}", r.shown); // no suggestion in the home folder
        for problem in [
            "Cannot look in ~/gone: ",
            "Cannot look in ~/file: ",
            "No repos in ~/empty, looking 3 levels deep.",
        ] {
            assert_eq!(r.shown.matches(problem).count(), 1, "{}", r.shown);
        }
        assert_eq!(load(&h, &r).roots.len(), 1);
    }

    #[test]
    fn saves_nothing_without_a_yes() {
        let h = home();
        for typed in [
            "",
            "~/Work",
            "~/Work\n",
            "~/Work\ny",
            "~/Work\nn\n",
            "~/Work\nwhat\n",
            "~/gone\n",
        ] {
            let r = run(&h, &h, typed);
            assert!(!r.saved.unwrap(), "{typed:?}");
            assert!(
                r.shown.ends_with("Nothing was saved.\n") && !h.join(".config").exists(),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn takes_yes_and_the_whole_home_folder() {
        for yes in ["yes", "Y"] {
            let h = home();
            let r = run(&h, &h, &format!("~\n{yes}\n"));
            assert_eq!(
                load(&h, &r).roots,
                [Root {
                    path: h.clone(),
                    depth: DEFAULT_DEPTH
                }]
            );
            assert!(
                std::fs::read_to_string(&r.config)
                    .unwrap()
                    .contains("\"~/\"")
            );
        }
    }

    #[test]
    fn refuses_a_path_the_file_cannot_hold() {
        let h = home();
        let odd = h.join(OsStr::from_bytes(b"caf\xe9")); // not UTF-8; it need not exist
        for typed in ["\n", "api\n"] {
            // the suggestion, then a path from there
            let r = run(&h, &odd, typed);
            assert_eq!(
                r.shown
                    .matches("its name is not valid UTF-8, so the config cannot hold it.")
                    .count(),
                1,
                "{}",
                r.shown
            );
            assert!(!h.join(".config").exists());
        }
    }

    #[test]
    fn a_config_is_whole_or_absent() {
        let h = home();
        let path = h.join("outbox/config.toml");
        let left = || std::fs::read_dir(h.join("outbox")).unwrap().count();
        let failed = save(&path, |f| {
            f.write_all(b"roots = [")?;
            assert!(!path.exists()); // an interruption here leaves no config
            Err(ErrorKind::StorageFull.into())
        });
        assert_eq!(
            (failed.unwrap_err().kind(), left()),
            (ErrorKind::StorageFull, 0)
        );

        // Something appears at the last moment: a config, then a dangling symlink.
        let taken = save(&path, |f| {
            std::fs::write(&path, "mine")?;
            f.write_all(b"ours")
        });
        assert_eq!(
            (taken.unwrap_err().kind(), left()),
            (ErrorKind::AlreadyExists, 1)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
        std::fs::remove_file(&path).unwrap();
        let taken = save(&path, |f| {
            std::os::unix::fs::symlink("nowhere", &path)?;
            f.write_all(b"ours")
        });
        assert_eq!(
            (taken.unwrap_err().kind(), left()),
            (ErrorKind::AlreadyExists, 1)
        );
        assert_eq!(std::fs::read_link(&path).unwrap(), Path::new("nowhere"));

        std::fs::remove_file(&path).unwrap();
        save(&path, |f| f.write_all(b"ours")).unwrap();
        assert_eq!(
            (std::fs::read_to_string(&path).unwrap().as_str(), left()),
            ("ours", 1)
        );
    }

    #[test]
    fn never_replaces_a_config() {
        let h = home();
        let path = h.join(".config/outbox/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "mine").unwrap(); // it appeared after outbox looked
        assert_eq!(
            run(&h, &h, "~/Work\n\n").saved.unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(h.join("elsewhere"), &path).unwrap();
        assert!(run(&h, &h, "~/Work\n\n").saved.is_err());
        assert!(!h.join("elsewhere").exists());
    }

    #[test]
    fn odd_names_survive_the_file_and_not_the_screen() {
        for name in [
            "a b",
            "it's \"so\" \\ n\u{e4}me",
            "''' # ]",
            "red \x1b[31m",
            "one, two",
            "new\nline",
        ] {
            let h = home();
            let odd = h.join(name);
            std::fs::create_dir_all(odd.join("api/.git")).unwrap();
            let r = run(&h, &odd, "\n\n"); // taking the suggestion
            assert!(!r.shown.contains('\x1b'), "{}", r.shown);
            assert_eq!(
                load(&h, &r).roots,
                [Root {
                    path: odd,
                    depth: DEFAULT_DEPTH
                }],
                "{name:?}"
            );
        }
    }

    #[test]
    fn every_character_survives_the_file() {
        let h = home();
        let outside = home();
        // No capitals, because macOS takes them for the small letters.
        let ascii = (1..=0x7f_u8).map(char::from);
        let ascii = ascii.filter(|&c| c != '/' && !c.is_ascii_uppercase());
        for c in ascii.chain(['\u{85}', '\u{2028}', '\u{202e}', '\u{feff}', '\u{1f468}']) {
            for place in [&h, &outside] {
                let folder = place.join(format!("{c}x{c}"));
                std::fs::create_dir_all(folder.join("api/.git")).unwrap();
                let r = run(&h, &folder, "\n\n");
                assert_eq!(load(&h, &r).roots[0].path, folder, "{c:?}");
                std::fs::remove_file(&r.config).unwrap();
            }
        }
    }

    #[test]
    fn takes_each_folder_once_however_it_is_written() {
        let h = home();
        std::os::unix::fs::symlink(h.join("Work"), h.join("link")).unwrap();
        let typed = format!(
            " ~/Work/ ,, Work, {}, ~/link, ~/Work/group, ~/Work/api\n\n",
            h.join("Work").display()
        );
        let r = run(&h, &h, &typed);
        let c = load(&h, &r);
        // A folder inside another one stays, since it is searched to its own depth. Each repo shows once.
        assert_eq!(
            c.roots.iter().map(|r| r.path.clone()).collect::<Vec<_>>(),
            [h.join("Work"), h.join("Work/group")]
        );
        assert_eq!(c.repos, [h.join("Work/api")]);
        assert!(r.shown.contains("Found 2 repos:"), "{}", r.shown);
    }

    #[test]
    fn suggests_a_folder_of_repos() {
        let h = home();
        std::fs::create_dir_all(h.join("Work/api/src")).unwrap();
        std::fs::create_dir_all(h.join(".git")).unwrap(); // a home folder kept in git changes nothing
        for (cwd, want) in [
            ("Work", Some("Work")),
            ("Work/api", Some("Work")),
            ("Work/api/src", Some("Work")),
            ("empty", Some("empty")),
            ("notes", None),
            ("", None),
            ("..", None),
            ("/", None),
        ] {
            let cwd = h.join(cwd).canonicalize().unwrap();
            assert_eq!(
                suggestion(&cwd, &h),
                want.map(|w| h.join(w)),
                "{}",
                cwd.display()
            );
        }
    }

    /// Run setup with these exact bytes typed.
    fn run_bytes(home: &Path, cwd: Option<&Path>, typed: &[u8]) -> Run {
        let source = Source {
            path: home.join(".config/outbox/config.toml"),
            home: home.into(),
        };
        let mut shown = vec![];
        let saved = setup(&source, cwd, &mut &typed[..], &mut || Ok(()), &mut shown);
        Run {
            saved,
            shown: String::from_utf8(shown).unwrap(),
            config: source.path,
        }
    }

    #[test]
    fn a_home_folder_behind_a_symlink_is_still_a_tilde() {
        let h = home();
        let outside = tempfile::tempdir().unwrap();
        let link = outside.path().join("link");
        std::os::unix::fs::symlink(&*h, &link).unwrap();
        // The suggestion, a full path to the real place, and one through the link.
        for typed in [
            "\n\n".to_owned(),
            format!("{}\n\n", h.join("Work").display()),
            format!("{}\n\n", link.join("Work").display()),
        ] {
            let r = run(&link, &h.join("Work"), &typed);
            assert!(
                r.shown.contains("Folders [~/Work]: ") && r.shown.contains("  ~/Work/api\n"),
                "{}",
                r.shown
            );
            assert_eq!(
                load(&link, &r).roots,
                [Root {
                    path: link.join("Work"),
                    depth: DEFAULT_DEPTH
                }]
            );
            assert!(
                std::fs::read_to_string(&r.config)
                    .unwrap()
                    .contains("\"~/Work\"")
            );
            std::fs::remove_file(&r.config).unwrap();
        }
    }

    #[test]
    fn without_a_current_folder_only_full_paths_work() {
        let h = home();
        let r = run_bytes(&h, None, b"Work\n~/Work\n\n");
        assert_eq!(r.shown.matches("Folders: ").count(), 2, "{}", r.shown);
        assert!(
            r.shown
                .contains("Cannot look in Work: there is no current folder\n"),
            "{}",
            r.shown
        );
        assert_eq!(load(&h, &r).roots.len(), 1);
    }

    #[test]
    fn a_typed_name_that_is_not_utf8_is_refused_like_any_other() {
        let h = home();
        let r = run_bytes(&h, Some(&h), b"~/caf\xe9\n~/Work\n\n");
        assert!(
            r.shown
                .contains("Cannot save ~/caf\u{fffd}: its name is not valid UTF-8"),
            "{}",
            r.shown
        );
        assert!(r.saved.unwrap());
    }

    #[test]
    fn commas_alone_name_no_folder() {
        let h = home();
        let r = run(&h, &h.join("Work"), ",\n");
        assert_eq!(
            r.shown.matches("Folders [~/Work]: ").count(),
            2,
            "{}",
            r.shown
        );
        assert!(!r.saved.unwrap());
    }
}
