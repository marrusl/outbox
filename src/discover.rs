//! Find the repos the config names, label them, and look names up.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::config::{Config, ConfigError, Source};
use crate::text::Clean;

/// What makes a folder a repo, when it is a folder itself.
const GIT_FOLDER: &str = ".git";
/// How alike two words must be for one to be suggested for the other, from 0 to 1.
const CLOSE_ENOUGH: f64 = 0.8;

/// A repo the config finds, or an entry of the config that finds nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    /// Full path with symlinks resolved. This is the repo's identity.
    pub path: PathBuf,
    /// The name in the table: the folder name, or more of the path if that is shared.
    pub label: Clean,
    /// Whether the rules let it be pushed. Never true for a missing entry.
    pub may_push: bool,
    /// Listed in the config but not there, or not a repo. Also a rule whose path
    /// is not there, and a `push = false` rule that covers no repo in the list,
    /// unless its path is excluded.
    pub missing: bool,
}

/// Every repo the config finds, by label ignoring case, with missing entries included. Runs no git.
pub fn discover(config: &Config) -> Vec<Repo> {
    // Each path once, with whether it is missing.
    let mut found = BTreeMap::new();
    // An excluded path that is not there has nothing to hide.
    let exclude: Vec<_> = config
        .exclude
        .iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect();
    for root in &config.roots {
        match listable(&root.path) {
            Ok(path) => {
                for repo in walk(path, root.depth, &exclude) {
                    found.insert(repo, false);
                }
            }
            Err(path) => {
                found.insert(path, true);
            }
        }
    }
    for listed in &config.repos {
        let (path, missing) = match listed.canonicalize() {
            Ok(path) => {
                let missing = !is_repo(&path);
                (path, missing)
            }
            Err(_) => (listed.clone(), true),
        };
        found.insert(path, missing);
    }
    let (protected, not_there) = rule_folders(config);
    found.extend(not_there.into_iter().map(|path| (path, true)));
    // A rule that protects nothing may be meant for a repo that can still be pushed.
    let idle: Vec<_> = protected
        .iter()
        .filter(|folder| !exclude.iter().any(|path| folder.path.starts_with(path)))
        .filter(|folder| {
            !found
                .iter()
                .any(|(path, missing)| !missing && folder.covers(path))
        })
        .map(|folder| folder.path.clone())
        .collect();
    found.extend(idle.into_iter().map(|path| (path, true)));

    let (paths, missing): (Vec<_>, Vec<_>) = found.into_iter().unzip();
    let labels = label_all(&paths);
    let mut repos: Vec<_> = paths
        .into_iter()
        .zip(missing)
        .zip(labels)
        .map(|((path, missing), label)| Repo {
            may_push: allows_push(&protected, &path, missing),
            path,
            label,
            missing,
        })
        .collect();
    repos.sort_by_cached_key(|repo| repo.label.as_str().to_lowercase());
    repos
}

/// Set `may_push` of repos found earlier to what the config says now. Searches
/// no folders and runs no git, so labels and missing entries stay as they are.
///
/// After an error the repos are as before. The caller must then push none of
/// them.
pub fn reread_push_rules(source: &Source, repos: &mut [Repo]) -> Result<(), ConfigError> {
    apply_push_rules(&source.load()?, repos);
    Ok(())
}

fn apply_push_rules(config: &Config, repos: &mut [Repo]) {
    let (protected, _) = rule_folders(config);
    for repo in repos {
        repo.may_push = allows_push(&protected, &repo.path, repo.missing);
    }
}

/// The folders that `push = false` rules name, and the path of every rule, of
/// either kind, that is not there.
fn rule_folders(config: &Config) -> (Vec<Folder>, Vec<PathBuf>) {
    let (mut protected, mut not_there) = (Vec::new(), Vec::new());
    for rule in &config.rules {
        match Folder::new(&rule.path) {
            Ok(folder) if !rule.push => protected.push(folder),
            Ok(_) => {}
            Err(_) => not_there.push(rule.path.clone()),
        }
    }
    (protected, not_there)
}

fn allows_push(protected: &[Folder], path: &Path, missing: bool) -> bool {
    !missing && !protected.iter().any(|folder| folder.covers(path))
}

/// A root with symlinks resolved, or the path to show as missing. A root that
/// is a repo is never listed, so it does not have to be readable.
fn listable(root: &Path) -> Result<PathBuf, PathBuf> {
    let path = root.canonicalize().map_err(|_| root.to_owned())?;
    if is_repo(&path) || fs::read_dir(&path).is_ok() {
        Ok(path)
    } else {
        Err(path)
    }
}

/// The repos at or below `root`, at most `depth` folders down. Stops at each
/// repo, and passes over hidden folders, symlinks and what cannot be listed.
fn walk(root: PathBuf, depth: u8, exclude: &[PathBuf]) -> Vec<PathBuf> {
    let mut repos = Vec::new();
    let mut waiting = vec![(root, depth)];
    while let Some((folder, depth)) = waiting.pop() {
        if exclude.iter().any(|path| folder.starts_with(path)) {
            continue;
        }
        if is_repo(&folder) {
            repos.push(folder);
            continue;
        }
        let Some(depth) = depth.checked_sub(1) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        waiting.extend(
            entries
                .flatten()
                // The type of the entry itself, so a symlink is not a folder.
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
                .map(|entry| (entry.path(), depth)),
        );
    }
    repos
}

/// Whether `.git` is itself a folder. In a linked worktree or a submodule it is
/// a file. A symlink does not count either: it leads to another repo's commits,
/// which a rule on that repo would not protect here.
pub(crate) fn is_repo(folder: &Path) -> bool {
    fs::symlink_metadata(folder.join(GIT_FOLDER)).is_ok_and(|git| git.is_dir())
}

/// A path that a rule names, known by more than how it is written.
struct Folder {
    path: PathBuf,
    id: (u64, u64),
    /// The nearest folder at or above it with a `.git`, by its id.
    git_holder: Option<(u64, u64)>,
}

impl Folder {
    fn new(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let id = disk_id(&path)?;
        // A `.git` of any kind ends the search, so a rule on a linked worktree
        // or a nested repo does not reach the repo around it.
        let git_holder = path
            .ancestors()
            .find(|folder| fs::symlink_metadata(folder.join(GIT_FOLDER)).is_ok())
            .and_then(|folder| disk_id(folder).ok());
        Ok(Self {
            path,
            id,
            git_holder,
        })
    }

    /// Whether the repo at `path` is this folder, below it or the one that
    /// holds it. The ids matter because one
    /// folder can have two resolved paths: macOS also shows its data disk at
    /// `/System/Volumes/Data`, and Linux has bind mounts.
    fn covers(&self, path: &Path) -> bool {
        path.starts_with(&self.path)
            || path
                .ancestors()
                .any(|folder| disk_id(folder).is_ok_and(|id| id == self.id))
            || disk_id(path).is_ok_and(|id| Some(id) == self.git_holder)
    }
}

/// The disk and the number on it that tell one file or folder from all others.
fn disk_id(path: &Path) -> io::Result<(u64, u64)> {
    let data = fs::metadata(path)?;
    Ok((data.dev(), data.ino()))
}

/// A label for each path: the folder name, or as much more of the path as tells
/// it from the others with that name.
fn label_all(paths: &[PathBuf]) -> Vec<Clean> {
    let names: Vec<_> = paths
        .iter()
        .map(|path| path_end(path, 1).as_str().to_lowercase())
        .collect();
    paths
        .iter()
        .enumerate()
        .map(|(at, path)| {
            let parts = (0..paths.len())
                .filter(|&other| other != at && names[other] == names[at])
                .map(|other| parts_needed(path, &paths[other]))
                .max();
            path_end(path, parts.unwrap_or(1))
        })
        .collect()
}

/// How many parts of two paths with the same folder name tell them apart,
/// ignoring case if that is possible. All of them if nothing does.
fn parts_needed(one: &Path, two: &Path) -> usize {
    let all = one.components().count().max(two.components().count());
    let ends = |parts| (path_end(one, parts), path_end(two, parts));
    let differ_ignoring_case = |&parts: &usize| {
        let (one, two) = ends(parts);
        one.as_str().to_lowercase() != two.as_str().to_lowercase()
    };
    let differ = |&parts: &usize| {
        let (one, two) = ends(parts);
        one != two
    };
    (2..=all)
        .find(differ_ignoring_case)
        .or_else(|| (2..=all).find(differ))
        .unwrap_or(all)
}

/// The last `parts` parts of a path, or all of it if it has fewer.
fn path_end(path: &Path, parts: usize) -> Clean {
    let all: Vec<_> = path.components().collect();
    let end: PathBuf = all[all.len().saturating_sub(parts)..].iter().collect();
    Clean::new(&end.to_string_lossy())
}

/// Why a name typed by a person does not pick one repo.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    /// No repo has this name.
    #[error("no repo named \"{name}\".{}", closest.as_ref().map(|c| format!(" Did you mean {c}?")).unwrap_or_default())]
    Unknown {
        /// What was typed.
        name: Clean,
        /// The label most like it, if any is close.
        closest: Option<Clean>,
    },
    /// More than one repo has this name.
    #[error("\"{name}\" matches {}", matches.iter().map(Clean::as_str).collect::<Vec<_>>().join(", "))]
    Ambiguous {
        /// What was typed.
        name: Clean,
        /// The labels it fits.
        matches: Vec<Clean>,
    },
}

/// Look up names, each repo once, in the order given. No names means every repo.
pub fn resolve(repos: &[Repo], names: &[String]) -> Result<Vec<Repo>, NameError> {
    if names.is_empty() {
        return Ok(repos.to_vec());
    }
    let mut picked: Vec<Repo> = Vec::new();
    for name in names {
        let repo = look_up(repos, name)?;
        if !picked.iter().any(|seen| seen.path == repo.path) {
            picked.push(repo.clone());
        }
    }
    Ok(picked)
}

/// The one repo with this name: by its exact label, then ignoring case, then by
/// the last part of its label.
fn look_up<'a>(repos: &'a [Repo], name: &str) -> Result<&'a Repo, NameError> {
    let lower = name.to_lowercase();
    let last_part = |label: &str| label.rsplit('/').next().map(str::to_lowercase);
    let levels: [&dyn Fn(&str) -> bool; 3] = [
        &|label| label == name,
        &|label| label.to_lowercase() == lower,
        &|label| last_part(label).as_ref() == Some(&lower),
    ];
    for fits in levels {
        let hits: Vec<_> = repos
            .iter()
            .filter(|repo| fits(repo.label.as_str()))
            .collect();
        match hits[..] {
            [] => {}
            [repo] => return Ok(repo),
            _ => {
                return Err(NameError::Ambiguous {
                    name: Clean::new(name),
                    matches: hits.iter().map(|repo| repo.label.clone()).collect(),
                });
            }
        }
    }
    Err(NameError::Unknown {
        name: Clean::new(name),
        closest: closest(name, repos.iter().map(|repo| repo.label.as_str())).map(Clean::new),
    })
}

/// The most similar candidate, ignoring case, if any is close.
pub fn closest<'a>(word: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let word = word.to_lowercase();
    candidates
        .map(|candidate| {
            let likeness = strsim::jaro_winkler(&word, &candidate.to_lowercase());
            (likeness, candidate)
        })
        .filter(|(likeness, _)| *likeness >= CLOSE_ENOUGH)
        .max_by(|(one, _), (two, _)| one.total_cmp(two))
        .map(|(_, candidate)| candidate)
}

#[cfg(test)]
mod tests {
    use std::ops::Deref;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::config::{Root, Rule};

    /// Folders in a temporary place, removed when this is dropped.
    struct Tree {
        path: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Deref for Tree {
        type Target = PathBuf;

        fn deref(&self) -> &PathBuf {
            &self.path
        }
    }

    fn tree(folders: &[&str]) -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        for folder in folders {
            std::fs::create_dir_all(path.join(folder)).unwrap();
        }
        Tree { path, _dir: dir }
    }

    fn labels(repos: &[Repo]) -> Vec<String> {
        repos.iter().map(|r| r.label.to_string()).collect()
    }

    /// Each repo as its label, whether it may be pushed and whether it is missing.
    fn rows(config: &Config) -> Vec<(String, bool, bool)> {
        discover(config)
            .into_iter()
            .map(|r| (r.label.to_string(), r.may_push, r.missing))
            .collect()
    }

    fn root(path: PathBuf, depth: u8) -> Root {
        Root { path, depth }
    }

    fn no_push(path: PathBuf) -> Rule {
        Rule { path, push: false }
    }

    #[test]
    fn walks_to_the_depth_and_no_further() {
        let t = tree(&[
            "w/a/.git",
            "w/g/b/.git",
            "w/g/h/c/.git",
            "w/g/h/i/d/.git",
            "w/.hid/e/.git",
            "w/a/inner/.git",
            "w/old/f/.git",
        ]);
        std::fs::create_dir_all(t.join("w/tree")).unwrap();
        std::fs::write(t.join("w/tree/.git"), "gitdir: elsewhere").unwrap(); // a linked worktree
        symlink(t.join("w/a"), t.join("w/link")).unwrap();
        let mut c = Config {
            roots: vec![root(t.join("w"), 3)],
            exclude: vec![t.join("w/old")],
            ..Config::default()
        };
        assert_eq!(labels(&discover(&c)), ["a", "b", "c"]);
        c.roots[0].depth = 1;
        assert_eq!(labels(&discover(&c)), ["a"]);
        c.repos = vec![
            t.join("w/a/inner"),
            t.join("w/a"),
            t.join("w/tree"),
            t.join("gone"),
        ];
        let found = discover(&c);
        assert_eq!(labels(&found), ["a", "gone", "inner", "tree"]);
        assert_eq!(
            found.iter().map(|r| r.missing).collect::<Vec<_>>(),
            [false, true, false, true]
        );
    }

    #[test]
    fn a_rule_covers_its_path_and_below_and_a_bad_path_shows() {
        let t = tree(&["w/up/a/.git", "w/b/.git"]);
        let c = Config {
            roots: vec![root(t.join("w"), 3)],
            rules: vec![no_push(t.join("w/up")), no_push(t.join("w/typo"))],
            ..Config::default()
        };
        assert_eq!(
            rows(&c),
            [
                ("a".into(), false, false),
                ("b".into(), true, false),
                ("typo".into(), false, true)
            ]
        );
    }

    #[test]
    fn rules_can_be_applied_again_without_a_search() {
        let t = tree(&["w/up/a/.git", "w/b/.git"]);
        let with = |rules| Config {
            roots: vec![root(t.join("w"), 3)],
            repos: vec![t.join("gone")],
            rules,
            ..Config::default()
        };
        let (free, ruled) = (with(vec![]), with(vec![no_push(t.join("w/up"))]));
        for (before, now) in [(&free, &ruled), (&ruled, &free)] {
            let mut repos = discover(before);
            apply_push_rules(now, &mut repos);
            assert_eq!(repos, discover(now));
        }
        // Only the permission changes, whatever else the config says now.
        let mut repos = discover(&free);
        apply_push_rules(&Config::default(), &mut repos);
        assert_eq!(repos, discover(&free));
    }

    #[test]
    fn a_rule_holds_however_its_path_is_written() {
        let t = tree(&["w/up/.git", "w/upper/.git", "w/other"]);
        symlink(t.join("w"), t.join("link")).unwrap();
        symlink(t.join("w/up"), t.join("direct")).unwrap();
        for written in [
            "w/up",
            "w/up/",
            "w//./up",
            "w/other/../up",
            "link/up",
            "link/../w/up",
            "direct",
        ] {
            // The repo is found through a plain root, through a symlink and by name.
            for (roots, repos) in [
                (vec![root(t.join("w"), 1)], vec![]),
                (vec![root(t.join("link"), 1)], vec![]),
                (vec![], vec![t.join("direct"), t.join("link/upper")]),
            ] {
                let c = Config {
                    roots,
                    repos,
                    rules: vec![no_push(t.join(written))],
                    ..Config::default()
                };
                assert_eq!(
                    rows(&c),
                    [("up".into(), false, false), ("upper".into(), true, false)],
                    "{written}: {c:?}"
                );
            }
        }
    }

    #[test]
    fn a_rule_inside_a_repo_protects_that_repo_only() {
        let t = tree(&[
            "w/api/.git",
            "w/api/src/deep",
            "w/api/notes/.git",
            "w/api/tree/src",
            "w/website/.git",
        ]);
        std::fs::write(t.join("w/api/file"), "").unwrap();
        std::fs::write(t.join("w/api/tree/.git"), "gitdir: elsewhere").unwrap(); // a linked worktree
        // Each rule, whether `api` and the `notes` inside it may be pushed, and
        // the row for a rule that covers no repo.
        let wrong: Vec<_> = [
            ("w/api/.git", false, false, true, None),
            ("w/api/src", false, false, true, None),
            ("w/api/src/deep", false, false, true, None),
            ("w/api/file", false, false, true, None),
            ("w/api", false, false, false, None),
            ("w/api/notes", false, true, false, None),
            ("w/api/notes/.git", false, true, false, None),
            ("w/api/tree", false, true, true, Some("tree")),
            ("w/api/tree/src", false, true, true, Some("src")),
            ("w/api/src", true, true, true, None),
        ]
        .into_iter()
        .filter_map(|(path, push, api, notes, row)| {
            let c = Config {
                roots: vec![root(t.join("w"), 1)],
                repos: vec![t.join("w/api/notes")],
                rules: vec![Rule {
                    path: t.join(path),
                    push,
                }],
                ..Config::default()
            };
            let mut want = vec![
                ("api".to_owned(), api, false),
                ("notes".to_owned(), notes, false),
                ("website".to_owned(), true, false),
            ];
            want.extend(row.map(|row| (row.to_owned(), false, true)));
            want.sort();
            let got = rows(&c);
            (got != want).then_some((path, push, got))
        })
        .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_push_rule_that_protects_nothing_shows() {
        let t = tree(&[
            "w/api/.git",
            "w/api/tree",
            "w/website",
            "w/group/one/two",
            "w/old/notes/.git",
        ]);
        std::fs::write(t.join("w/api/tree/.git"), "gitdir: elsewhere").unwrap(); // a linked worktree
        symlink(t.join("w/website"), t.join("w/link")).unwrap();
        // Each rule, whether `api` may be pushed, and the row the rule adds.
        let wrong: Vec<_> = [
            ("w/website", false, true, Some("w/website")),
            ("w/link", false, true, Some("w/website")),
            ("w/group", false, true, Some("w/group")),
            ("w/api/tree", false, true, Some("w/api/tree")),
            // Left out on purpose.
            ("w/old", false, true, None),
            ("w/old/notes", false, true, None),
            // Protects nothing, and does not say it does.
            ("w/website", true, true, None),
            // These cover `api`.
            ("w/api", false, false, None),
            ("w/api/.git", false, false, None),
            ("w", false, false, None),
        ]
        .into_iter()
        .filter_map(|(path, push, api, row)| {
            let c = Config {
                roots: vec![root(t.join("w"), 3)],
                exclude: vec![t.join("w/old")],
                rules: vec![Rule {
                    path: t.join(path),
                    push,
                }],
                ..Config::default()
            };
            let mut want = vec![(t.join("w/api"), api, false)];
            want.extend(row.map(|row| (t.join(row), false, true)));
            want.sort();
            let mut got: Vec<_> = discover(&c)
                .into_iter()
                .map(|r| (r.path, r.may_push, r.missing))
                .collect();
            got.sort();
            (got != want).then_some((path, push, got))
        })
        .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_missing_row_does_not_count_as_protected() {
        let t = tree(&["w/api/.git", "w/website"]);
        let c = Config {
            roots: vec![root(t.join("w"), 1)],
            repos: vec![t.join("w/website/gone")],
            rules: vec![no_push(t.join("w/website"))],
            ..Config::default()
        };
        assert_eq!(
            rows(&c),
            [
                ("api".into(), true, false),
                ("gone".into(), false, true),
                ("website".into(), false, true)
            ]
        );
    }

    #[test]
    fn a_rule_holds_in_another_letter_case() {
        let t = tree(&["w/up/.git"]);
        let c = Config {
            roots: vec![root(t.join("w"), 1)],
            rules: vec![no_push(t.join("W/Up"))],
            ..Config::default()
        };
        if t.join("W/Up").exists() {
            assert_eq!(rows(&c), [("up".into(), false, false)]);
        } else {
            // Letter case matters on this disk, so the rule names nothing and shows.
            let mut got: Vec<_> = discover(&c)
                .into_iter()
                .map(|r| (r.path, r.may_push, r.missing))
                .collect();
            got.sort();
            assert_eq!(
                got,
                [(t.join("W/Up"), false, true), (t.join("w/up"), true, false)]
            );
        }
    }

    #[test]
    fn a_rule_holds_through_a_second_mount_of_the_disk() {
        // macOS shows its data disk here as well as at `/`, and resolving a
        // path does not turn one into the other. Other systems have no such path.
        let t = tree(&["w/up/.git"]);
        let second = PathBuf::from("/System/Volumes/Data").join(t.strip_prefix("/").unwrap());
        if !second.exists() {
            return;
        }
        for (searched, ruled) in [(&*t, &second), (&second, &*t)] {
            for rule in ["w/up", "w"] {
                let c = Config {
                    roots: vec![root(searched.join("w"), 1)],
                    rules: vec![no_push(ruled.join(rule))],
                    ..Config::default()
                };
                assert_eq!(rows(&c), [("up".into(), false, false)], "{c:?}");
            }
        }
    }

    #[test]
    fn rules_that_disagree_block_the_push() {
        let t = tree(&["w/up/.git"]);
        for (one, two) in [("w/up", "w/up"), ("w", "w/up"), ("w/up", "w")] {
            for push in [true, false] {
                let c = Config {
                    roots: vec![root(t.join("w"), 1)],
                    rules: vec![
                        Rule {
                            path: t.join(one),
                            push,
                        },
                        Rule {
                            path: t.join(two),
                            push: !push,
                        },
                    ],
                    ..Config::default()
                };
                assert_eq!(rows(&c), [("up".into(), false, false)], "{c:?}");
            }
        }
    }

    #[test]
    fn a_rule_covers_a_listed_repo_that_the_search_leaves_out() {
        let t = tree(&["w/old/.git", "w/g/deep/.git"]);
        let c = Config {
            roots: vec![root(t.join("w"), 1)],
            repos: vec![t.join("w/old"), t.join("w/g/deep")],
            exclude: vec![t.join("w/old")],
            rules: vec![no_push(t.join("w/old")), no_push(t.join("w/g/deep"))],
        };
        assert_eq!(
            rows(&c),
            [("deep".into(), false, false), ("old".into(), false, false)]
        );
    }

    #[test]
    fn a_root_may_be_a_repo_or_be_missing() {
        let t = tree(&["api/.git", "api/inner/.git", "empty"]);
        std::fs::write(t.join("file"), "").unwrap();
        symlink(t.join("loop"), t.join("loop")).unwrap();
        for depth in [0, 3] {
            let c = Config {
                roots: ["api", "empty", "file", "gone", "loop"]
                    .map(|name| root(t.join(name), depth))
                    .into(),
                ..Config::default()
            };
            assert_eq!(
                rows(&c),
                [
                    ("api".into(), true, false),
                    ("file".into(), false, true),
                    ("gone".into(), false, true),
                    ("loop".into(), false, true)
                ]
            );
        }
    }

    #[test]
    fn a_root_inside_another_keeps_its_own_depth() {
        let t = tree(&["w/a/.git", "w/g/b/.git", "w/g/h/c/.git"]);
        let mut roots = vec![root(t.join("w"), 1), root(t.join("w/g"), 2)];
        for _ in 0..2 {
            let c = Config {
                roots: roots.clone(),
                ..Config::default()
            };
            assert_eq!(labels(&discover(&c)), ["a", "b", "c"]);
            roots.reverse();
        }
    }

    #[test]
    fn a_git_folder_that_is_a_symlink_does_not_count() {
        // It would push another repo's commits past the rule on that repo.
        let t = tree(&["w/up/.git", "w/alias"]);
        symlink(t.join("w/up/.git"), t.join("w/alias/.git")).unwrap();
        let c = Config {
            roots: vec![root(t.join("w"), 1)],
            rules: vec![no_push(t.join("w/up"))],
            ..Config::default()
        };
        assert_eq!(rows(&c), [("up".into(), false, false)]);
    }

    #[test]
    fn shared_names_get_more_path() {
        let t = tree(&["one/api/.git", "two/API/.git", "two/web/.git"]);
        let c = Config {
            roots: vec![root(t.clone(), 2)],
            ..Config::default()
        };
        assert_eq!(labels(&discover(&c)), ["one/api", "two/API", "web"]);
    }

    #[test]
    fn labels_take_only_the_path_they_need() {
        for (paths, want) in [
            (
                &["/s/one/x/api", "/s/two/x/api", "/s/api"][..],
                &["one/x/api", "two/x/api", "s/api"][..],
            ),
            (&["/api", "/s/api"], &["/api", "s/api"]),
            // Only letter case differs, however much of the path is shown.
            (&["/s/x/Web", "/s/x/web"], &["x/Web", "x/web"]),
            (
                &["/s/ONE/x/web", "/s/one/x/web"],
                &["ONE/x/web", "one/x/web"],
            ),
            // The same once cleaned, so nothing can tell them apart.
            (&["/s/api", "/s/a\u{200e}pi"], &["/s/api", "/s/api"]),
            (&["/"], &["/"]),
        ] {
            let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            let got: Vec<_> = label_all(&paths).iter().map(Clean::to_string).collect();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn looks_names_up() {
        let repo = |l: &str| Repo {
            path: l.into(),
            label: Clean::new(l),
            may_push: true,
            missing: false,
        };
        let all = [
            repo("inventory"),
            repo("one/api"),
            repo("status"),
            repo("two/api"),
            repo("x/Web"),
            repo("x/web"),
        ];
        let find = |names: &[&str]| {
            resolve(
                &all,
                &names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .map(|r| labels(&r))
        };
        assert_eq!(find(&[]).unwrap().len(), 6);
        assert_eq!(
            find(&["INVENTORY", "inventory", "status"]).unwrap(),
            ["inventory", "status"]
        );
        assert_eq!(find(&["x/web"]).unwrap(), ["x/web"]); // the exact spelling wins
        assert_eq!(
            find(&["inventroy"]).unwrap_err().to_string(),
            "no repo named \"inventroy\". Did you mean inventory?"
        );
        assert_eq!(
            find(&["zzzzz"]).unwrap_err().to_string(),
            "no repo named \"zzzzz\"."
        );
        assert_eq!(
            find(&["api"]).unwrap_err().to_string(),
            "\"api\" matches one/api, two/api"
        );
    }

    #[test]
    fn repos_that_look_the_same_are_never_picked_by_name() {
        let repo = |path: &str| Repo {
            path: path.into(),
            label: Clean::new("api"),
            may_push: true,
            missing: false,
        };
        assert!(matches!(
            resolve(&[repo("/one"), repo("/two")], &["api".to_owned()]),
            Err(NameError::Ambiguous { matches, .. }) if matches.len() == 2
        ));
    }
}
