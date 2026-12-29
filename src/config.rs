//! Read and check the config file.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;
use serde::Deserialize;
use toml::{Spanned, Value};

/// How many folders below a root are searched when the config does not say.
pub const DEFAULT_DEPTH: u8 = 3;

/// Shown when there is no config yet.
pub const EXAMPLE: &str = r#"depth = 3                     # default for every folder below
roots = [
  "~/Work",
  { path = "~/src", depth = 1 },
]
repos = ["~/notes"]           # one-off repos
exclude = ["~/Work/archive"]  # skips everything below it

[[rule]]
path = "~/Work/some-upstream"
push = false
"#;

/// The start of a path that is under the home folder.
const HOME_PREFIX: &str = "~/";

/// A folder to search for repos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// The folder, as a full path.
    pub path: PathBuf,
    /// How many folders below it are searched.
    pub depth: u8,
}

/// What may be done to the repos at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// The repo, or a folder that holds repos, as a full path.
    pub path: PathBuf,
    /// Whether they may be pushed.
    pub push: bool,
}

/// What the config file says, with every path made full.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// Folders to search.
    pub roots: Vec<Root>,
    /// Single repos to add.
    pub repos: Vec<PathBuf>,
    /// Paths to skip, with everything below them.
    pub exclude: Vec<PathBuf>,
    /// Rules for particular repos.
    pub rules: Vec<Rule>,
}

/// Why there is no config to use.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Nothing is at the path.
    #[error("no config at {}", .0.display())]
    Missing(PathBuf),
    /// Something is there that cannot be read.
    #[error("cannot read {}: {source}", path.display())]
    Unreadable {
        /// The config file.
        path: PathBuf,
        /// What the system said.
        source: io::Error,
    },
    /// The file holds a mistake.
    #[error("{} line {line}: {message}", path.display())]
    Invalid {
        /// The config file.
        path: PathBuf,
        /// The line at fault, counted from 1.
        line: usize,
        /// What is wrong there.
        message: String,
    },
}

/// Where the config is and what `~` means.
#[derive(Clone, Debug)]
pub struct Source {
    /// The config file.
    pub path: PathBuf,
    /// The home folder.
    pub home: PathBuf,
}

impl Source {
    /// Read the file and check all of it.
    pub fn load(&self) -> Result<Config, ConfigError> {
        let bytes = read_regular(&self.path).map_err(|source| {
            let path = self.path.clone();
            if source.kind() == io::ErrorKind::NotFound {
                ConfigError::Missing(path)
            } else {
                ConfigError::Unreadable { path, source }
            }
        })?;
        let invalid = |at: usize, message: String| ConfigError::Invalid {
            path: self.path.clone(),
            line: line_at(&bytes, at),
            message,
        };
        let text = str::from_utf8(&bytes)
            .map_err(|error| invalid(error.valid_up_to(), "not UTF-8 text".to_owned()))?;
        parse(text, &self.home).map_err(|mistake| invalid(mistake.at, mistake.message))
    }
}

/// The whole of a regular file, or of one that a symlink leads to. Anything
/// else is refused, because a pipe or a device can keep a read waiting for ever,
/// and Tab completion reads the config while a person types.
fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    // Without this flag, opening a pipe that has no writer waits for one.
    let mut file = fs::File::options()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits().cast_signed())
        .open(path)?;
    // Of the open file, so that the path cannot change in between.
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A mistake and the byte where it starts.
struct Mistake {
    at: usize,
    message: String,
}

/// The file as written. Positions are kept for the checks made after reading.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    depth: Option<u8>,
    #[serde(default)]
    roots: Vec<Spanned<Value>>,
    #[serde(default)]
    repos: Vec<Spanned<String>>,
    #[serde(default)]
    exclude: Vec<Spanned<String>>,
    #[serde(default, rename = "rule")]
    rules: Vec<RuleEntry>,
}

/// One `[[rule]]` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleEntry {
    path: Spanned<String>,
    push: bool,
}

fn parse(text: &str, home: &Path) -> Result<Config, Mistake> {
    let file: File = toml::from_str(text).map_err(|error| Mistake {
        at: error.span().map_or(0, |span| span.start),
        message: error.message().to_owned(),
    })?;
    let depth = file.depth.unwrap_or(DEFAULT_DEPTH);
    let path = |entry: Spanned<String>| {
        let at = entry.span().start;
        full_path(entry.get_ref(), home).map_err(|message| Mistake { at, message })
    };
    Ok(Config {
        roots: file
            .roots
            .into_iter()
            .map(|entry| {
                let at = entry.span().start;
                root(entry.into_inner(), depth, home).map_err(|message| Mistake { at, message })
            })
            .collect::<Result<_, _>>()?,
        repos: file.repos.into_iter().map(path).collect::<Result<_, _>>()?,
        exclude: file
            .exclude
            .into_iter()
            .map(path)
            .collect::<Result<_, _>>()?,
        rules: file
            .rules
            .into_iter()
            .map(|rule| {
                Ok(Rule {
                    path: path(rule.path)?,
                    push: rule.push,
                })
            })
            .collect::<Result<_, _>>()?,
    })
}

/// One entry of `roots`: a path, or a table with a path and its own depth.
/// Converted by hand because a serde untagged enum loses the message and the line.
fn root(value: Value, default_depth: u8, home: &Path) -> Result<Root, String> {
    let table = match value {
        Value::String(text) => {
            return Ok(Root {
                path: full_path(&text, home)?,
                depth: default_depth,
            });
        }
        Value::Table(table) => table,
        other => {
            return Err(format!(
                "a root is a path or {{ path, depth }}, found {}",
                other.type_str()
            ));
        }
    };
    if let Some(key) = table.keys().find(|key| *key != "path" && *key != "depth") {
        return Err(format!("unknown field `{key}`, expected `path` or `depth`"));
    }
    let path = match table.get("path") {
        Some(Value::String(text)) => full_path(text, home)?,
        Some(_) => return Err("`path` must be a string".to_owned()),
        None => return Err("missing field `path`".to_owned()),
    };
    let depth = match table.get("depth") {
        Some(&Value::Integer(number)) => u8::try_from(number)
            .map_err(|_| format!("invalid depth {number}, expected 0 to {}", u8::MAX))?,
        Some(_) => return Err("`depth` must be a whole number".to_owned()),
        None => default_depth,
    };
    Ok(Root { path, depth })
}

/// A path as written in the config, which starts with `~/` or `/`.
fn full_path(text: &str, home: &Path) -> Result<PathBuf, String> {
    if let Some(rest) = text.strip_prefix(HOME_PREFIX) {
        // A second slash would make the rest a full path, which replaces the home folder.
        Ok(home.join(rest.trim_start_matches('/')))
    } else if text.starts_with('/') {
        Ok(PathBuf::from(text))
    } else {
        Err(format!("path {text:?} must start with ~/ or /"))
    }
}

/// The line that holds this byte, counted from 1.
fn line_at(bytes: &[u8], at: usize) -> usize {
    1 + bytes.iter().take(at).filter(|&&byte| byte == b'\n').count()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn load_bytes(bytes: &[u8]) -> Result<Config, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, bytes).unwrap();
        Source {
            path,
            home: "/h".into(),
        }
        .load()
    }

    fn load(text: &str) -> Result<Config, ConfigError> {
        load_bytes(text.as_bytes())
    }

    /// Each row is a config, the line at fault and a part of the message.
    fn check_errors(rows: &[(&str, usize, &str)]) {
        for &(text, line, part) in rows {
            match load(text) {
                Err(ConfigError::Invalid {
                    line: l, message, ..
                }) => {
                    assert_eq!(l, line, "{text}: {message}");
                    assert!(message.contains(part), "{text}: {message}");
                }
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[test]
    fn reads_the_example() {
        let c = load(EXAMPLE).unwrap();
        assert_eq!(
            c.roots,
            [
                Root {
                    path: "/h/Work".into(),
                    depth: 3
                },
                Root {
                    path: "/h/src".into(),
                    depth: 1
                }
            ]
        );
        assert_eq!(c.repos, [PathBuf::from("/h/notes")]);
        assert_eq!(c.exclude, [PathBuf::from("/h/Work/archive")]);
        assert_eq!(
            c.rules,
            [Rule {
                path: "/h/Work/some-upstream".into(),
                push: false
            }]
        );
    }

    #[test]
    fn errors_name_the_line() {
        check_errors(&[
            ("depth = 3\nrots = []\n", 2, "rots"),
            ("depth = -1\n", 1, "-1"),
            (
                "roots = [\n\"~/a\",\n{ path = \"~/b\", dept = 1 },\n]\n",
                3,
                "dept",
            ),
            ("repos = [\n\"~/a\",\n\"rel\",\n]\n", 3, "rel"),
            ("repos = [\n\"~/a\",\n3,\n]\n", 3, "string"),
            ("[[rule]]\npath = \"~/a\"\npsh = false\n", 3, "psh"),
            ("a ==", 1, "="),
        ]);
    }

    #[test]
    fn a_rule_that_is_not_whole_is_refused() {
        check_errors(&[
            ("\n[[rule]]\npush = false\n", 2, "path"),
            ("\n[[rule]]\npath = \"~/a\"\n", 2, "push"),
            ("[[rule]]\npath = \"~/a\"\npush = \"false\"\n", 3, "boolean"),
            ("[[rule]]\npath = \"rel\"\npush = false\n", 2, "rel"),
            (
                "[[rule]]\npath = \"~/a\"\npush = false\npush = true\n",
                4,
                "duplicate",
            ),
            ("\n[[rules]]\npath = \"~/a\"\npush = false\n", 2, "rules"),
            ("\n[rule]\npath = \"~/a\"\npush = false\n", 2, "sequence"),
        ]);
    }

    #[test]
    fn a_bad_root_is_refused() {
        check_errors(&[
            ("roots = [\n{ path = \"~/a\", depth = -1 },\n]\n", 2, "-1"),
            ("roots = [\n{ path = \"~/a\", depth = 256 },\n]\n", 2, "256"),
            (
                "roots = [\n{ path = \"~/a\", depth = \"1\" },\n]\n",
                2,
                "depth",
            ),
            ("roots = [\n{ depth = 1 },\n]\n", 2, "path"),
            ("roots = [\n{ path = 1 },\n]\n", 2, "string"),
            ("roots = [\n3,\n]\n", 2, "path"),
            ("roots = [\n{ path = \"rel\" },\n]\n", 2, "rel"),
            ("roots = [\n\"rel\",\n]\n", 2, "rel"),
            ("\ndepth = 256\n", 2, "256"),
        ]);
    }

    #[test]
    fn a_path_is_full_or_under_home() {
        check_errors(&[
            ("roots = [\n\"~\",\n]\n", 2, "~/"),
            ("repos = [\"~user/x\"]\n", 1, "~user/x"),
            ("exclude = [\"\"]\n", 1, "~/"),
            ("exclude = [\"$HOME/a\"]\n", 1, "$HOME/a"),
        ]);
        let c = load("repos = [\"/srv/api\", \"~/\", \"~//website\"]\n").unwrap();
        assert_eq!(c.repos, ["/srv/api", "/h", "/h/website"].map(PathBuf::from));
    }

    #[test]
    fn windows_line_endings_count_once() {
        check_errors(&[
            ("depth = 3\r\n\r\nrots = []\r\n", 3, "rots"),
            ("repos = [\r\n\"~/a\",\r\n\"rel\",\r\n]\r\n", 3, "rel"),
            (
                "\r\n[[rule]]\r\npath = \"~/a\"\r\npsh = false\r\n",
                4,
                "psh",
            ),
        ]);
    }

    #[test]
    fn the_folder_depth_may_follow_the_folders() {
        let c = load("roots = [\"~/a\"]\ndepth = 5\n").unwrap();
        assert_eq!(
            c.roots,
            [Root {
                path: "/h/a".into(),
                depth: 5
            }]
        );
    }

    #[test]
    fn an_empty_file_names_nothing() {
        assert_eq!(load("").unwrap(), Config::default());
    }

    #[test]
    fn a_file_that_is_not_utf8_names_the_line() {
        match load_bytes(b"depth = 3\n# \xff\n") {
            Err(ConfigError::Invalid { line, message, .. }) => {
                assert_eq!(line, 2);
                assert!(message.contains("UTF-8"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_missing_file_is_its_own_error() {
        let source = Source {
            path: "/nope/c.toml".into(),
            home: "/h".into(),
        };
        assert!(matches!(source.load(), Err(ConfigError::Missing(_))));
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source {
            path: dir.path().to_owned(),
            home: "/h".into(),
        };
        assert!(matches!(source.load(), Err(ConfigError::Unreadable { .. })));
    }
}
