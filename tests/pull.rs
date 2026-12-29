//! Pulling one repo, fast-forward only. Every remote is a bare repo in a
//! temporary folder.

mod support;

use std::path::Path;
use std::thread;
use std::time::Duration;

use outbox::batch::{BatchEvent, Job, Outcome, Report, run_batch};
use outbox::git::Stop;
use outbox::pull::pull;
use outbox::status::{Block, read};
use support::{World, behind, repo_at};

/// Pull what a fresh read allows, and return the report. There is no config,
/// because a pull does not depend on it.
fn pull_one(w: &World, path: &Path) -> Report {
    let target = read(&w.git(), &repo_at(path)).pull.unwrap();
    let mut reports = Vec::new();
    let jobs = vec![Job::Pull(target)];
    run_batch(
        &w.git(),
        &w.source(),
        jobs,
        &Stop::default(),
        &mut |event| {
            if let BatchEvent::Finished(report) = event {
                reports.push(report);
            }
        },
    );
    assert_eq!(reports.len(), 1);
    reports.remove(0)
}

#[test]
fn fast_forwards_and_keeps_local_edits() {
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    std::fs::write(r.join("mine"), "edit").unwrap();
    w.sh(&r, &["tag", "main"]); // a confusing name
    let report = pull_one(&w, &r);
    assert_eq!(report.outcome, Outcome::Pulled(1));
    assert_eq!(
        w.sh(&r, &["rev-parse", "HEAD"]),
        w.remote_tip("api", "main")
    );
    assert_eq!(std::fs::read_to_string(r.join("mine")).unwrap(), "edit");
    assert_eq!(pull_one(&w, &r).outcome, Outcome::UpToDate);
    w.sh(&r, &["remote", "set-url", "origin", "/gone"]);
    assert_eq!(pull_one(&w, &r).outcome, Outcome::FetchFailed);
}

#[test]
fn edits_to_tracked_files_survive() {
    let w = World::new();
    let r = behind(&w, "api", "notes");
    assert_eq!(pull_one(&w, &r).outcome, Outcome::Pulled(1));
    // Both files are tracked now. The next commit touches neither.
    let other = w.path().join("elsewhere/api");
    std::fs::write(other.join("theirs"), "theirs\n").unwrap();
    w.sh(&other, &["add", "theirs"]);
    w.commit(&other, "more");
    w.sh(&other, &["push", "-q"]);

    std::fs::write(r.join("base"), "unstaged").unwrap();
    std::fs::write(r.join("notes"), "staged").unwrap();
    w.sh(&r, &["add", "notes"]);
    assert_eq!(pull_one(&w, &r).outcome, Outcome::Pulled(1));
    assert!(r.join("theirs").exists());
    let kept = |file: &str| std::fs::read_to_string(r.join(file)).unwrap();
    assert_eq!(
        (kept("base"), kept("notes")),
        ("unstaged".into(), "staged".into())
    );
    assert_eq!(w.sh(&r, &["diff", "--name-only"]), "base");
    assert_eq!(w.sh(&r, &["diff", "--cached", "--name-only"]), "notes");
    assert_eq!(w.sh(&r, &["show", ":notes"]), "staged");
}

#[test]
fn refusals_change_nothing() {
    for (name, prepare) in [
        (
            "overlap",
            (|w, r| {
                w.sh(r, &["config", "merge.autoStash", "true"]);
                std::fs::write(r.join("base"), "mine").unwrap();
            }) as fn(&World, &Path),
        ),
        ("diverged", |w, r| {
            w.commit(r, "ours");
        }),
        ("locked", |_, r| {
            std::fs::write(r.join(".git/index.lock"), "").unwrap()
        }),
    ] {
        let w = World::new();
        let r = behind(&w, name, "base"); // "base" is a tracked file
        prepare(&w, &r);
        let before = (
            w.sh(&r, &["rev-parse", "HEAD"]),
            std::fs::read(r.join("base")).unwrap(),
        );
        let report = pull_one(&w, &r);
        assert_eq!(report.outcome, Outcome::PullFailed, "{name}");
        assert!(!report.output.is_empty(), "{name}");
        assert_eq!(
            (
                w.sh(&r, &["rev-parse", "HEAD"]),
                std::fs::read(r.join("base")).unwrap()
            ),
            before,
            "{name}"
        );
    }
}

#[test]
fn a_switched_branch_is_left_alone() {
    let w = World::new();
    let r = behind(&w, "api", "base");
    let target = read(&w.git(), &repo_at(&r)).pull.unwrap();
    w.sh(&r, &["switch", "-qc", "x", "--track", "origin/main"]);
    let (outcome, output) = pull(&w.git(), &target);
    assert_eq!(
        (outcome, output[0].as_str()),
        (
            Outcome::PullFailed,
            "The branch changed, so nothing was pulled."
        )
    );
}

/// Settings that ask a merge for something other than a fast-forward that
/// keeps every local file.
const MERGE_SETTINGS: [(&str, &str); 8] = [
    ("[merge]", "ff = no"),
    ("[pull]", "ff = false"),
    ("[pull]", "rebase = true"),
    ("[branch \"main\"]", "mergeOptions = --squash"),
    ("[branch \"main\"]", "mergeOptions = --no-ff"),
    ("[branch \"main\"]", "mergeOptions = --no-commit"),
    ("[branch \"main\"]", "mergeOptions = --autostash"),
    ("[branch \"main\"]", "mergeOptions = --overwrite-ignore"),
];

/// Add this to the repo's own config.
fn configure(repo: &Path, section: &str, setting: &str) {
    let config = repo.join(".git/config");
    let own = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{own}{section}\n{setting}\n")).unwrap();
}

#[test]
fn every_setting_still_only_fast_forwards() {
    for (section, setting) in MERGE_SETTINGS {
        let w = World::new();
        let r = behind(&w, "api", "base");
        configure(&r, section, setting);
        let report = pull_one(&w, &r);
        let main = w.sh(&r, &["rev-parse", "refs/heads/main"]);
        assert_eq!(main, w.remote_tip("api", "main"), "{section} {setting}");
        assert_eq!(report.outcome, Outcome::Pulled(1), "{section} {setting}");
        assert_eq!(w.sh(&r, &["status", "--short"]), "", "{section} {setting}");
    }
}

#[test]
fn an_ignored_file_in_the_way_is_kept() {
    for (section, setting) in MERGE_SETTINGS {
        let w = World::new();
        let r = behind(&w, "api", "secret");
        configure(&r, section, setting);
        std::fs::write(r.join(".git/info/exclude"), "secret\n").unwrap();
        std::fs::write(r.join("secret"), "mine").unwrap();
        let before = w.sh(&r, &["rev-parse", "HEAD"]);
        let report = pull_one(&w, &r);
        let kept = std::fs::read_to_string(r.join("secret")).unwrap();
        assert_eq!(kept, "mine", "{section} {setting}");
        assert_eq!(report.outcome, Outcome::PullFailed, "{section} {setting}");
        let says = |text: &str| report.output.iter().any(|l| l.as_str().contains(text));
        assert!(says("would be overwritten"), "{:?}", report.output);
        assert!(says("secret"), "{:?}", report.output);
        assert_eq!(w.sh(&r, &["rev-parse", "HEAD"]), before);
        assert_eq!(w.sh(&r, &["status", "--short"]), "", "{section} {setting}");
    }
}

#[test]
fn success_counts_only_once_the_branch_has_the_commits() {
    for (hook, last) in [
        (
            "git update-ref refs/heads/main ORIG_HEAD",
            "Git reported success, but main does not have these commits. \
             Look at the repo before you go on.",
        ),
        (
            "echo '[broken' > .git/config",
            "The pull may have finished, but it could not be checked. \
             Look at the repo before you go on.",
        ),
    ] {
        let w = World::new();
        let r = behind(&w, "api", "base");
        w.hook(&r, "post-merge", hook);
        let report = pull_one(&w, &r);
        assert_eq!(report.outcome, Outcome::PullFailed, "{hook}");
        assert_eq!(report.output.last().unwrap().as_str(), last, "{hook}");
        // What git printed comes first.
        assert!(report.output.len() > 1, "{hook}");
    }
}

#[test]
fn a_block_found_by_the_fetch_is_explained_and_nothing_is_merged() {
    let w = World::new();
    let r = behind(&w, "api", "base");
    w.commit(&r, "ours");
    let report = pull_one(&w, &r);
    assert_eq!(report.outcome, Outcome::PullFailed);
    // Not git's own words, which would mean that a merge was tried.
    assert_eq!(report.output, Block::Diverged.explain());
}

/// Pull, and ask for a stop at once when the file `mark` appears.
fn pull_until(w: &World, path: &Path, mark: &Path) -> (Outcome, Vec<String>) {
    let target = read(&w.git(), &repo_at(path)).pull.unwrap();
    let stop = Stop::default();
    let git = w.git().ending_with(&stop);
    let (outcome, output) = thread::scope(|scope| {
        let pulling = scope.spawn(|| pull(&git, &target));
        while !mark.exists() && !pulling.is_finished() {
            thread::sleep(Duration::from_millis(20));
        }
        stop.now();
        pulling.join().unwrap()
    });
    assert!(mark.exists(), "it ended before the stop: {output:?}");
    (outcome, output.iter().map(ToString::to_string).collect())
}

#[test]
fn a_stopped_pull_does_not_move_the_branch() {
    let w = World::new();
    let mark = w.path().join("mark");
    let wait = format!("touch {}; sleep 5", mark.display());

    let r = behind(&w, "fetching", "base");
    let before = w.sh(&r, &["rev-parse", "HEAD"]);
    w.sh(
        &r,
        &[
            "config",
            "remote.origin.uploadpack",
            &format!("{wait}; git-upload-pack"),
        ],
    );
    let (outcome, output) = pull_until(&w, &r, &mark);
    assert_eq!(outcome, Outcome::FetchFailed);
    assert_eq!(output.last().unwrap(), "Stopped before git was done.");
    assert_eq!(w.sh(&r, &["rev-parse", "HEAD"]), before);

    std::fs::remove_file(&mark).unwrap();
    let r = behind(&w, "merging", "base");
    let before = w.sh(&r, &["rev-parse", "HEAD"]);
    // Runs when the merge writes `base`, before the branch moves.
    w.sh(&r, &["config", "filter.slow.smudge", &wait]);
    std::fs::write(r.join(".git/info/attributes"), "base filter=slow\n").unwrap();
    let (outcome, output) = pull_until(&w, &r, &mark);
    assert_eq!(outcome, Outcome::PullFailed);
    assert_eq!(
        output.last().unwrap(),
        "Stopped. The pull may have finished, or left some files changed. \
         Look at the repo before you go on."
    );
    assert_eq!(w.sh(&r, &["rev-parse", "HEAD"]), before);
}
