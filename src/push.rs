//! What a push sends: the plan a person confirms, and the push itself.

use std::collections::{HashMap, HashSet};
use std::io::Error;
use std::path::{Path, PathBuf};
use std::slice;

use crate::batch::Outcome;
use crate::config::Source;
use crate::discover::{Repo, reread_push_rules};
use crate::git::{CommitId, End, Git, GitOutput};
use crate::status::{self, BRANCH_REFS, Block, Commit, PushTarget, READ_LIMIT, RepoStatus};
use crate::text::{Clean, width};

/// What `git merge-base --is-ancestor` exits with when it is not one.
const NOT_AN_ANCESTOR: i32 = 1;
/// How git marks a branch in `--porcelain` output: sent, already there, refused.
const SENT: &str = " ";
/// Sent too, but by force or to a new branch or tag. The push here asks for
/// neither.
const SENT_OTHERWISE: [&str; 2] = ["+", "*"];
const UP_TO_DATE: &str = "=";
const REFUSED: &str = "!";
/// Why git refuses when the remote has commits this repo lacks.
const REMOTE_MOVED_ON: [&str; 2] = ["fetch first", "non-fast-forward"];
/// Said when the remote refused for that reason.
pub(crate) const REFRESH_TO_SEE: &str =
    "The remote has commits that are not here. Refresh to see them.";
/// Between the columns of a heading.
const GAP: &str = "   ";

/// Commit ids already shown, by repo path.
pub type Shown = HashMap<PathBuf, HashSet<CommitId>>;

/// One repo in a plan.
#[derive(Debug, PartialEq, Eq)]
pub struct PlanEntry {
    target: PushTarget,
    commits: Vec<Commit>,
    new: HashSet<CommitId>,
}

/// One line of a plan's list.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlanLine {
    /// Which repo, from where to where, and how many commits.
    Heading(String),
    /// One of its commits.
    Commit(String),
}

/// What a confirmation shows. Holds only repos that may push and have commits to push.
#[derive(Debug, PartialEq, Eq)]
pub struct PushPlan {
    entries: Vec<PlanEntry>,
    skipped: Vec<(Clean, &'static str)>,
    /// Why the list may leave out commits that a push would send.
    warnings: Vec<String>,
}

impl PushPlan {
    /// `shown` marks commits the table had not listed; None marks nothing.
    pub fn new(statuses: &[RepoStatus], shown: Option<&Shown>) -> Self {
        let mut plan = Self {
            entries: Vec::new(),
            skipped: Vec::new(),
            warnings: Vec::new(),
        };
        for status in statuses {
            let commits = &status.unpushed;
            match &status.push {
                Ok(target) if !commits.is_empty() => plan.entries.push(PlanEntry {
                    target: target.clone(),
                    commits: commits.clone(),
                    new: shown.map_or_else(HashSet::new, |shown| {
                        let listed = shown.get(&status.repo.path);
                        let ids = commits.iter().map(|commit| &commit.id);
                        ids.filter(|id| !listed.is_some_and(|listed| listed.contains(id)))
                            .cloned()
                            .collect()
                    }),
                }),
                Ok(_) => {}
                // These two hold no commits to count, so they are always named.
                Err(block @ (Block::NotFound | Block::ReadFailed(_))) => {
                    plan.skipped.push((status.repo.label.clone(), block.word()));
                }
                Err(block) if !commits.is_empty() => {
                    plan.skipped.push((status.repo.label.clone(), block.word()));
                }
                Err(_) => {}
            }
        }
        plan
    }

    /// Add what `warning` gives for the path of each repo to push. For what the
    /// statuses in `new` did not know, such as an earlier fetch that failed.
    pub(crate) fn warn(&mut self, warning: impl Fn(&Path) -> Option<String>) {
        let paths = self.entries.iter().map(|entry| &entry.target.repo().path);
        self.warnings.extend(paths.filter_map(|path| warning(path)));
    }

    /// Whether there is nothing to push.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether a blocked repo was left out.
    pub fn has_skipped(&self) -> bool {
        !self.skipped.is_empty()
    }

    /// "Push 71 commits from 3 repos?"
    pub fn question(&self) -> String {
        let commits = self.entries.iter().map(|entry| entry.commits.len()).sum();
        let repos = self.entries.len();
        format!(
            "Push {} from {}?",
            counted(commits, "commit"),
            counted(repos, "repo")
        )
    }

    /// Warnings, new commits, skipped repos and tags left out, one line each, in
    /// that order.
    pub fn notes(&self) -> Vec<String> {
        let mut notes = self.warnings.clone();
        let new = self.entries.iter().map(|entry| entry.new.len()).sum();
        if new > 0 {
            let commits = counted(new, "new commit");
            notes.push(format!("{commits} since the table was drawn"));
        }
        for (label, why) in &self.skipped {
            notes.push(format!("Skipping {label}: {why}"));
        }
        let commits = self.entries.iter().flat_map(|entry| &entry.commits);
        let tags: Vec<_> = commits
            .flat_map(|commit| &commit.tags)
            .map(Clean::as_str)
            .collect();
        if !tags.is_empty() {
            notes.push(format!("Tags not included: {}", tags.join(", ")));
        }
        notes
    }

    /// One heading per repo, then its commits.
    pub fn body(&self) -> Vec<String> {
        let lines = self.lines(usize::MAX).into_iter();
        lines
            .map(|(PlanLine::Heading(line) | PlanLine::Commit(line))| line)
            .collect()
    }

    /// The lines of `body`. The columns of the headings only line up if every
    /// heading then fits in this many terminal columns.
    pub(crate) fn lines(&self, columns: usize) -> Vec<PlanLine> {
        let headings: Vec<_> = self.entries.iter().map(PlanEntry::heading).collect();
        let widest = |column: usize| {
            let widths = headings.iter().map(|heading| width(&heading[column]));
            widths.max().unwrap_or_default()
        };
        let widths = [widest(0), widest(1), widest(2)];
        let longest = widths.iter().sum::<usize>() + 2 * width(GAP) + width(" commits");
        let aligned = longest <= columns;
        let mut lines = Vec::new();
        for (entry, heading) in self.entries.iter().zip(&headings) {
            // By display width, which the padding of `format!` does not know.
            let pad = |column: usize| {
                let missing = widths[column] - width(&heading[column]);
                " ".repeat(if aligned { missing } else { 0 })
            };
            let [label, route, count] = heading;
            lines.push(PlanLine::Heading(format!(
                "{label}{}{GAP}{route}{}{GAP}{}{count} {}",
                pad(0),
                pad(1),
                pad(2),
                plural(entry.commits.len(), "commit")
            )));
            for commit in &entry.commits {
                let mark = if entry.new.contains(&commit.id) {
                    '+'
                } else {
                    ' '
                };
                let line = format!("{mark} {} {}", commit.id.short(), commit.subject);
                lines.push(PlanLine::Commit(line));
            }
        }
        lines
    }

    /// Call only when the person has said yes to what `question`, `notes` and
    /// `body` showed.
    pub fn confirm(self) -> Vec<ConfirmedPush> {
        let entries = self.entries.into_iter();
        entries
            .map(|entry| ConfirmedPush {
                target: entry.target,
                count: entry.commits.len(),
            })
            .collect()
    }
}

impl PlanEntry {
    /// Which repo, from where to where, and how many commits.
    fn heading(&self) -> [String; 3] {
        let target = &self.target;
        [
            target.repo().label.to_string(),
            format!(
                "{} -> {} {}",
                Clean::new(target.branch()),
                target.address().label(),
                Clean::new(target.remote_branch())
            ),
            self.commits.len().to_string(),
        ]
    }
}

/// "1 commit", "2 commits".
fn counted(count: usize, what: &str) -> String {
    format!("{count} {}", plural(count, what))
}

fn plural(count: usize, what: &str) -> String {
    let ending = if count == 1 { "" } else { "s" };
    format!("{what}{ending}")
}

/// A push the person has confirmed. Nothing else can be pushed.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfirmedPush {
    target: PushTarget,
    count: usize,
}

impl ConfirmedPush {
    /// The repo to push.
    pub fn repo(&self) -> &Repo {
        self.target.repo()
    }
}

/// Push it, if the repo is still as it was confirmed and the config, read again
/// from `source`, still allows it. Also returns what to show about it: what git
/// and its hooks printed, and what is worth adding.
///
/// It sends the confirmed commit and what that builds on, whatever the branch
/// has by now. There is no time limit, because a hook may run for minutes.
pub fn push(git: &Git, source: &Source, confirmed: &ConfirmedPush) -> (Outcome, Vec<Clean>) {
    let target = &confirmed.target;
    let checked = newer_commits(git, source, target);
    // First, because a check that was cut short looks like a change.
    if git.stopped() {
        return (Outcome::NotStarted, Vec::new());
    }
    let newer = match checked {
        Ok(newer) => newer,
        Err(why) => return (Outcome::Changed, why),
    };
    let refspec = refspec(target);
    let out = git.run(&target.repo().path, &push_args(target, &refspec), None);
    result(confirmed, newer, out)
}

/// Check that the config still allows the push, that it still goes where it was
/// confirmed and that its commit is still on the branch. Returns how many
/// commits the branch has beyond it, or why there must be no push.
fn newer_commits(git: &Git, source: &Source, target: &PushTarget) -> Result<usize, Vec<Clean>> {
    let changed = || vec![Clean::new("changed since you confirmed")];
    // The rules can be minutes old, if an earlier push had a slow hook.
    let mut repo = target.repo().clone();
    reread_push_rules(source, slice::from_mut(&mut repo))
        .map_err(|error| not_checked(vec![Clean::new(&error.to_string())]))?;
    if !repo.may_push {
        return Err(Block::PullOnly.explain());
    }
    let now = match status::read(git, &repo).push {
        Ok(now) if now.same_destination(target) => now,
        Err(Block::ReadFailed(lines)) => return Err(not_checked(lines)),
        _ => return Err(changed()),
    };
    let (confirmed, tip) = (target.tip().as_str(), now.tip().as_str());
    // As in `read`, or a replaced commit could pass for one on the branch.
    let git = status::for_reading(git);
    let run = |args: &[&str]| {
        git.run(&target.repo().path, args, Some(READ_LIMIT))
            .map_err(|error| not_checked(vec![could_not_run(&error)]))
    };
    let ancestor = run(&["merge-base", "--is-ancestor", confirmed, tip])?;
    if ancestor.end == End::Exited(NOT_AN_ANCESTOR) {
        return Err(changed());
    }
    if !ancestor.ok() {
        return Err(not_checked(Clean::lines(&ancestor.stderr)));
    }
    let range = format!("{confirmed}..{tip}");
    let count = run(&["rev-list", "--count", &range, "--"])?;
    let number = String::from_utf8_lossy(&count.stdout).trim().parse();
    match number {
        Ok(number) if count.ok() => Ok(number),
        _ => Err(not_checked(Clean::lines(&count.stderr))),
    }
}

/// Why there was no push: the repo could not be checked, for this reason.
fn not_checked(reason: Vec<Clean>) -> Vec<Clean> {
    let heading = Clean::new("Not pushed, because it could not be checked:");
    [heading].into_iter().chain(reason).collect()
}

fn could_not_run(error: &Error) -> Clean {
    Clean::new(&format!("Could not run git: {error}"))
}

/// One commit id to one branch. `heads/` and not `refs/heads/`, so that git
/// refuses if the branch is gone from the remote, and does not make it again.
fn refspec(target: &PushTarget) -> String {
    let (tip, branch) = (target.tip().as_str(), target.remote_branch());
    format!("{tip}:heads/{branch}")
}

/// The arguments that push this.
///
/// Neither of the last two can be taken for an option. `read` never gives a
/// remote whose name begins with `-`, because `git remote get-url` refuses it,
/// and `refspec` begins with a commit id.
fn push_args<'a>(target: &'a PushTarget, refspec: &'a str) -> [&'a str; 6] {
    [
        "push",
        "--porcelain",
        "--no-follow-tags",
        "--recurse-submodules=no",
        target.remote(),
        refspec,
    ]
}

/// What became of the push, and what to show about it.
///
/// A hook can print anything, git's own lines included. So a push counts as
/// done only if git also ended with success and the last line about this commit
/// is for the confirmed branch: git prints its own line after the hook ran. A
/// last line for any other destination means that git's own went there, whatever
/// came before it. `heads/<branch>` is a short name, so a remote that lost the
/// branch can take it for another one. What this cannot see through is a process
/// that a hook leaves behind to print such a line after git's own.
///
/// A push that is not done is never called failed if any line says the commit
/// was sent. Git also fails when the remote has it all and only something after
/// that went wrong.
fn result(
    confirmed: &ConfirmedPush,
    newer: usize,
    out: std::io::Result<GitOutput>,
) -> (Outcome, Vec<Clean>) {
    let out = match out {
        Ok(out) => out,
        Err(error) => return (Outcome::PushFailed, vec![could_not_run(&error)]),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines: Vec<_> = stdout.lines().collect();
    let target = &confirmed.target;
    let own = format!("{BRANCH_REFS}{}", target.remote_branch());
    let about = lines_about(&lines, target.tip());
    let last_own = about.last().filter(|line| line.to == own);
    let sent_elsewhere = about.iter().rfind(|line| line.sent() && line.to != own);
    let outcome = match (out.end, last_own.map(|line| line.flag)) {
        // It may have reached the remote before it was ended.
        (End::Stopped | End::TimedOut, _) => Outcome::Unknown,
        (End::Exited(0), Some(SENT)) => Outcome::Pushed(confirmed.count),
        (End::Exited(0), Some(UP_TO_DATE)) => Outcome::AlreadyPushed,
        (End::Exited(_), _) if about.iter().any(LineAbout::sent) => Outcome::Unknown,
        (End::Exited(_), _) => Outcome::PushFailed,
    };
    if let Some(line) = last_own
        && outcome.is_done()
    {
        drop_git_lines(&mut lines, line.at);
    }
    let mut output: Vec<_> = lines.into_iter().map(Clean::new).collect();
    output.extend(Clean::lines(&out.stderr));

    let mut add = |line: &str| output.push(Clean::new(line));
    if outcome == Outcome::AlreadyPushed {
        add("The remote already had these commits.");
    }
    if outcome.is_done() && newer > 0 {
        add(&format!("{} stayed local.", counted(newer, "newer commit")));
    }
    if outcome == Outcome::Unknown {
        if let Some(line) = sent_elsewhere {
            let other = line.to.strip_prefix(BRANCH_REFS).unwrap_or(line.to);
            add(&format!(
                "By git's output, the commits went to {other} and not to {}.",
                target.remote_branch()
            ));
        }
        add("The push may have gone through. A refresh shows whether it did.");
    }
    if outcome == Outcome::PushFailed {
        if last_own.is_some_and(LineAbout::remote_moved_on) {
            add(REFRESH_TO_SEE);
        }
        match out.end {
            End::Exited(0) => add("git did not say what became of this push."),
            End::Exited(code) if output.is_empty() => {
                output.push(Clean::new(&format!("git failed with exit code {code}.")));
            }
            _ => {}
        }
        // Git exits with 1 when it was refused, by a hook or by the remote.
        // With another code and no word on the commit, the remote may have
        // taken it and then not been able to say so.
        if !matches!(out.end, End::Exited(0 | 1)) && about.is_empty() {
            output.push(Clean::new(
                "If the connection broke partway, the commits may have arrived. \
                 A refresh shows whether they did.",
            ));
        }
    }
    (outcome, output)
}

/// A line that says what became of the confirmed commit at one destination.
struct LineAbout<'a> {
    /// Which line of the output it is.
    at: usize,
    flag: &'a str,
    /// The full name of the ref.
    to: &'a str,
    summary: &'a str,
}

impl LineAbout<'_> {
    fn sent(&self) -> bool {
        self.flag == SENT || SENT_OTHERWISE.contains(&self.flag)
    }

    fn remote_moved_on(&self) -> bool {
        let says = |why: &&str| self.summary.contains(why);
        self.flag == REFUSED && REMOTE_MOVED_ON.iter().any(says)
    }
}

/// Every line about this commit, whether git or a hook printed it. Its form is
/// `<flag>\t<from>:<to>\t<summary>`.
fn lines_about<'a>(lines: &[&'a str], tip: &CommitId) -> Vec<LineAbout<'a>> {
    let read = |(at, line): (usize, &&'a str)| {
        let mut fields = line.splitn(3, '\t');
        let (flag, refs, summary) = (fields.next()?, fields.next()?, fields.next()?);
        let to = refs.strip_prefix(tip.as_str())?.strip_prefix(':')?;
        Some(LineAbout {
            at,
            flag,
            to,
            summary,
        })
    };
    lines.iter().enumerate().filter_map(read).collect()
}

/// Leave out what git printed around its line at `at`: `To <address>` right
/// before it, and `Done` right after. A hook's lines that look alike stay.
fn drop_git_lines(lines: &mut Vec<&str>, at: usize) {
    if lines.get(at + 1) == Some(&"Done") {
        lines.remove(at + 1);
    }
    lines.remove(at);
    if at > 0 && lines[at - 1].starts_with("To ") {
        lines.remove(at - 1);
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;
    use crate::status::{sample, sample_blocked};

    #[test]
    fn a_plan_lists_what_goes_and_what_does_not() {
        let mut api = sample("api", 2, 0);
        api.unpushed[1].tags = vec![Clean::new("v1")];
        let all = [
            api.clone(),
            sample_blocked("web", 1, Block::Diverged),
            sample("idle", 0, 3),
            sample_blocked("bare", 0, Block::NoRemote),
        ];
        let shown = Shown::from([(
            api.repo.path.clone(),
            HashSet::from([api.unpushed[1].id.clone()]),
        )]);
        let plan = PushPlan::new(&all, Some(&shown));
        assert_eq!(plan.question(), "Push 2 commits from 1 repo?");
        assert_eq!(
            plan.notes(),
            [
                "1 new commit since the table was drawn",
                "Skipping web: diverged",
                "Tags not included: v1"
            ]
        );
        let body = plan.body();
        assert_eq!(body.len(), 3);
        assert_eq!(
            body[0].split_whitespace().collect::<Vec<_>>().join(" "),
            "api main -> example/api main 2 commits"
        );
        assert!(
            body[1].starts_with(&format!("+ {} ", api.unpushed[0].id.short())),
            "{}",
            body[1]
        );
        assert!(
            body[2].starts_with(&format!("  {} ", api.unpushed[1].id.short())),
            "{}",
            body[2]
        );
        assert_eq!(plan.confirm().len(), 1);
    }

    #[test]
    fn a_plan_of_several_repos_lines_up() {
        let mut site = sample("website", 1, 0);
        site.unpushed[0].tags = vec![Clean::new("v1"), Clean::new("v2")];
        let all = [
            sample("api", 12, 0),
            sample_blocked("gone", 0, Block::NotFound),
            sample_blocked("bad", 0, Block::ReadFailed(Vec::new())),
            sample_blocked("mine", 1, Block::PullOnly),
            site,
        ];
        let plan = PushPlan::new(&all, None);
        assert_eq!(plan.question(), "Push 13 commits from 2 repos?");
        assert_eq!(
            plan.notes(),
            [
                "Skipping gone: not found",
                "Skipping bad: read failed",
                "Skipping mine: pull only",
                "Tags not included: v1, v2"
            ]
        );
        let body = plan.body();
        assert_eq!(body.len(), 15);
        assert_eq!(
            body[0],
            "api       main -> example/api main       12 commits"
        );
        assert_eq!(
            body[13],
            "website   main -> example/website main    1 commit"
        );
        assert!(body[1].starts_with("  "), "{}", body[1]);
        // A repo the table had not listed at all is all new.
        let plan = PushPlan::new(&all, Some(&Shown::new()));
        assert_eq!(plan.notes()[0], "13 new commits since the table was drawn");
        assert!(plan.has_skipped() && !plan.is_empty());
        assert!(PushPlan::new(&all[1..4], None).is_empty());
    }

    #[test]
    fn headings_line_up_only_where_they_fit() {
        let all = [sample("api", 1, 0), sample("bootstrap-website", 12, 0)];
        let plan = PushPlan::new(&all, None);
        let longest = width(&plan.body()[2]);
        let first = |columns| match plan.lines(columns).swap_remove(0) {
            PlanLine::Heading(line) => line,
            line => panic!("{line:?}"),
        };
        assert_eq!(first(longest), plan.body()[0]);
        assert_eq!(
            first(longest - 1),
            "api   main -> example/api main   1 commit"
        );
    }

    /// The one push of a repo with 3 commits to push.
    fn confirmed() -> ConfirmedPush {
        let mut pushes = PushPlan::new(&[sample("api", 3, 0)], None).confirm();
        pushes.pop().unwrap()
    }

    #[test]
    fn the_push_command() {
        let push = confirmed();
        let expected = format!("{}:heads/main", push.target.tip().as_str());
        assert_eq!(
            push_args(&push.target, &refspec(&push.target)),
            [
                "push",
                "--porcelain",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "origin",
                &expected
            ]
        );
    }

    #[test]
    fn the_outcome_needs_gits_own_line_and_its_exit_code() {
        let push = confirmed();
        let id = push.target.tip().as_str();
        let own =
            |flag: &str, summary: &str| format!("To /x\n{flag}\t{id}:refs/heads/main\t{summary}\n");
        let (sent, had) = (own(" ", "a..b"), own("=", "[up to date]"));
        let (behind, first) = (
            own("!", "[rejected] (non-fast-forward)"),
            own("!", "[rejected] (fetch first)"),
        );
        let hook_says_no = own("!", "[remote rejected] (declined)");
        let elsewhere = format!("To /x\n \t{id}:refs/heads/heads/main\ta..b\nDone\n");
        let not_here = format!("*\t{id}:refs/tags/\u{202e}x\t[new tag]\n");
        let there_already = format!("=\t{id}:refs/heads/heads/main\t[up to date]\n");
        let named_tag = "By git's output, the commits went to refs/tags/x and not to main.";
        let named = "By git's output, the commits went to heads/main and not to main.";
        let hint = "The remote has commits that are not here. Refresh to see them.";
        let broken = "If the connection broke partway, the commits may have arrived. \
                      A refresh shows whether they did.";
        let unknown = "The push may have gone through. A refresh shows whether it did.";
        let exit = End::Exited;
        let cases = [
            (exit(0), format!("{sent}Done\n"), Outcome::Pushed(3), vec![]),
            (
                exit(0),
                format!("{had}Done\n"),
                Outcome::AlreadyPushed,
                vec!["The remote already had these commits."],
            ),
            // What a hook printed first stays, whatever it looks like.
            (
                exit(0),
                format!("To do\nDone\n{had}{sent}Done\n"),
                Outcome::Pushed(3),
                vec!["To do", "Done", "To /x", had.lines().nth(1).unwrap()],
            ),
            (exit(1), behind, Outcome::PushFailed, vec![hint]),
            (exit(1), first.clone(), Outcome::PushFailed, vec![hint]),
            (exit(1), hook_says_no, Outcome::PushFailed, vec![]),
            (exit(1), sent.clone(), Outcome::Unknown, vec![unknown]),
            (exit(1), had.clone(), Outcome::PushFailed, vec![]),
            (
                exit(128),
                String::new(),
                Outcome::PushFailed,
                vec!["git failed with exit code 128.", broken],
            ),
            (
                exit(-1),
                "from a hook\n".to_owned(),
                Outcome::PushFailed,
                vec![broken],
            ),
            // What git exits with when a hook refuses the push.
            (
                exit(1),
                String::new(),
                Outcome::PushFailed,
                vec!["git failed with exit code 1."],
            ),
            // The remote did answer.
            (exit(128), had.clone(), Outcome::PushFailed, vec![]),
            // The commit went to a branch that was not confirmed.
            (
                exit(0),
                elsewhere.clone(),
                Outcome::Unknown,
                vec![named, unknown],
            ),
            (
                exit(1),
                format!("{first}{elsewhere}"),
                Outcome::Unknown,
                vec![named, unknown],
            ),
            // Only the last line about the commit can mark the push as done.
            (
                exit(0),
                format!("{not_here}{sent}"),
                Outcome::Pushed(3),
                vec![not_here.trim_end()],
            ),
            (
                exit(0),
                format!("{sent}{elsewhere}"),
                Outcome::Unknown,
                vec![named, unknown],
            ),
            (
                exit(0),
                format!("{had}{not_here}"),
                Outcome::Unknown,
                vec![named_tag, unknown],
            ),
            (
                exit(0),
                format!("{sent}{first}"),
                Outcome::Unknown,
                vec![unknown],
            ),
            // Not sent anywhere, by the last line, but an earlier one says so.
            (
                exit(0),
                format!("{sent}{there_already}"),
                Outcome::Unknown,
                vec![unknown],
            ),
            (
                exit(0),
                format!("{had}{there_already}"),
                Outcome::PushFailed,
                vec!["git did not say what became of this push."],
            ),
            // Refused there, or about another commit.
            (
                exit(1),
                format!("!\t{id}:refs/tags/heads/main\t[rejected]\n"),
                Outcome::PushFailed,
                vec![],
            ),
            (
                exit(1),
                " \tHEAD:refs/heads/x\ta..b\n".to_owned(),
                Outcome::PushFailed,
                vec![],
            ),
            (
                exit(0),
                String::new(),
                Outcome::PushFailed,
                vec!["git did not say what became of this push."],
            ),
            (End::Stopped, String::new(), Outcome::Unknown, vec![unknown]),
            (End::Stopped, sent, Outcome::Unknown, vec![unknown]),
        ];
        for (end, stdout, outcome, extra) in cases {
            let out = GitOutput {
                end,
                stdout: stdout.clone().into(),
                stderr: Vec::new(),
            };
            let (got, output) = result(&push, 0, Ok(out));
            let output: Vec<_> = output.iter().map(Clean::as_str).collect();
            // Only a push that worked loses git's own lines.
            let mut expected = Clean::lines(stdout.as_bytes());
            if got.is_done() {
                expected.clear();
            }
            let mut expected: Vec<_> = expected.iter().map(Clean::as_str).collect();
            let extra: Vec<_> = extra.into_iter().map(Clean::new).collect();
            expected.extend(extra.iter().map(Clean::as_str));
            assert_eq!((got, output), (outcome, expected), "{end:?} {stdout:?}");
        }
        let error = Error::new(ErrorKind::NotFound, "no such file");
        assert_eq!(
            result(&push, 0, Err(error)),
            (
                Outcome::PushFailed,
                vec![Clean::new("Could not run git: no such file")]
            )
        );
    }
}
