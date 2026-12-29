//! Reading one repo: its counts, its commits and what may be pushed or pulled.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use outbox::discover::Repo;
use outbox::git::{CommitId, Git, Stop};
use outbox::remote::RemoteAddr;
use outbox::status::{
    Block, CommitDetail, RepoStatus, commit_detail, read, read_if_changed, read_within,
};
use outbox::text::Clean;
use support::{World, counting_git, repo_at, scripted_git, tripwire};

/// Read a repo that may be pushed.
fn see(w: &World, repo: &Path) -> RepoStatus {
    read(&w.git(), &repo_at(repo))
}

/// How many commits wait to be pushed and pulled.
fn counts(status: &RepoStatus) -> (usize, usize) {
    (status.unpushed.len(), status.to_pull.len())
}

/// Change one file on a new branch and on main, then run `git <how> side`,
/// which stops on the conflict.
fn conflict(w: &World, repo: &Path, how: &str) {
    let change = |text: &str| {
        std::fs::write(repo.join("base"), text).unwrap();
        w.sh(repo, &["add", "base"]);
        w.sh(repo, &["commit", "-qm", text]);
    };
    w.sh(repo, &["switch", "-qc", "side"]);
    change("theirs");
    w.sh(repo, &["switch", "-q", "main"]);
    change("ours");
    w.git().run(repo, &[how, "side"], None).unwrap();
}

/// What a blocked push says, as one text.
fn reason(status: &RepoStatus) -> String {
    let lines = status.push.as_ref().unwrap_err().explain();
    let lines: Vec<_> = lines.iter().map(Clean::as_str).collect();
    lines.join("\n")
}

#[test]
fn a_normal_repo() {
    let w = World::new();
    let r = w.repo("api");
    let two = w.commit(&r, "two");
    w.sh(&r, &["tag", "-a", "v1,rc", "-m", "x"]);
    let three = w.commit(&r, "three");
    std::fs::write(r.join("a"), "a").unwrap();
    w.sh(&r, &["add", "a"]);
    w.sh(&r, &["commit", "-qm", "four"]);
    w.sh(&r, &["mv", "a", "b"]); // a rename is one change, though git prints two paths
    std::fs::write(r.join("odd\nname"), "").unwrap();
    let s = see(&w, &r);
    assert_eq!(
        (counts(&s), s.changed, s.state().as_str()),
        ((3, 0), 2, "2 changed")
    );
    assert_eq!((&s.unpushed[1].id, &s.unpushed[2].id), (&three, &two));
    assert_eq!(s.unpushed[2].tags, [Clean::new("v1,rc")]);
    let target = s.push.unwrap();
    assert_eq!(
        (target.tip(), target.remote_branch()),
        (&s.unpushed[0].id, "main")
    );
}

#[test]
fn every_blocked_state() {
    // name, setup, unpushed count, state, can pull
    type Setup = fn(&World, &Path);
    let cases: &[(&str, Setup, usize, &str, bool)] = &[
        (
            "nocommits",
            |w, r| {
                w.sh(r, &["switch", "-q", "--orphan", "x"]);
            },
            0,
            "no commits",
            false,
        ),
        (
            "detached",
            |w, r| {
                w.commit(r, "two");
                w.sh(r, &["checkout", "-q", "--detach"]);
            },
            1,
            "detached",
            false,
        ),
        (
            "noremote",
            |w, r| {
                w.sh(r, &["remote", "remove", "origin"]);
            },
            1,
            "no remote",
            false,
        ),
        (
            "noupstream",
            |w, r| {
                w.sh(r, &["switch", "-qc", "x"]);
                w.commit(r, "two");
            },
            1,
            "no upstream",
            false,
        ),
        (
            "localupstream",
            |w, r| {
                w.sh(r, &["switch", "-qc", "x", "--track", "main"]);
                w.commit(r, "two");
            },
            1,
            "no upstream",
            false,
        ),
        (
            "gone",
            |w, r| {
                w.sh(r, &["update-ref", "-d", "refs/remotes/origin/main"]);
            },
            1,
            "no upstream",
            false,
        ),
        (
            "topic",
            |w, r| {
                w.sh(r, &["switch", "-qc", "x", "origin/main"]);
                w.commit(r, "two");
            },
            1,
            "push elsewhere",
            true,
        ),
        (
            "pushurl",
            |w, r| {
                w.commit(r, "two");
                w.sh(r, &["config", "remote.origin.pushurl", "/other"]);
            },
            1,
            "push elsewhere",
            true,
        ),
        (
            "twourls",
            |w, r| {
                w.commit(r, "two");
                w.sh(r, &["remote", "set-url", "--add", "origin", "/other"]);
            },
            1,
            "push elsewhere",
            true,
        ),
        (
            "insteadof",
            |w, r| {
                w.commit(r, "two");
                w.sh(r, &["config", "url./other.pushInsteadOf", "/"]);
            },
            1,
            "push elsewhere",
            true,
        ),
        (
            "pushremote",
            |w, r| {
                w.commit(r, "two");
                w.sh(r, &["config", "remote.pushDefault", "fork"]);
            },
            1,
            "push elsewhere",
            true,
        ),
        (
            "refspec",
            |w, r| {
                w.commit(r, "two");
                w.sh(
                    r,
                    &[
                        "config",
                        "remote.origin.push",
                        "refs/heads/main:refs/heads/x",
                    ],
                );
            },
            1,
            "push elsewhere",
            true,
        ),
        (
            "merging",
            |w, r| conflict(w, r, "merge"),
            1,
            "merging",
            false,
        ),
        (
            "rebasing",
            |w, r| conflict(w, r, "rebase"),
            1,
            "rebasing",
            false,
        ),
        (
            "picking",
            |w, r| conflict(w, r, "cherry-pick"),
            1,
            "cherry-picking",
            false,
        ),
        (
            "reverting",
            |w, r| {
                w.commit(r, "two");
                std::fs::write(r.join(".git/REVERT_HEAD"), "x").unwrap();
            },
            1,
            "reverting",
            false,
        ),
        (
            "emptygit",
            |_, r| {
                std::fs::remove_dir_all(r.join(".git")).unwrap();
                std::fs::create_dir(r.join(".git")).unwrap();
            },
            0,
            "read failed",
            false,
        ),
    ];
    for (name, setup, unpushed, state, can_pull) in cases {
        let w = World::new();
        w.sh(&w.path(), &["init", "-q", "."]); // a parent repo that a broken one must not fall through to
        let r = w.repo(name);
        setup(&w, &r);
        let s = see(&w, &r);
        assert_eq!(
            (s.unpushed.len(), s.state().as_str(), s.pull.is_ok()),
            (*unpushed, *state, *can_pull),
            "{name}"
        );
        assert!(!s.push.unwrap_err().explain().is_empty(), "{name}");
    }
}

#[test]
fn diverged_topic_and_pull_only() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    w.sh(&r, &["push", "-q"]);
    w.sh(&r, &["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(
        (counts(&see(&w, &r)), see(&w, &r).push.is_ok()),
        ((0, 1), true)
    );
    w.commit(&r, "other");
    let s = see(&w, &r);
    assert_eq!(
        (
            counts(&s),
            s.state().as_str(),
            s.push.is_ok(),
            s.pull.is_ok()
        ),
        ((1, 1), "diverged", false, false)
    );

    let t = w.repo("web");
    w.sh(&t, &["switch", "-qc", "fix-x"]);
    w.sh(&t, &["push", "-qu", "origin", "fix-x"]);
    w.commit(&t, "two");
    let s = see(&w, &t);
    assert_eq!((s.state().as_str(), s.push.is_ok()), ("on fix-x", true));

    let s = read(
        &w.git(),
        &Repo {
            may_push: false,
            ..s.repo
        },
    );
    assert_eq!(
        (
            s.push_count(),
            s.unpushed.len(),
            s.state().as_str(),
            s.pull.is_ok()
        ),
        (None, 1, "pull only", true)
    );
}

#[test]
fn a_read_uses_the_first_git_on_the_path_as_it_is() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    let bin = w.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let log = w.path().join("log");
    let path = std::env::var("PATH").unwrap();
    let script = format!(
        "#!/bin/sh\necho \"$*\" >>'{}'\nPATH='{path}' exec git \"$@\"\n",
        log.display()
    );
    support::executable(&bin.join("git"), &script);
    let mut env = w.env();
    env.push(("PATH".into(), format!("{}:{path}", bin.display()).into()));
    let s = read(&Git::with_env(env), &repo_at(&r));
    assert_eq!(s.push_count(), Some(1));
    let log = std::fs::read_to_string(log).unwrap();
    for command in [" status ", " remote ", " for-each-ref ", " log "] {
        assert!(log.contains(command), "{command} is not in {log}");
    }
    assert!(!log.contains("--exec-path"), "{log}");
}

#[test]
fn a_stalled_local_read_ends_at_shutdown() {
    let w = World::new();
    let r = w.repo("api");
    w.hook(&r, "stall", "sleep 60");
    w.sh(
        &r,
        &[
            "config",
            "core.fsmonitor",
            r.join(".git/hooks/stall").to_str().unwrap(),
        ],
    );
    let quit = Stop::default();
    let later = quit.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        later.now()
    });
    let started = Instant::now();
    read(&w.git().ending_with(&quit), &repo_at(&r));
    assert!(
        started.elapsed() > Duration::from_millis(900)
            && started.elapsed() < Duration::from_secs(5)
    );
}

#[test]
fn a_read_that_takes_too_long_is_reported() {
    let w = World::new();
    let r = w.repo("api");
    w.hook(&r, "stall", "sleep 60");
    w.sh(
        &r,
        &[
            "config",
            "core.fsmonitor",
            r.join(".git/hooks/stall").to_str().unwrap(),
        ],
    );
    let s = read_within(&w.git(), &repo_at(&r), Duration::from_millis(300));
    assert_eq!(s.state().as_str(), "read failed");
    assert_eq!(
        s.push.unwrap_err().explain().last().unwrap().as_str(),
        "Stopped: git took too long."
    );
}

#[test]
fn confusing_names_do_not_change_the_count() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    w.sh(&r, &["branch", "origin/main"]);
    w.sh(&r, &["tag", "main"]);
    assert_eq!(counts(&see(&w, &r)), (1, 0));
}

#[test]
fn a_partial_clone_is_read_without_contacting_the_remote() {
    let w = World::new();
    w.repo("api");
    let remote = w.path().join("remotes/example/api.git");
    w.sh(&remote, &["config", "uploadpack.allowFilter", "true"]);
    let r = w.path().join("partial");
    let url = format!("file://{}", remote.display());
    w.sh(
        &w.path(),
        &[
            "clone",
            "-q",
            "--no-checkout",
            "--filter=blob:none",
            &url,
            r.to_str().unwrap(),
        ],
    );
    std::fs::write(r.join("renamed"), "base\n\n").unwrap(); // to compare it with `base`, git needs a missing file
    w.sh(&r, &["add", "renamed"]);
    let contacts = tripwire(&w, &r);
    // The option and `GIT_NO_LAZY_FETCH` both came with git 2.45.
    if w.git()
        .run(&r, &["--no-lazy-fetch", "version"], None)
        .unwrap()
        .ok()
    {
        let s = see(&w, &r);
        assert_eq!((s.state().as_str(), contacts()), ("read failed", 0));
    } else {
        eprintln!("skipped: this git is older than 2.45 and ignores GIT_NO_LAZY_FETCH");
    }
    w.git()
        .run(&r, &["status", "--porcelain=v2"], None)
        .unwrap(); // without the setting, git asks
    assert!(contacts() > 0);
}

#[test]
fn odd_names_and_a_second_remote_are_read_whole() {
    let w = World::new();
    let r = w.repo("api");
    w.repo("website");
    let url = w.path().join("remotes/example/website.git");
    let url = url.to_str().unwrap();
    let branch = "fix/(\u{fc}n\u{ef})-$x'\"&;%00";
    w.sh(&r, &["remote", "add", "team/fork", url]);
    w.sh(&r, &["switch", "-qc", branch]);
    w.sh(&r, &["push", "-qu", "team/fork", branch]);
    w.commit(&r, "red \u{1b}[31mtext\u{7} \u{202e}end");
    w.sh(&r, &["tag", "release/v1"]);
    w.sh(&r, &["tag", "release/v2,rc"]);
    let s = see(&w, &r);
    assert_eq!(counts(&s), (1, 0));
    assert_eq!(s.state().as_str(), format!("on {branch}"));
    assert_eq!(s.unpushed[0].subject.as_str(), "red [31mtext end");
    let mut tags: Vec<_> = s.unpushed[0].tags.iter().map(Clean::as_str).collect();
    tags.sort(); // git gives them in no promised order
    assert_eq!(tags, ["release/v1", "release/v2,rc"]);
    assert_eq!(s.fetch_from.as_deref(), Some("team/fork"));
    assert_eq!(s.address, Some(RemoteAddr::parse(url)));
    let target = s.push.unwrap();
    assert_eq!(
        (target.branch(), target.remote(), target.remote_branch()),
        (branch, "team/fork", branch)
    );
}

#[test]
fn a_push_refspec_that_leads_to_the_upstream_is_followed() {
    let w = World::new();
    let r = w.repo("api");
    w.sh(&r, &["push", "-qu", "origin", "main:trunk"]);
    w.commit(&r, "two");
    let refspec = "refs/heads/main:refs/heads/trunk";
    assert_eq!(see(&w, &r).state().as_str(), "push elsewhere");
    w.sh(&r, &["config", "remote.origin.push", refspec]);
    let target = see(&w, &r).push.unwrap();
    assert_eq!((target.branch(), target.remote_branch()), ("main", "trunk"));
}

#[test]
fn only_the_same_push_address_is_the_same_destination() {
    let w = World::new();
    let r = w.repo("api");
    let target = |url: &str, push_url: &str| {
        w.sh(&r, &["remote", "set-url", "origin", url]);
        w.sh(&r, &["config", "remote.origin.pushurl", push_url]);
        see(&w, &r).push.unwrap()
    };
    let (https, ssh) = (
        "https://github.com/example/api.git",
        "git@github.com:example/api",
    );
    let first = target(https, ssh);
    assert_eq!(first.address().label().as_str(), "example/api");
    w.commit(&r, "two");
    let later = target(https, ssh);
    assert_ne!(first.tip(), later.tip());
    assert!(first.same_destination(&later));
    // The same repo on GitHub, but another login or way in.
    assert!(!first.same_destination(&target(https, https)));
    let other_login = "https://me:tok@github.com/example/api.git";
    assert!(!target(https, https).same_destination(&target(https, other_login)));
}

#[test]
fn messages_on_stderr_do_not_mix_into_the_answers() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    // Recent gits warn about this value, and every git writes the trace.
    w.sh(&r, &["config", "remote.origin.followRemoteHEAD", "bogus"]);
    let mut env = w.env();
    env.push(("GIT_TRACE".into(), "1".into()));
    let git = outbox::git::Git::with_env(env);
    assert!(!git.run(&r, &["remote"], None).unwrap().stderr.is_empty());
    let noisy = read(&git, &repo_at(&r));
    assert_eq!((counts(&noisy), noisy.push.is_ok()), ((1, 0), true));
    assert_eq!(noisy, see(&w, &r));
}

#[test]
fn an_entry_that_is_missing_says_to_fix_the_config() {
    let w = World::new();
    let repo = Repo {
        may_push: false,
        missing: true,
        ..repo_at(&w.path().join("gone"))
    };
    let s = read(&w.git(), &repo);
    assert_eq!((s.state().as_str(), s.push_count()), ("not found", None));
    assert_eq!(
        (&s.push, &s.pull),
        (&Err(Block::NotFound), &Err(Block::NotFound))
    );
    assert!(reason(&s).contains("config"), "{}", reason(&s));
}

#[test]
fn a_folder_git_cannot_run_in_is_reported() {
    let w = World::new();
    let r = w.path().join("a:b/api");
    std::fs::create_dir_all(r.join(".git")).unwrap();
    let s = see(&w, &r);
    assert_eq!((s.state().as_str(), s.pull.is_ok()), ("read failed", false));
    assert!(reason(&s).contains("contains \":\""), "{}", reason(&s));
}

#[test]
fn a_branch_named_like_the_upstream_does_not_stand_in_for_it() {
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    w.sh(&r, &["update-ref", "-d", "refs/remotes/origin/main"]);
    // Git reads the full name of the upstream as this branch once it is gone.
    w.sh(
        &r,
        &["update-ref", "refs/heads/refs/remotes/origin/main", "HEAD"],
    );
    let s = see(&w, &r);
    assert_eq!((counts(&s), s.state().as_str()), ((2, 0), "no upstream"));
}

#[test]
fn a_shallow_clone_is_read() {
    let w = World::new();
    let first = w.repo("api");
    w.commit(&first, "two");
    w.sh(&first, &["push", "-q"]);
    let r = w.path().join("shallow");
    let url = format!("file://{}/remotes/example/api.git", w.path().display());
    let r_arg = r.to_str().unwrap();
    w.sh(&w.path(), &["clone", "-q", "--depth=1", &url, r_arg]);
    // Git marks the oldest commit "grafted" where it lists the tags.
    let s = see(&w, &r);
    assert_eq!((s.state().as_str(), s.recent.len()), ("", 1));
    assert!(s.recent[0].tags.is_empty());
}

#[test]
fn a_topic_branch_its_upstream_left_behind_is_diverged() {
    let w = World::new();
    let r = w.repo("api");
    w.sh(&r, &["switch", "-qc", "x", "--track", "origin/main"]);
    w.commit(&r, "topic");
    w.sh(&r, &["push", "-q", "origin", "x"]);
    w.sh(&r, &["switch", "-q", "main"]);
    w.commit(&r, "two");
    w.sh(&r, &["push", "-q"]);
    w.sh(&r, &["switch", "-q", "x"]);
    // Its commit is on a remote branch, so nothing is unpushed, yet a pull
    // could not fast-forward.
    let s = see(&w, &r);
    assert_eq!((counts(&s), s.state().as_str()), ((0, 1), "diverged"));
    assert!(s.pull.is_err());
}

#[test]
fn a_missing_commit_is_not_a_count_of_zero() {
    let w = World::new();
    let r = w.repo("api");
    let two = w.commit(&r, "two");
    w.commit(&r, "three");
    let (folder, file) = two.as_str().split_at(2);
    std::fs::remove_file(r.join(".git/objects").join(folder).join(file)).unwrap();
    let s = see(&w, &r);
    assert_eq!((s.state().as_str(), s.pull.is_ok()), ("read failed", false));
    assert_eq!(s.push_count(), None);
    assert!(reason(&s).contains(two.as_str()), "{}", reason(&s));
}

#[test]
fn a_remote_named_like_an_option_cannot_be_pushed() {
    for name in ["--force", "--all", "-f"] {
        let w = World::new();
        let r = w.repo("api");
        let url = w.sh(&r, &["remote", "get-url", "origin"]);
        let fetch = format!("+refs/heads/*:refs/remotes/{name}/*");
        w.sh(&r, &["config", &format!("remote.{name}.url"), &url]);
        w.sh(&r, &["config", &format!("remote.{name}.fetch"), &fetch]);
        w.sh(
            &r,
            &["update-ref", &format!("refs/remotes/{name}/main"), "HEAD"],
        );
        w.sh(&r, &["config", "branch.main.remote", name]);
        w.commit(&r, "two");
        let s = see(&w, &r);
        assert_eq!(
            (s.state().as_str(), s.push.is_ok()),
            ("read failed", false),
            "{name}"
        );
    }
}

#[test]
fn a_remote_without_an_address_is_not_fetched_from() {
    let w = World::new();
    let r = w.repo("api");
    w.sh(&r, &["remote", "remove", "origin"]);
    // Such a line in the user's own settings gives every repo an `origin`.
    let fetch = "+refs/pull/*:refs/remotes/origin/pr/*";
    w.sh(&r, &["config", "--global", "remote.origin.fetch", fetch]);
    let s = see(&w, &r);
    assert_eq!((s.push.is_ok(), s.pull.is_ok()), (false, false));
    assert!(
        ["no upstream", "no remote"].contains(&s.state().as_str()),
        "{}",
        s.state()
    );
    assert_eq!((s.address, s.fetch_from), (None, None));
}

#[test]
fn a_rewritten_history_does_not_hide_what_a_push_would_send() {
    // Both make git show the last commit as if it came right after the pushed one.
    let replace = |w: &World, r: &Path| {
        w.sh(
            r,
            &["replace", "--graft", "HEAD", "refs/remotes/origin/main"],
        );
    };
    let graft = |w: &World, r: &Path| {
        let ids = w.sh(r, &["rev-parse", "HEAD", "refs/remotes/origin/main"]);
        std::fs::create_dir_all(r.join(".git/info")).unwrap();
        std::fs::write(r.join(".git/info/grafts"), ids.replace('\n', " ") + "\n").unwrap();
    };
    type Rewrite = fn(&World, &Path);
    let ways: [(&str, Rewrite); 2] = [("replace", replace), ("graft", graft)];
    for (name, rewrite) in ways {
        let w = World::new();
        let r = w.repo("api");
        let ids = ["two", "three", "four"].map(|subject| w.commit(&r, subject));
        rewrite(&w, &r);
        let range = "refs/remotes/origin/main..HEAD";
        let shown = w.sh(&r, &["rev-list", "--count", range]);
        assert_eq!(shown, "1", "{name}: git by itself");
        let s = see(&w, &r);
        let listed: Vec<_> = s.unpushed.iter().rev().map(|c| c.id.clone()).collect();
        assert_eq!(listed, ids, "{name}");
    }
}

#[test]
fn debug_text_holds_no_login() {
    for (place, label) in [
        ("github.com/example/api.git", "example/api"), // `Hosted`
        ("host.invalid/group/sub/api", "host.invalid/group/sub/api"), // `Other`
    ] {
        let w = World::new();
        let r = w.repo("api");
        let url = format!("https://someone:s3cret@{place}");
        w.sh(&r, &["remote", "set-url", "origin", &url]);
        let s = see(&w, &r);
        let address = s.push.as_ref().unwrap().address().label();
        assert!(address.as_str().ends_with(label), "{address}");
        for text in [format!("{s:?}"), format!("{s:#?}")] {
            let hidden = !text.contains("someone") && !text.contains("s3cret");
            assert!(hidden && text.contains("***"), "{text}");
        }
    }
}

#[test]
fn a_push_address_written_another_way_is_trusted_only_on_github() {
    // fetch address, push address, whether a push is allowed
    let cases = [
        // From the home folder on that host, or from its root.
        (
            "me@host.invalid:example/api",
            "me@host.invalid:/example/api",
            false,
        ),
        (
            "https://host.invalid/example/api",
            "git@host.invalid:example/api",
            false,
        ),
        (
            "me@host.invalid:example/api",
            "you@host.invalid:example/api",
            false,
        ),
        (
            "https://host.invalid/example/api",
            "https://host.invalid/example/api.git",
            false,
        ),
        (
            "me@host.invalid:example/api",
            "me@host.invalid:example/api",
            true,
        ),
        (
            "https://github.com/example/api.git",
            "git@github.com:example/api",
            true,
        ),
        (
            "https://github.com/example/api",
            "git@github.com:other/api",
            false,
        ),
        (
            "https://github.com/example/api",
            "git@github.com:example/website",
            false,
        ),
        // Another port may be another server.
        (
            "ssh://git@github.com/example/api",
            "ssh://git@github.com:2222/example/api",
            false,
        ),
    ];
    let w = World::new();
    let r = w.repo("api");
    w.commit(&r, "two");
    for (fetch, push, allowed) in cases {
        w.sh(&r, &["config", "remote.origin.url", fetch]);
        w.sh(&r, &["config", "remote.origin.pushurl", push]);
        let s = see(&w, &r);
        let state = if allowed { "" } else { "push elsewhere" };
        assert_eq!(
            (s.state().as_str(), s.push.is_ok()),
            (state, allowed),
            "{fetch} {push}"
        );
        assert!(s.pull.is_ok(), "{fetch} {push}");
    }
}

#[test]
fn a_file_named_like_a_commit_is_not_mistaken_for_it() {
    let w = World::new();
    let r = w.repo("api");
    let one = w.sh(&r, &["rev-parse", "HEAD"]);
    std::fs::write(r.join(&one), "").unwrap();
    let s = see(&w, &r);
    assert_eq!((s.state().as_str(), s.recent.len()), ("1 changed", 1));

    // The same for a range, and for the list that has no destination.
    let two = w.commit(&r, "two");
    let two = two.as_str();
    std::fs::write(r.join(format!("{one}..{two}")), "").unwrap();
    std::fs::write(r.join(two), "").unwrap();
    let s = see(&w, &r);
    assert_eq!((counts(&s), s.push.is_ok()), ((1, 0), true));
    w.sh(&r, &["checkout", "-q", "--detach"]);
    let s = see(&w, &r);
    assert_eq!((counts(&s), s.state().as_str()), ((1, 0), "detached"));
}

#[test]
fn a_repo_is_read_again_only_when_something_changed() {
    type Change = fn(&World, &Path);
    // In each repo: a tag on "one", then "two" and "three" to push.
    let cases: &[(&str, Change)] = &[
        ("commit", |w, r| {
            w.commit(r, "four");
        }),
        ("amend", |w, r| {
            w.sh(
                r,
                &["commit", "-q", "--amend", "--allow-empty", "-m", "other"],
            );
        }),
        ("remote", |w, r| {
            // another commit upstream, with the same counts
            let side = w.sh(
                r,
                &["commit-tree", "-m", "side", "HEAD~3^{tree}", "-p", "HEAD~3"],
            );
            w.sh(r, &["update-ref", "refs/remotes/origin/main", &side]);
        }),
        ("tag", |w, r| {
            w.sh(r, &["tag", "v2"]);
        }),
        ("movedtag", |w, r| {
            w.sh(r, &["tag", "-f", "v1", "HEAD"]);
        }),
        ("switch", |w, r| {
            w.sh(r, &["switch", "-qc", "x"]);
        }),
        ("file", |_, r| std::fs::write(r.join("new"), "").unwrap()),
        ("merge", |w, r| {
            std::fs::write(r.join(".git/MERGE_HEAD"), w.sh(r, &["rev-parse", "HEAD~1"])).unwrap()
        }),
        ("rebase", |_, r| {
            std::fs::create_dir(r.join(".git/rebase-merge")).unwrap()
        }),
        ("pushurl", |w, r| {
            w.sh(r, &["config", "remote.origin.pushurl", "/other"]);
        }),
        ("upstream", |w, r| {
            w.sh(r, &["branch", "-q", "--unset-upstream"]);
        }),
        ("edit", |_, r| {
            std::fs::write(r.join("base"), "other").unwrap()
        }),
        ("picking", |_, r| {
            std::fs::write(r.join(".git/CHERRY_PICK_HEAD"), "x").unwrap()
        }),
        ("detach", |w, r| {
            w.sh(r, &["checkout", "-q", "--detach"]);
        }),
    ];
    let check = |name: &str, change: Change| {
        let w = World::new();
        let r = w.repo(name);
        w.commit(&r, "base");
        w.sh(&r, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        w.sh(&r, &["tag", "v1", "HEAD"]);
        w.commit(&r, "two");
        w.commit(&r, "three");
        if name == "remote" {
            // start with one commit to pull, so the counts stay 3 and 1
            let side = w.sh(
                &r,
                &[
                    "commit-tree",
                    "-m",
                    "first",
                    "HEAD~3^{tree}",
                    "-p",
                    "HEAD~3",
                ],
            );
            w.sh(&r, &["update-ref", "refs/remotes/origin/main", &side]);
        }
        let (git, starts) = counting_git(&w);
        let repo = repo_at(&r);
        let before = read(&w.git(), &repo);
        assert_eq!(read_if_changed(&git, &repo, before.seen), None, "{name}");
        assert_eq!(starts(), 2, "{name}");
        change(&w, &r);
        let after = read_if_changed(&git, &repo, before.seen).expect(name);
        assert!(starts() > 2, "{name}");
        assert_eq!(after, read(&w.git(), &repo), "{name}");
        assert_ne!(after.seen, before.seen, "{name}");
        if name == "remote" {
            assert_eq!(counts(&after), counts(&before))
        }
    };
    // Side by side, because each case starts git dozens of times.
    std::thread::scope(|scope| {
        for (name, change) in cases {
            scope.spawn(|| check(name, *change));
        }
    });
}

#[test]
fn a_new_rule_or_a_failed_read_is_never_skipped() {
    let w = World::new();
    let repo = repo_at(&w.repo("api"));
    let seen = read(&w.git(), &repo).seen;
    let ruled = Repo {
        may_push: false,
        ..repo.clone()
    };
    assert_eq!(
        read_if_changed(&w.git(), &ruled, seen)
            .unwrap()
            .state()
            .as_str(),
        "pull only"
    );
    std::fs::remove_file(repo.path.join(".git/HEAD")).unwrap();
    let broken = read_if_changed(&w.git(), &repo, seen).unwrap();
    assert_eq!(
        (broken.state().as_str(), broken.seen),
        ("read failed", None)
    );
    assert!(read_if_changed(&w.git(), &repo, broken.seen).is_some());

    // An input that cannot be read means a full read, not a failed one.
    let repo = repo_at(&w.repo("web"));
    std::fs::create_dir(repo.path.join(".git/config.worktree")).unwrap();
    let whole = read_if_changed(&w.git(), &repo, None).unwrap();
    assert_eq!((whole.push.is_ok(), whole.seen), (true, None));
    assert!(read_if_changed(&w.git(), &repo, None).is_some());
}

#[test]
fn a_cheap_check_that_is_cut_short_ends_the_read() {
    let w = World::new();
    let repo = repo_at(&w.repo("api"));
    // Only the cheap check lists tags with `for-each-ref`.
    let (git, starts) = scripted_git(
        &w,
        "case \"$*\" in *for-each-ref*refs/tags*) exec sleep 60;; esac",
    );
    let s = read_within(&git, &repo, Duration::from_secs(1));
    assert_eq!(
        (s.state().as_str(), s.seen, starts()),
        ("read failed", None, 1)
    );
    assert_eq!(
        s.push.unwrap_err().explain().last().unwrap().as_str(),
        "Stopped: git took too long."
    );

    let quit = Stop::default();
    let later = quit.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        later.now()
    });
    let s = read(&git.ending_with(&quit), &repo);
    assert_eq!(
        (s.state().as_str(), s.seen, starts()),
        ("read failed", None, 1)
    );
}

#[test]
fn the_cheap_check_leaves_no_trace_in_the_repo() {
    let w = World::new();
    let r = w.repo("api");
    // Newer than the index says but with the same content, which makes a plain
    // `git status` write the index again.
    let later = std::time::SystemTime::now() + Duration::from_secs(60);
    let file = std::fs::File::options().append(true).open(r.join("base"));
    file.unwrap().set_modified(later).unwrap();
    let state = || {
        let entries = std::fs::read_dir(r.join(".git")).unwrap().flatten();
        let entries = entries.map(|e| (e.file_name(), e.metadata().unwrap().modified().unwrap()));
        let mut entries: Vec<_> = entries.collect();
        entries.sort();
        (entries, std::fs::read(r.join(".git/index")).unwrap())
    };
    let (repo, before) = (repo_at(&r), state());
    let seen = read(&w.git(), &repo).seen;
    assert!(seen.is_some());
    for _ in 0..3 {
        assert_eq!(read_if_changed(&w.git(), &repo, seen), None);
    }
    assert_eq!(state(), before);
}

#[test]
fn an_agent_that_holds_the_index_does_not_disturb_the_check() {
    let w = World::new();
    let r = w.repo("api");
    let seen = read(&w.git(), &repo_at(&r)).seen;
    let lock = r.join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    assert_eq!(read_if_changed(&w.git(), &repo_at(&r), seen), None);
    assert!(lock.exists());
}

fn head(w: &World, repo: &Path) -> CommitId {
    CommitId::parse(&w.sh(repo, &["rev-parse", "HEAD"])).unwrap()
}

/// The newest commit in full.
fn whole(w: &World, repo: &Path) -> CommitDetail {
    commit_detail(&w.git(), &repo_at(repo), &head(w, repo)).unwrap()
}

/// The files of a commit, as "A path".
fn files(detail: &CommitDetail) -> Vec<String> {
    let files = detail.files.iter();
    files.map(|(kind, path)| format!("{kind} {path}")).collect()
}

fn message(detail: &CommitDetail) -> Vec<&str> {
    detail.message.iter().map(Clean::as_str).collect()
}

#[test]
fn reads_a_whole_commit() {
    let w = World::new();
    let r = w.repo("api");
    std::fs::write(r.join("a"), "text\n".repeat(20)).unwrap();
    w.sh(&r, &["add", "."]);
    w.sh(&r, &["commit", "-qm", "add a"]);
    w.sh(&r, &["mv", "a", "b"]);
    std::fs::write(r.join("odd\nname"), "").unwrap();
    w.sh(&r, &["add", "."]);
    w.sh(
        &r,
        &[
            "commit",
            "-qm",
            "subject\n\nbody \x1b[31mline\nAssisted-by: T (M)",
        ],
    );
    let id = CommitId::parse(&w.sh(&r, &["rev-parse", "HEAD"])).unwrap();
    let d = commit_detail(&w.git(), &repo_at(&r), &id).unwrap();
    assert_eq!(
        d.message.iter().map(Clean::as_str).collect::<Vec<_>>(),
        ["subject", "", "body [31mline", "Assisted-by: T (M)"]
    );
    assert_eq!(
        d.files,
        [('R', Clean::new("a -> b")), ('A', Clean::new("odd name"))]
    );
    assert_eq!((d.id, d.author.as_str()), (id, "Example"));
    let date = w.sh(&r, &["show", "-s", "--format=%ad", "--date=iso", "HEAD"]);
    assert_eq!(d.date.as_str(), date);
    let gone = CommitId::parse(&"0".repeat(40)).unwrap();
    assert!(
        !commit_detail(&w.git(), &repo_at(&r), &gone)
            .unwrap_err()
            .is_empty()
    );
}

/// Merge a branch that adds `theirs` into a main that added `ours`.
fn merge(w: &World, repo: &Path) {
    let add = |name: &str| {
        std::fs::write(repo.join(name), name).unwrap();
        w.sh(repo, &["add", name]);
        w.sh(repo, &["commit", "-qm", name]);
    };
    w.sh(repo, &["switch", "-qc", "side"]);
    add("theirs");
    w.sh(repo, &["switch", "-q", "main"]);
    add("ours");
    w.sh(repo, &["merge", "-q", "-m", "merge side", "side"]);
}

#[test]
fn a_merge_commit_lists_what_it_changed_on_its_first_parent() {
    let w = World::new();
    let r = w.repo("api");
    merge(&w, &r);
    let d = whole(&w, &r);
    assert_eq!(
        (message(&d), files(&d)),
        (vec!["merge side"], vec!["A theirs".to_owned()])
    );
}

#[test]
fn the_first_commit_lists_its_files() {
    let w = World::new();
    let d = whole(&w, &w.repo("api"));
    assert_eq!(
        (message(&d), files(&d)),
        (vec!["one"], vec!["A base".to_owned()])
    );
}

#[test]
fn commits_with_odd_messages_are_read() {
    let w = World::new();
    let r = w.repo("api");
    let none = [
        "commit",
        "-q",
        "--allow-empty",
        "--allow-empty-message",
        "-m",
        "",
    ];
    w.sh(&r, &none);
    let d = whole(&w, &r);
    assert!(d.message.is_empty() && d.files.is_empty(), "{d:?}");
    // Marked as Latin-1, then as something git cannot convert.
    let long = "x".repeat(200_000);
    std::fs::write(w.path().join("long"), &long).unwrap();
    std::fs::write(w.path().join("latin"), b"caf\xe9\n").unwrap();
    for (settings, file, want) in [
        ("i18n.commitEncoding=ISO-8859-1", "latin", "caf\u{e9}"),
        ("i18n.commitEncoding=unknown", "latin", "caf\u{fffd}"),
        ("i18n.commitEncoding=UTF-8", "long", long.as_str()),
    ] {
        let file = w.path().join(file);
        let commit = [
            "commit",
            "-q",
            "--allow-empty",
            "-F",
            file.to_str().unwrap(),
        ];
        w.sh(&r, &[&["-c", settings], &commit[..]].concat());
        assert_eq!(message(&whole(&w, &r)), [want], "{settings}");
    }
}

#[test]
fn every_kind_of_change_is_listed() {
    let w = World::new();
    let r = w.repo("api");
    for name in ["copied", "gone", "kind"] {
        std::fs::write(r.join(name), format!("{name}\n").repeat(20)).unwrap();
    }
    w.sh(&r, &["add", "."]);
    w.sh(&r, &["commit", "-qm", "two"]);
    std::fs::copy(r.join("copied"), r.join("copy")).unwrap();
    std::fs::remove_file(r.join("gone")).unwrap();
    std::fs::remove_file(r.join("kind")).unwrap();
    std::os::unix::fs::symlink("base", r.join("kind")).unwrap();
    std::fs::write(r.join("base"), "changed\n").unwrap();
    std::fs::write(r.join("\u{65e5} \x1b[2J\t\u{202e}x"), "wide").unwrap();
    w.sh(&r, &["add", "-A"]);
    // Through git, because macOS allows no file name that is not UTF-8.
    let blob = w.sh(&r, &["rev-parse", "HEAD:base"]);
    let script = format!("!printf '100644 {blob}\\tz\\377\\n' | git update-index --index-info");
    w.sh(&r, &["-c", &format!("alias.odd={script}"), "odd"]);
    w.sh(&r, &["commit", "-qm", "three"]);
    // Git looks for a copy only if asked, so it is a new file here.
    assert_eq!(
        files(&whole(&w, &r)),
        [
            "M base",
            "A copy",
            "D gone",
            "T kind",
            "A z\u{fffd}",
            "A \u{65e5} [2J x"
        ]
    );
}

#[test]
fn a_commit_of_thousands_of_files_is_read_whole() {
    const FILES: usize = 5000;
    let w = World::new();
    let r = w.repo("api");
    std::fs::create_dir(r.join("many")).unwrap();
    for n in 0..FILES {
        std::fs::write(r.join(format!("many/{n:04}")), n.to_string()).unwrap();
    }
    w.sh(&r, &["add", "."]);
    w.sh(&r, &["commit", "-qm", "many"]);
    let files = files(&whole(&w, &r));
    assert_eq!(
        (files.len(), files[FILES - 1].as_str()),
        (FILES, "A many/4999")
    );
}

#[test]
fn settings_do_not_change_a_commit() {
    const NO_ORDER: &str = "/nonexistent/order";
    let w = World::new();
    let r = w.repo("api");
    merge(&w, &r);
    let merged = head(&w, &r);
    let first = CommitId::parse(&w.sh(&r, &["rev-list", "--max-parents=0", "HEAD"])).unwrap();
    // Renames with changes, more than the limit set below, and a submodule.
    for n in 0..5 {
        std::fs::write(r.join(format!("a{n}")), format!("line {n}\n").repeat(50)).unwrap();
    }
    w.sh(&r, &["add", "."]);
    w.sh(&r, &["commit", "-qm", "files"]);
    for n in 0..5 {
        std::fs::remove_file(r.join(format!("a{n}"))).unwrap();
        let text = format!("line {n}\n").repeat(50) + "more\n";
        std::fs::write(r.join(format!("b{n}")), text).unwrap();
    }
    w.sh(&r, &["add", "-A"]);
    let module = format!("160000,{},module", merged.as_str());
    w.sh(&r, &["update-index", "--add", "--cacheinfo", &module]);
    w.sh(&r, &["commit", "-qm", "caf\u{e9}"]);
    w.sh(&r, &["notes", "add", "-m", "a note"]);
    let commits = [first, merged, head(&w, &r)];
    let read = || {
        commits
            .each_ref()
            .map(|id| commit_detail(&w.git(), &repo_at(&r), id))
    };
    let list = || see(&w, &r).unpushed;
    let (before, listed) = (read(), list());
    assert_eq!(listed[0].subject.as_str(), "caf\u{e9}");
    let renames = &before[2].as_ref().unwrap().files;
    assert_eq!(renames.iter().filter(|(kind, _)| *kind == 'R').count(), 5);

    let mailmap = w.path().join("mailmap");
    std::fs::write(&mailmap, "Other <example@example.invalid>\n").unwrap();
    let order = w.path().join("order");
    std::fs::write(&order, "module\nb3\n").unwrap();
    std::fs::write(r.join(".git/info/attributes"), "* diff=odd\n").unwrap();
    let (mailmap, order) = (mailmap.to_str().unwrap(), order.to_str().unwrap());
    let mut wrong = Vec::new();
    for (key, value) in [
        ("log.showSignature", "true"),
        ("log.showRoot", "false"),
        ("log.mailmap", "true"),
        ("mailmap.file", mailmap),
        ("log.date", "relative"),
        ("log.decorate", "full"),
        ("log.follow", "true"),
        ("log.diffMerges", "off"),
        ("log.diffMerges", "combined"),
        ("log.diffMerges", "remerge"),
        ("format.pretty", "oneline"),
        ("notes.displayRef", "*"),
        ("core.quotePath", "true"),
        ("color.ui", "always"),
        ("i18n.logOutputEncoding", "ISO-8859-1"),
        ("diff.renames", "false"),
        ("diff.renames", "copies"),
        ("diff.renameLimit", "1"),
        ("diff.orderFile", order),
        ("diff.orderFile", NO_ORDER),
        ("diff.ignoreSubmodules", "all"),
        ("diff.submodule", "log"),
        ("diff.noPrefix", "true"),
        ("diff.relative", "true"),
        ("diff.external", "false"),
        ("diff.odd.command", "false"),
        ("diff.odd.textconv", "false"),
    ] {
        w.sh(&r, &["config", "--global", key, value]);
        // With this one every `git log` fails, and the repo shows git's message.
        let no_list = value == NO_ORDER;
        if read() != before || (!no_list && list() != listed) {
            wrong.push(format!("{key}={value}"));
        }
        w.sh(&r, &["config", "--global", "--unset", key]);
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// Every file and folder below this one, with its time and content.
fn snapshot(dir: &Path) -> Vec<(PathBuf, SystemTime, Option<Vec<u8>>)> {
    let (mut found, mut folders) = (Vec::new(), vec![dir.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().map(Result::unwrap) {
            let (path, metadata) = (entry.path(), entry.metadata().unwrap());
            let content = metadata.is_file().then(|| std::fs::read(&path).unwrap());
            if metadata.is_dir() {
                folders.push(path.clone());
            }
            found.push((path, metadata.modified().unwrap(), content));
        }
    }
    found.sort();
    found
}

#[test]
fn reading_a_commit_contacts_no_remote_and_writes_nothing() {
    let w = World::new();
    let r = w.repo("api");
    merge(&w, &r);
    let contacts = tripwire(&w, &r);
    let before = snapshot(&r);
    whole(&w, &r);
    assert_eq!((contacts(), snapshot(&r) == before), (0, true));

    // A partial clone, where telling a rename from a new file needs both files.
    std::fs::remove_file(r.join("base")).unwrap();
    std::fs::write(r.join("renamed"), "base\n\n").unwrap();
    w.sh(&r, &["add", "-A"]);
    w.sh(&r, &["commit", "-qm", "rename"]);
    w.sh(&r, &["push", "-q"]);
    contacts();
    let remote = w.path().join("remotes/example/api.git");
    w.sh(&remote, &["config", "uploadpack.allowFilter", "true"]);
    let partial = w.path().join("partial");
    let url = format!("file://{}", remote.display());
    let clone = ["clone", "-q", "--no-checkout", "--filter=blob:none", &url];
    w.sh(
        &w.path(),
        &[&clone[..], &[partial.to_str().unwrap()]].concat(),
    );
    // The option and `GIT_NO_LAZY_FETCH` both came with git 2.45.
    let version = w.git().run(&r, &["--no-lazy-fetch", "version"], None);
    if !version.unwrap().ok() {
        eprintln!("skipped: this git is older than 2.45 and ignores GIT_NO_LAZY_FETCH");
        return;
    }
    let contacts = tripwire(&w, &partial);
    let before = snapshot(&partial);
    let id = head(&w, &partial);
    let failed = commit_detail(&w.git(), &repo_at(&partial), &id).unwrap_err();
    assert!(!failed.is_empty());
    assert_eq!((contacts(), snapshot(&partial) == before), (0, true));
}

#[test]
fn a_file_named_like_the_commit_does_not_confuse_the_read() {
    let w = World::new();
    let r = w.repo("api");
    let id = head(&w, &r);
    std::fs::write(r.join(id.as_str()), "").unwrap();
    assert_eq!(files(&whole(&w, &r)), ["A base"]);
}
