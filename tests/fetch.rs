//! Fetching a repo, and reading many at once.

mod support;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::slice::from_ref;
use std::sync::Mutex;

use outbox::discover::Repo;
use outbox::fetch::{fetch_all, fetch_and_read, read_all};
use outbox::git::{Git, Stop};
use outbox::text::Clean;
use support::{World, behind, repo_at, tripwire};

/// More repos than are fetched at once.
fn twelve(w: &World) -> Vec<Repo> {
    let repo = |i| repo_at(&w.repo(&format!("r{i:02}")));
    (0..12).map(repo).collect()
}

#[test]
fn a_fetch_finds_new_commits() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    w.sh(&r, &["push", "-q"]);
    w.sh(&r, &["reset", "-q", "--hard", "HEAD~1"]);
    w.sh(&r, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let repo = repo_at(&r);
    assert_eq!(read_all(&w.git(), from_ref(&repo))[0].to_pull.len(), 0);
    let s = fetch_and_read(&w.git(), &repo);
    assert_eq!((s.to_pull.len(), s.fetch_failed), (1, None));
}

#[test]
fn a_failed_fetch_keeps_the_local_counts() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    std::fs::remove_dir_all(w.path().join("remotes")).unwrap();
    let s = fetch_and_read(&w.git(), &repo_at(&r));
    assert_eq!(
        (s.unpushed.len(), s.state().as_str(), s.push.is_ok()),
        (1, "fetch failed", true)
    );
    assert!(!s.fetch_failed.unwrap().is_empty());
}

#[test]
fn a_fetch_leaves_an_agents_pull_alone() {
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    w.sh(&r, &["fetch", "-q"]);
    let before = std::fs::read(r.join(".git/FETCH_HEAD")).unwrap();
    fetch_and_read(&w.git(), &repo_at(&r));
    assert_eq!(std::fs::read(r.join(".git/FETCH_HEAD")).unwrap(), before);
}

#[test]
fn a_fetch_with_news_writes_no_fetch_head() {
    let w = World::new();
    let r = behind(&w, "api", "theirs");
    let s = fetch_and_read(&w.git(), &repo_at(&r));
    assert_eq!((s.to_pull.len(), s.fetch_failed), (1, None));
    assert!(!r.join(".git/FETCH_HEAD").exists());
}

#[test]
fn a_fetch_deletes_no_refs_even_if_the_config_asks_for_it() {
    let w = World::new();
    let r = w.repo("api");
    w.sh(&r, &["push", "-q", "origin", "main:topic"]);
    // From the remote's side, so that the local repo still has its ref.
    let remote = w.sh(&r, &["remote", "get-url", "origin"]);
    w.sh(Path::new(&remote), &["branch", "-q", "-D", "topic"]);
    w.sh(&r, &["tag", "never-pushed"]);
    for key in [
        "fetch.prune",
        "fetch.pruneTags",
        "remote.origin.prune",
        "remote.origin.pruneTags",
    ] {
        w.sh(&r, &["config", key, "true"]);
    }
    let refs = ["refs/tags/never-pushed", "refs/remotes/origin/topic"];
    let kept = || {
        w.sh(
            &r,
            &[&["for-each-ref", "--format=%(refname)"], &refs[..]].concat(),
        )
    };
    let before = kept();
    assert_eq!(before.lines().count(), refs.len());
    let s = fetch_and_read(&w.git(), &repo_at(&r));
    assert_eq!((kept(), s.fetch_failed), (before, None));
}

#[test]
fn a_fetch_sets_the_stall_limit_over_other_values() {
    let w = World::new();
    let r = w.repo("api");
    let seen = w.path().join("seen");
    // A local remote ignores the limit, but its program sees the variables.
    let script = format!(
        "echo $GIT_HTTP_LOW_SPEED_LIMIT $GIT_HTTP_LOW_SPEED_TIME >'{}'\nexec git upload-pack \"$@\"",
        seen.display()
    );
    w.hook(&r, "record", &script);
    let hook = r.join(".git/hooks/record");
    let key = "remote.origin.uploadpack";
    w.sh(&r, &["config", key, hook.to_str().unwrap()]);
    let mut env = w.env();
    env.push(("GIT_HTTP_LOW_SPEED_LIMIT".into(), "0".into()));
    env.push(("GIT_HTTP_LOW_SPEED_TIME".into(), "1000".into()));
    let s = fetch_and_read(&Git::with_env(env), &repo_at(&r));
    assert_eq!(s.fetch_failed, None);
    assert_eq!(std::fs::read_to_string(seen).unwrap(), "1 20\n");
}

#[test]
fn many_repos_each_report_once_and_order_is_kept() {
    let w = World::new();
    let repos: Vec<_> = (0..12)
        .map(|i| repo_at(&w.repo(&format!("r{i:02}"))))
        .collect();
    let seen = Mutex::new(Vec::new());
    fetch_all(&w.git(), &repos, &|s| {
        seen.lock().unwrap().push(s.repo.path)
    });
    let mut seen = seen.into_inner().unwrap();
    seen.sort();
    let paths: Vec<_> = repos.iter().map(|r| r.path.clone()).collect();
    assert_eq!(seen, paths);
    assert_eq!(
        read_all(&w.git(), &repos)
            .into_iter()
            .map(|s| s.repo.path)
            .collect::<Vec<_>>(),
        paths
    );
}

#[test]
fn nothing_to_fetch_from_is_not_a_failed_fetch() {
    let w = World::new();
    let local = w.repo("notes");
    w.sh(&local, &["remote", "remove", "origin"]);
    let mut gone = repo_at(&w.path().join("work/gone"));
    gone.missing = true;
    for (repo, state) in [(repo_at(&local), "no remote"), (gone, "not found")] {
        let s = fetch_and_read(&w.git(), &repo);
        assert_eq!((s.state().as_str(), s.fetch_failed), (state, None));
    }
}

#[test]
fn a_remote_named_like_an_option_is_never_fetched() {
    let w = World::new();
    let r = w.repo("api");
    let ran = w.path().join("ran");
    let name = format!("--upload-pack=touch {};", ran.display());
    let remote = w.sh(&r, &["remote", "get-url", "origin"]);
    w.sh(&r, &["config", &format!("remote.{name}.url"), &remote]);
    let refspec = "+refs/heads/*:refs/remotes/odd/*";
    w.sh(&r, &["config", &format!("remote.{name}.fetch"), refspec]);
    w.sh(&r, &["config", "branch.main.remote", &name]);
    let s = fetch_and_read(&w.git(), &repo_at(&r));
    assert_eq!((s.state().as_str(), s.fetch_from), ("read failed", None));
    assert!(!ran.exists());
}

#[test]
fn after_a_stop_every_repo_reports_and_no_remote_is_contacted() {
    let w = World::new();
    let r = w.repo("api");
    let contacts = tripwire(&w, &r);
    let stop = Stop::default();
    stop.now();
    let seen = Mutex::new(0);
    let repos = vec![repo_at(&r); 12];
    fetch_all(&w.git().ending_with(&stop), &repos, &|_| {
        *seen.lock().unwrap() += 1;
    });
    assert_eq!((seen.into_inner().unwrap(), contacts()), (12, 0));
}

#[test]
fn a_fetch_ended_by_a_stop_keeps_the_local_counts() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let started = w.path().join("started");
    let script = format!("touch '{}'\nexec sleep 30", started.display());
    w.hook(&r, "stall", &script);
    let stall = r.join(".git/hooks/stall");
    let key = "remote.origin.uploadpack";
    w.sh(&r, &["config", key, stall.to_str().unwrap()]);
    let stop = Stop::default();
    let git = w.git().ending_with(&stop);
    let s = std::thread::scope(|scope| {
        let fetch = scope.spawn(|| fetch_and_read(&git, &repo_at(&r)));
        while !started.exists() && !fetch.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        stop.now();
        fetch.join().unwrap()
    });
    assert_eq!((s.unpushed.len(), s.state().as_str()), (1, "fetch failed"));
    let lines = s.fetch_failed.unwrap();
    assert_eq!(
        lines.last(),
        Some(&Clean::new("Stopped before git was done."))
    );
}

#[test]
fn a_slow_repo_does_not_hold_up_the_others() {
    let w = World::new();
    let repos = twelve(&w);
    let go = w.path().join("go");
    // Answers once the others are done, and fails if that takes 20 seconds.
    let script = format!(
        "i=0\nwhile [ ! -e '{0}' ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done\n\
         [ -e '{0}' ] && exec git upload-pack \"$@\"",
        go.display()
    );
    let slow = &repos[0].path;
    w.hook(slow, "slow", &script);
    let hook = slow.join(".git/hooks/slow");
    let key = "remote.origin.uploadpack";
    w.sh(slow, &["config", key, hook.to_str().unwrap()]);
    let seen = Mutex::new(Vec::new());
    fetch_all(&w.git(), &repos, &|s| {
        let mut seen = seen.lock().unwrap();
        seen.push((s.repo.path, s.fetch_failed));
        if seen.len() == repos.len() - 1 {
            std::fs::write(&go, "").unwrap();
        }
    });
    assert_eq!(
        seen.into_inner().unwrap().last(),
        Some(&(slow.clone(), None))
    );
}

#[test]
fn a_panic_over_one_repo_does_not_keep_the_others_from_reporting() {
    let w = World::new();
    let repos = twelve(&w);
    let seen = Mutex::new(0);
    let result = catch_unwind(AssertUnwindSafe(|| {
        fetch_all(&w.git(), &repos, &|s| {
            assert_ne!(s.repo.path, repos[0].path, "a panic on purpose");
            *seen.lock().unwrap() += 1;
        });
    }));
    assert!(result.is_err());
    assert_eq!(seen.into_inner().unwrap(), 11);
}
