//! Read one repo from local data: what is unpushed, what can be pulled, and
//! whether it may be pushed or pulled at all.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use crate::discover::Repo;
use crate::git::{CommitId, End, Git, GitOutput};
use crate::remote::RemoteAddr;
use crate::text::{Clean, HIDDEN, width};

/// How long one git command in a read may take.
pub const READ_LIMIT: Duration = Duration::from_secs(10);

/// Set on every git in a read, and never on a fetch, pull or push.
const READ_SETTINGS: [(&str, &str); 3] = [
    // Keeps a partial clone from fetching a missing object by itself. It came
    // with git 2.45, and an older git ignores it.
    ("GIT_NO_LAZY_FETCH", "1"),
    // A push sends the real commits, so replaced ones must not be shown.
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    // The older way to replace parents, `.git/info/grafts`. This path cannot
    // exist. An empty file would do, but git warns about any it can open.
    ("GIT_GRAFT_FILE", "/dev/null/none"),
];
/// What `git remote get-url` exits with when the remote has no address.
const NO_SUCH_REMOTE: i32 = 2;
/// What `git rev-parse --verify` and `git show-ref --verify` exit with when
/// there is no such ref.
const NO_SUCH_REF: i32 = 1;
/// The remote a fetch uses when the branch does not name one.
const DEFAULT_REMOTE: &str = "origin";
/// Branches that are not worth naming in the State column.
const MAIN_BRANCHES: [&str; 2] = ["main", "master"];
/// How wide the push and pull columns are.
const COUNT_WIDTH: usize = 4;
const REMOTE_REFS: &str = "refs/remotes/";
pub(crate) const BRANCH_REFS: &str = "refs/heads/";
/// How git lists a tag next to a commit.
const TAG_MARK: &str = "tag: refs/tags/";
/// What git lists next to the oldest commit of a shallow clone.
const SHALLOW_MARK: &str = "grafted";
/// Id, subject and tags, each ended by a NUL.
const LOG_FORMAT: &str = "--format=%H%x00%s%x00%D";
const LOG_FIELDS: usize = 3;
/// Prints one commit with the files it changed. The commit's id follows, and `--`.
/// Most options override a setting of the person's git that could leave files
/// out, show them in another order or make git fail.
const SHOW: [&str; 11] = [
    "show",
    "-z",
    "--encoding=UTF-8",
    "--no-show-signature",
    // Not `-m`, whose meaning `log.diffMerges` can change.
    "--diff-merges=first-parent",
    "--root",
    "-M",
    // Git's own default, for `diff.renameLimit`.
    "-l1000",
    // No file with an order, for `diff.orderFile`.
    "-O/dev/null",
    "--ignore-submodules=none",
    "--name-status",
];
/// Author, date and message, each ended by a NUL.
const SHOW_FORMAT: [&str; 2] = ["--format=%an%x00%ad%x00%B%x00", "--date=iso"];
const SHOW_FIELDS: usize = 3;
/// Upstream, push destination, the upstream's remote, and its name there.
const TRACKING_FORMAT: &str =
    "--format=%(upstream)%00%(push)%00%(upstream:remotename)%00%(upstream:remoteref)";

/// Every ref that a row can depend on.
const REFS_FORMAT: &str = "--format=%(objectname) %(refname) %(symref)";
const REFS: [&str; 3] = ["refs/heads", "refs/remotes", "refs/tags"];
/// The repo's own settings, in its `.git` folder.
const CONFIG_FILES: [&str; 2] = ["config", "config.worktree"];
/// What git leaves in `.git` while something is not finished. Rebase first,
/// since a rebase can leave the others too.
const SIGNS: [(&str, Operation); 5] = [
    ("rebase-merge", Operation::Rebasing),
    ("rebase-apply", Operation::Rebasing),
    ("MERGE_HEAD", Operation::Merging),
    ("CHERRY_PICK_HEAD", Operation::CherryPicking),
    ("REVERT_HEAD", Operation::Reverting),
];

/// A commit in one of the lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// Its full id.
    pub id: CommitId,
    /// The first line of its message.
    pub subject: Clean,
    /// The names of the tags on it.
    pub tags: Vec<Clean>,
}

/// One commit in full.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitDetail {
    /// Its full id.
    pub id: CommitId,
    /// Who wrote it.
    pub author: Clean,
    /// When it was written, with the time zone of its author.
    pub date: Clean,
    /// The lines of its message. Empty if it has none.
    pub message: Vec<Clean>,
    /// The files it changed, each with git's letter for the kind of change. A
    /// rename shows `old -> new`. A merge is compared with its first parent.
    pub files: Vec<(char, Clean)>,
}

/// Something git started and has not finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// `git merge` stopped.
    Merging,
    /// `git rebase` or `git am` stopped.
    Rebasing,
    /// `git cherry-pick` stopped.
    CherryPicking,
    /// `git revert` stopped.
    Reverting,
}

/// Why a repo cannot push, pull or both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// An entry of the config that leads to no repo in the list.
    NotFound,
    /// Git could not read it, with git's own message.
    ReadFailed(Vec<Clean>),
    /// The branch has no commits yet.
    NoCommits,
    /// A merge or the like is not finished.
    InProgress(Operation),
    /// No branch is checked out.
    Detached,
    /// It has no remote.
    NoRemote,
    /// The branch has no upstream on a remote, or the local copy of it is gone.
    NoUpstream,
    /// The branch and its upstream each have commits the other lacks.
    Diverged,
    /// A push would not go to the upstream. Blocks only the push.
    PushElsewhere,
    /// The config says `push = false`. Blocks only the push.
    PullOnly,
}

impl Block {
    /// The State column's words.
    pub fn word(&self) -> &'static str {
        match self {
            Self::NotFound => "not found",
            Self::ReadFailed(_) => "read failed",
            Self::NoCommits => "no commits",
            Self::InProgress(Operation::Merging) => "merging",
            Self::InProgress(Operation::Rebasing) => "rebasing",
            Self::InProgress(Operation::CherryPicking) => "cherry-picking",
            Self::InProgress(Operation::Reverting) => "reverting",
            Self::Detached => "detached",
            Self::NoRemote => "no remote",
            Self::NoUpstream => "no upstream",
            Self::Diverged => "diverged",
            Self::PushElsewhere => "push elsewhere",
            Self::PullOnly => "pull only",
        }
    }

    /// A sentence or two for the right pane.
    pub fn explain(&self) -> Vec<Clean> {
        let text = match self {
            Self::NotFound => {
                "The config names this path, but it is not there or holds no repo in this list. \
                 Correct it in the config file."
            }
            Self::ReadFailed(lines) => {
                let heading = Clean::new("This repo could not be read:");
                return [heading].into_iter().chain(lines.iter().cloned()).collect();
            }
            Self::NoCommits => "This branch has no commits yet.",
            Self::InProgress(Operation::Merging) => {
                "A merge is not finished. Finish or abort it first."
            }
            Self::InProgress(Operation::Rebasing) => {
                "A rebase is not finished. Finish or abort it first."
            }
            Self::InProgress(Operation::CherryPicking) => {
                "A cherry-pick is not finished. Finish or abort it first."
            }
            Self::InProgress(Operation::Reverting) => {
                "A revert is not finished. Finish or abort it first."
            }
            Self::Detached => "No branch is checked out. Switch to a branch first.",
            Self::NoRemote => "This repo has no remote to push to or pull from.",
            Self::NoUpstream => {
                "This branch has no upstream on a remote, or the local copy of it is gone. \
                 To set one, push the branch yourself with git push -u."
            }
            Self::Diverged => {
                "This branch and its upstream each have commits the other lacks. \
                 Merge or rebase it yourself."
            }
            Self::PushElsewhere => {
                "Git may push this branch to another branch or repo than its upstream, \
                 so push it yourself. It can still be pulled here."
            }
            Self::PullOnly => "The config says push = false for this repo, so it is only pulled.",
        };
        vec![Clean::new(text)]
    }
}

/// Where a push would go and what it would send. Only `read` makes one, and
/// only for a repo that may push.
#[derive(Clone, PartialEq, Eq)]
pub struct PushTarget {
    repo: Repo,
    branch: String,
    upstream: String,
    remote: String,
    remote_branch: String,
    address: RemoteAddr,
    /// The push address git resolved, exactly as printed. It may hold a login,
    /// so never print it.
    push_url: String,
    tip: CommitId,
}

/// Written by hand, because `push_url` may hold a login.
impl std::fmt::Debug for PushTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushTarget")
            .field("repo", &self.repo)
            .field("branch", &self.branch)
            .field("upstream", &self.upstream)
            .field("remote", &self.remote)
            .field("remote_branch", &self.remote_branch)
            .field("address", &self.address)
            .field("push_url", &HIDDEN)
            .field("tip", &self.tip)
            .finish()
    }
}

impl PushTarget {
    /// The repo to push.
    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    /// The local branch, without `refs/heads/`. Untrusted text.
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// The remote's name. Untrusted text.
    pub fn remote(&self) -> &str {
        &self.remote
    }

    /// The branch's name on the remote, without `refs/heads/`. Untrusted text.
    pub fn remote_branch(&self) -> &str {
        &self.remote_branch
    }

    /// Where the push goes, for people to read.
    pub fn address(&self) -> &RemoteAddr {
        &self.address
    }

    /// The commit to send.
    pub fn tip(&self) -> &CommitId {
        &self.tip
    }

    /// Whether both are the same repo and branch, with the same upstream,
    /// remote, and exactly the same push address. The tip may differ.
    pub fn same_destination(&self, other: &PushTarget) -> bool {
        self.repo.path == other.repo.path
            && self.branch == other.branch
            && self.upstream == other.upstream
            && self.remote == other.remote
            && self.remote_branch == other.remote_branch
            && self.push_url == other.push_url
    }
}

#[cfg(test)]
impl PushTarget {
    /// The same commit to another address and branch.
    pub(crate) fn sent_to(self, url: &str, remote_branch: &str) -> Self {
        Self {
            address: RemoteAddr::parse(url),
            push_url: url.to_owned(),
            remote_branch: remote_branch.to_owned(),
            ..self
        }
    }
}

/// A repo that may pull. Only `read` makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullTarget {
    repo: Repo,
    branch: String,
    upstream: String,
}

impl PullTarget {
    /// The repo to pull.
    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    /// The local branch, without `refs/heads/`. Untrusted text.
    pub fn branch(&self) -> &str {
        &self.branch
    }
}

/// What a read found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoStatus {
    /// The repo that was read.
    pub repo: Repo,
    /// The branch that is checked out, if any.
    pub branch: Option<Clean>,
    /// How many files have uncommitted changes, new ones included.
    pub changed: usize,
    /// Commits the upstream lacks or, with no usable destination, on no known
    /// remote branch. Newest first.
    pub unpushed: Vec<Commit>,
    /// Commits only the upstream has. Newest first.
    pub to_pull: Vec<Commit>,
    /// The ten latest, filled only when both lists above are empty.
    pub recent: Vec<Commit>,
    /// The fetch address, for links and headings.
    pub address: Option<RemoteAddr>,
    /// The remote a fetch would use.
    pub fetch_from: Option<String>,
    /// Where a push goes, or why there is none.
    pub push: Result<PushTarget, Block>,
    /// What a pull needs, or why there is none.
    pub pull: Result<PullTarget, Block>,
    /// Set by the fetch code: git's output when the last fetch failed.
    pub fetch_failed: Option<Vec<Clean>>,
    /// What the cheap check saw when this was read. None if the read or the
    /// check failed.
    pub seen: Option<u64>,
}

impl RepoStatus {
    /// A repo nothing is known about, except why it can neither push nor pull.
    pub(crate) fn blocked(repo: &Repo, block: Block) -> Self {
        Self {
            repo: repo.clone(),
            branch: None,
            changed: 0,
            unpushed: Vec::new(),
            to_pull: Vec::new(),
            recent: Vec::new(),
            address: None,
            fetch_from: None,
            push: Err(block.clone()),
            pull: Err(block),
            fetch_failed: None,
            seen: None,
        }
    }

    /// Equal in everything but `seen`, which is never shown.
    pub fn shows_same(&self, other: &RepoStatus) -> bool {
        let shown = |status: &Self| Self {
            seen: None,
            ..status.clone()
        };
        shown(self) == shown(other)
    }

    /// How many commits are unpushed. None for a repo that could not be read,
    /// where the count is not known, for a `pull only` repo, whose count is
    /// never shown, and for an entry with no repo to count in.
    pub fn push_count(&self) -> Option<usize> {
        let known = !matches!(self.push, Err(Block::ReadFailed(_)));
        (known && self.repo.may_push).then_some(self.unpushed.len())
    }

    /// The State column: what blocks the repo or, failing that, what is worth
    /// knowing about it. Empty if nothing is.
    pub fn state(&self) -> Clean {
        // A block on the pull is always one on the push too.
        if let Err(block) = &self.pull {
            return Clean::new(block.word());
        }
        if let Err(block) = &self.push {
            return Clean::new(block.word());
        }
        if self.fetch_failed.is_some() {
            return Clean::new("fetch failed");
        }
        match &self.branch {
            Some(branch) if !MAIN_BRANCHES.contains(&branch.as_str()) => {
                Clean::new(&format!("on {branch}"))
            }
            _ if self.changed > 0 => Clean::new(&format!("{} changed", self.changed)),
            _ => Clean::default(),
        }
    }
}

/// One table row: name, push, pull and state, with a zero count left blank.
pub fn row(name: &str, push: &str, pull: &str, state: &str, name_width: usize) -> String {
    let count = |text| if text == "0" { "" } else { text };
    let (push, pull) = (count(push), count(pull));
    // By hand, because the padding of `format!` counts characters, not columns.
    let gap = " ".repeat(name_width.saturating_sub(width(name)));
    let line = format!("  {name}{gap} {push:>COUNT_WIDTH$} {pull:>COUNT_WIDTH$}  {state}");
    line.trim_end().to_owned()
}

/// "5 repos, 75 commits to push, 2 repos blocked", or None with nothing to push.
pub fn summary_line(statuses: &[RepoStatus]) -> Option<String> {
    let waiting = || {
        let counts = statuses.iter().map(|s| (s, s.push_count().unwrap_or(0)));
        counts.filter(|&(_, count)| count > 0)
    };
    let commits = waiting().map(|(_, count)| count).sum();
    if commits == 0 {
        return None;
    }
    let repos = counted(waiting().count(), "repo");
    let mut line = format!("{repos}, {} to push", counted(commits, "commit"));
    let blocked = waiting().filter(|(status, _)| status.push.is_err()).count();
    if blocked > 0 {
        line += &format!(", {} blocked", counted(blocked, "repo"));
    }
    Some(line)
}

/// "1 repo", "2 repos".
pub(crate) fn counted(count: usize, thing: &str) -> String {
    let ending = if count == 1 { "" } else { "s" };
    format!("{count} {thing}{ending}")
}

/// Read a repo from local data only.
pub fn read(git: &Git, repo: &Repo) -> RepoStatus {
    read_within(git, repo, READ_LIMIT)
}

/// A copy with the settings of a read, for any other command that has to see
/// the same commits as `read`. Never for a fetch, pull or push.
pub(crate) fn for_reading(git: &Git) -> Git {
    READ_SETTINGS
        .iter()
        .fold(git.skipping_launcher(), |git, (name, value)| {
            git.setting(name, value)
        })
}

/// `read` with another limit, for tests.
#[doc(hidden)]
pub fn read_within(git: &Git, repo: &Repo, limit: Duration) -> RepoStatus {
    if repo.missing {
        return RepoStatus::blocked(repo, Block::NotFound);
    }
    let reader = Reader::new(git, repo, limit);
    reader.read(repo, reader.look(repo))
}

/// The cheap check: None if the repo still looks as it did at `seen`, otherwise
/// a full read. For the timer only. Nothing that leads to a push may use it.
pub fn read_if_changed(git: &Git, repo: &Repo, seen: Option<u64>) -> Option<RepoStatus> {
    read_if_changed_within(git, repo, seen, READ_LIMIT)
}

/// `read_if_changed` with another limit than `READ_LIMIT`, for `read_each`.
pub fn read_if_changed_within(
    git: &Git,
    repo: &Repo,
    seen: Option<u64>,
    limit: Duration,
) -> Option<RepoStatus> {
    if repo.missing {
        return Some(RepoStatus::blocked(repo, Block::NotFound));
    }
    let reader = Reader::new(git, repo, limit);
    let look = reader.look(repo);
    if let Ok(look) = &look
        && look.seen.is_some()
        && look.seen == seen
    {
        return None;
    }
    Some(reader.read(repo, look))
}

/// Read one commit from local data. The error is git's output, and never empty.
pub fn commit_detail(git: &Git, repo: &Repo, id: &CommitId) -> Result<CommitDetail, Vec<Clean>> {
    let reader = Reader::new(git, repo, READ_LIMIT);
    let detail = reader.detail(id);
    detail.map_err(|ReadError(lines)| lines)
}

/// Why a read ended early, in lines for `Block::ReadFailed`.
#[derive(Debug, PartialEq, Eq)]
struct ReadError(Vec<Clean>);

impl ReadError {
    fn new(line: &str) -> Self {
        Self(vec![Clean::new(line)])
    }

    /// Output without the form it should have. Nothing is guessed from it.
    fn unexpected(command: &str) -> Self {
        Self::new(&format!(
            "git {command} printed something that could not be understood."
        ))
    }

    /// A git that did not succeed.
    fn failed(out: &GitOutput) -> Self {
        let mut lines = Clean::lines(&out.stderr);
        match out.end {
            End::TimedOut => lines.push(Clean::new("Stopped: git took too long.")),
            End::Stopped => lines.push(Clean::new("Stopped before git was done.")),
            End::Exited(code) if lines.is_empty() => {
                lines.push(Clean::new(&format!("git failed with exit code {code}.")));
            }
            End::Exited(_) => {}
        }
        Self(lines)
    }
}

/// The first step of every read, and all of the cheap check.
struct Look {
    /// Sums up what was found. None if some of it could not be read.
    seen: Option<u64>,
    /// What `git status` printed.
    status: Vec<u8>,
}

/// What `git status` says about the checkout.
#[derive(Debug, PartialEq, Eq)]
struct Head {
    /// None before the first commit.
    tip: Option<CommitId>,
    /// None when detached.
    branch: Option<String>,
    changed: usize,
}

/// What git's settings say about a branch. Any field may be empty.
#[derive(Debug, PartialEq, Eq)]
struct Tracking {
    upstream: String,
    push: String,
    remote: String,
    remote_ref: String,
}

/// A push address that was found to lead to the upstream.
struct Destination {
    remote_branch: String,
    address: RemoteAddr,
    push_url: String,
}

/// Runs the git commands of one read.
struct Reader<'a> {
    git: Git,
    dir: &'a Path,
    limit: Duration,
}

impl<'a> Reader<'a> {
    fn new(git: &Git, repo: &'a Repo, limit: Duration) -> Self {
        Self {
            git: for_reading(git),
            dir: &repo.path,
            limit,
        }
    }

    /// Look at what tells whether a repo changed. An error means that the repo
    /// cannot be read, or that a git was cut short and no other should follow.
    fn look(&self, repo: &Repo) -> Result<Look, ReadError> {
        let mut hasher = DefaultHasher::new();
        (&repo.path, repo.label.as_str(), repo.may_push).hash(&mut hasher);
        let files_known = self.hash_files(&mut hasher).is_ok();
        let refs_known = self.hash_refs(&mut hasher)?;
        // Last, because the read that may follow goes on from this.
        let status = self.output(&[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=normal",
        ])?;
        status.hash(&mut hasher);
        Ok(Look {
            seen: (files_known && refs_known).then(|| hasher.finish()),
            status,
        })
    }

    /// Add the repo's settings, and what git has not finished.
    fn hash_files(&self, hasher: &mut DefaultHasher) -> std::io::Result<()> {
        let git_dir = self.dir.join(".git");
        for name in CONFIG_FILES {
            let text = match std::fs::read(git_dir.join(name)) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            text.hash(hasher);
        }
        for (name, _) in SIGNS {
            git_dir.join(name).try_exists()?.hash(hasher);
        }
        Ok(())
    }

    /// Add where every branch and tag is. False if git could not say, which is
    /// an error only if it was cut short.
    fn hash_refs(&self, hasher: &mut DefaultHasher) -> Result<bool, ReadError> {
        let [heads, remotes, tags] = REFS;
        let out = self.run(&["for-each-ref", REFS_FORMAT, heads, remotes, tags]);
        let Ok(out) = out else {
            return Ok(false);
        };
        if matches!(out.end, End::TimedOut | End::Stopped) {
            return Err(ReadError::failed(&out));
        }
        out.stdout.hash(hasher);
        Ok(out.ok())
    }

    /// Read everything, going on from the first step.
    fn read(&self, repo: &Repo, look: Result<Look, ReadError>) -> RepoStatus {
        // Replaced on success, so that an early end can never leave a target.
        let mut status = RepoStatus::blocked(repo, Block::NotFound);
        let seen = look.and_then(|look| {
            self.fill(&mut status, &look.status)?;
            Ok(look.seen)
        });
        match seen {
            Ok(seen) => status.seen = seen,
            Err(ReadError(lines)) => {
                status.push = Err(Block::ReadFailed(lines.clone()));
                status.pull = Err(Block::ReadFailed(lines));
            }
        }
        status
    }

    /// Read everything into `status`, given what `git status` printed. After an
    /// error it holds what was found until then, and neither target.
    fn fill(&self, status: &mut RepoStatus, head: &[u8]) -> Result<(), ReadError> {
        let head = parse_status(head).ok_or_else(|| ReadError::unexpected("status"))?;
        status.branch = head.branch.as_deref().map(Clean::new);
        status.changed = head.changed;

        let remotes = self.text("remote", &["remote"])?;
        let remotes: Vec<_> = remotes.lines().collect();
        let tracking = match (&head.tip, &head.branch) {
            (Some(_), Some(branch)) => Some(self.tracking(branch)?),
            _ => None,
        }
        // A local branch can be an upstream too. Its remote is called ".".
        .filter(|tracking| remotes.contains(&tracking.remote.as_str()));
        let upstream = match &tracking {
            Some(tracking) => self.commit_at(&tracking.upstream)?.map(|id| (tracking, id)),
            None => None,
        };

        let remote = tracking.as_ref().map(|tracking| tracking.remote.as_str());
        let remote = remote.or_else(|| remotes.iter().copied().find(|&r| r == DEFAULT_REMOTE));
        // As git prints it. It may hold a login, so only its parts are kept.
        let fetch_url = match remote {
            Some(remote) => self.fetch_url(remote, upstream.is_some())?,
            None => None,
        };
        status.address = fetch_url.as_deref().map(RemoteAddr::parse);
        // A remote with no address cannot be fetched from.
        status.fetch_from = remote.filter(|_| fetch_url.is_some()).map(str::to_owned);
        let destination = match (&upstream, &fetch_url) {
            (Some((tracking, _)), Some(fetch_url)) => self.destination(tracking, fetch_url)?,
            _ => None,
        };
        let operation = self.operation()?;

        // Both ways from the upstream, even if pushes do not go there: that is
        // what decides whether a pull can fast-forward.
        let mut ahead = Vec::new();
        if let Some(tip) = &head.tip {
            let tip = tip.as_str();
            let mut to_pull = Vec::new();
            if let Some((_, id)) = &upstream {
                ahead = self.log(&[&format!("{}..{tip}", id.as_str())])?;
                to_pull = self.log(&[&format!("{tip}..{}", id.as_str())])?;
                // Two different commits always differ in at least one direction.
                if ahead.is_empty() && to_pull.is_empty() && tip != id.as_str() {
                    return Err(ReadError::unexpected("log"));
                }
            }
            let unpushed = if destination.is_some() {
                ahead.clone()
            } else {
                self.log(&[tip, "--not", "--remotes"])?
            };
            if unpushed.is_empty() && to_pull.is_empty() {
                status.recent = self.log(&["-n", "10", tip])?;
            }
            status.unpushed = unpushed;
            status.to_pull = to_pull;
        }

        let diverged = !ahead.is_empty() && !status.to_pull.is_empty();
        let tracking = upstream.map(|(tracking, _)| tracking);
        let no_remote = remotes.is_empty();
        let (branch, tip, tracking) = match ready(head, operation, no_remote, tracking, diverged) {
            Ok(parts) => parts,
            Err(block) => {
                status.push = Err(block.clone());
                status.pull = Err(block);
                return Ok(());
            }
        };
        status.pull = Ok(PullTarget {
            repo: status.repo.clone(),
            branch: branch.clone(),
            upstream: tracking.upstream.clone(),
        });
        status.push = match destination {
            _ if !status.repo.may_push => Err(Block::PullOnly),
            None => Err(Block::PushElsewhere),
            Some(destination) => Ok(PushTarget {
                repo: status.repo.clone(),
                branch,
                upstream: tracking.upstream.clone(),
                remote: tracking.remote.clone(),
                remote_branch: destination.remote_branch,
                address: destination.address,
                push_url: destination.push_url,
                tip,
            }),
        };
        Ok(())
    }

    fn tracking(&self, branch: &str) -> Result<Tracking, ReadError> {
        let full_name = format!("{BRANCH_REFS}{branch}");
        let out = self.text(
            "for-each-ref",
            &[
                "-c",
                "push.default=simple",
                "for-each-ref",
                TRACKING_FORMAT,
                &full_name,
            ],
        )?;
        parse_tracking(&out).ok_or_else(|| ReadError::unexpected("for-each-ref"))
    }

    /// The commit an upstream is at. None if it is not on a remote or is gone.
    fn commit_at(&self, upstream: &str) -> Result<Option<CommitId>, ReadError> {
        if !upstream.starts_with(REMOTE_REFS) {
            return Ok(None);
        }
        // `rev-parse` alone is not enough: once this ref is gone, it takes the
        // name for a branch called `refs/remotes/...`, if there is one.
        let exists = self.run(&["show-ref", "--verify", "--quiet", upstream])?;
        if exists.end == End::Exited(NO_SUCH_REF) {
            return Ok(None);
        }
        succeeded(exists)?;
        let commit = format!("{upstream}^{{commit}}");
        let out = self.run(&["rev-parse", "--verify", "--quiet", &commit])?;
        if out.end == End::Exited(NO_SUCH_REF) {
            return Ok(None);
        }
        let unexpected = || ReadError::unexpected("rev-parse");
        let out = String::from_utf8(succeeded(out)?).map_err(|_| unexpected())?;
        let id = one_line(&out).and_then(CommitId::parse);
        id.map(Some).ok_or_else(unexpected)
    }

    /// The address a remote is fetched from, as git prints it. None if it has
    /// no address, which is an error if the branch needs one.
    fn fetch_url(&self, remote: &str, needed: bool) -> Result<Option<String>, ReadError> {
        let out = self.run(&["remote", "get-url", remote])?;
        if !needed && out.end == End::Exited(NO_SUCH_REMOTE) {
            return Ok(None);
        }
        let unexpected = || ReadError::unexpected("remote get-url");
        let out = String::from_utf8(succeeded(out)?).map_err(|_| unexpected())?;
        let url = one_line(&out).ok_or_else(unexpected)?;
        Ok(Some(url.to_owned()))
    }

    /// Where a push goes, if that is the upstream, at its one address.
    fn destination(
        &self,
        tracking: &Tracking,
        fetch_url: &str,
    ) -> Result<Option<Destination>, ReadError> {
        let command = ["remote", "get-url", "--push", "--all", &tracking.remote];
        let urls = self.text("remote get-url", &command)?;
        let remote_branch = tracking.remote_ref.strip_prefix(BRANCH_REFS);
        // More than one line is more than one address.
        let (Some(push_url), Some(remote_branch)) = (one_line(&urls), remote_branch) else {
            return Ok(None);
        };
        let address = RemoteAddr::parse(push_url);
        let same_repo =
            push_url == fetch_url || address.same_github_repo(&RemoteAddr::parse(fetch_url));
        if tracking.push != tracking.upstream || !same_repo {
            return Ok(None);
        }
        Ok(Some(Destination {
            remote_branch: remote_branch.to_owned(),
            address,
            push_url: push_url.to_owned(),
        }))
    }

    /// The commits this range picks, newest first.
    fn log(&self, range: &[&str]) -> Result<Vec<Commit>, ReadError> {
        let mut args = vec![
            "log",
            "-z",
            // For `i18n.logOutputEncoding`, which would garble the subjects.
            "--encoding=UTF-8",
            "--no-show-signature",
            "--decorate=full",
            "--decorate-refs=refs/tags/*",
            LOG_FORMAT,
        ];
        args.extend(range);
        // Without this, git refuses a commit id that is also a file's name.
        args.push("--");
        parse_log(&self.output(&args)?).ok_or_else(|| ReadError::unexpected("log"))
    }

    fn detail(&self, id: &CommitId) -> Result<CommitDetail, ReadError> {
        // The `--` for the same reason as in `log`.
        let args = [&SHOW[..], &SHOW_FORMAT, &[id.as_str(), "--"]].concat();
        parse_detail(id, &self.output(&args)?).ok_or_else(|| ReadError::unexpected("show"))
    }

    /// What git has not finished here, by the files it leaves.
    fn operation(&self) -> Result<Option<Operation>, ReadError> {
        let git_dir = self.dir.join(".git");
        for (name, operation) in SIGNS {
            match git_dir.join(name).try_exists() {
                Ok(true) => return Ok(Some(operation)),
                Ok(false) => {}
                Err(error) => {
                    return Err(ReadError::new(&format!(
                        "Could not look for .git/{name}: {error}"
                    )));
                }
            }
        }
        Ok(None)
    }

    /// The output of a git that has to succeed, as text. `command` names it in
    /// the message if the output is not text.
    fn text(&self, command: &str, args: &[&str]) -> Result<String, ReadError> {
        String::from_utf8(self.output(args)?).map_err(|_| ReadError::unexpected(command))
    }

    /// The output of a git that has to succeed.
    fn output(&self, args: &[&str]) -> Result<Vec<u8>, ReadError> {
        succeeded(self.run(args)?)
    }

    fn run(&self, args: &[&str]) -> Result<GitOutput, ReadError> {
        self.git
            .run(self.dir, args, Some(self.limit))
            .map_err(|error| ReadError::new(&format!("Could not start git: {error}")))
    }
}

/// What a push and a pull both need, or the first block that applies, in the
/// order of `Block`.
fn ready(
    head: Head,
    operation: Option<Operation>,
    no_remote: bool,
    upstream: Option<&Tracking>,
    diverged: bool,
) -> Result<(String, CommitId, &Tracking), Block> {
    let tip = head.tip.ok_or(Block::NoCommits)?;
    if let Some(operation) = operation {
        return Err(Block::InProgress(operation));
    }
    let branch = head.branch.ok_or(Block::Detached)?;
    if no_remote {
        return Err(Block::NoRemote);
    }
    let upstream = upstream.ok_or(Block::NoUpstream)?;
    if diverged {
        return Err(Block::Diverged);
    }
    Ok((branch, tip, upstream))
}

/// The output of this git, if it succeeded.
fn succeeded(out: GitOutput) -> Result<Vec<u8>, ReadError> {
    if out.ok() {
        Ok(out.stdout)
    } else {
        Err(ReadError::failed(&out))
    }
}

/// The text of output that is exactly one line, and not an empty one.
fn one_line(out: &str) -> Option<&str> {
    let line = out.strip_suffix('\n')?;
    (!line.is_empty() && !line.contains('\n')).then_some(line)
}

/// Reads `git status --porcelain=v2 --branch -z`. None if any of it is not of
/// that form.
fn parse_status(out: &[u8]) -> Option<Head> {
    let (mut tip, mut branch, mut changed) = (None, None, 0);
    let mut records = out.strip_suffix(b"\0")?.split(|&b| b == 0);
    while let Some(record) = records.next() {
        if let Some(id) = record.strip_prefix(b"# branch.oid ") {
            let id = std::str::from_utf8(id).ok()?;
            tip = Some(match id {
                "(initial)" => None,
                id => Some(CommitId::parse(id)?),
            });
        } else if let Some(name) = record.strip_prefix(b"# branch.head ") {
            let name = std::str::from_utf8(name).ok()?;
            branch = Some((name != "(detached)").then(|| name.to_owned()));
        } else if record.starts_with(b"2 ") {
            // A rename. Its old path is a record of its own.
            records.next()?;
            changed += 1;
        } else if [b"1 ", b"u ", b"? "]
            .iter()
            .any(|&kind| record.starts_with(kind))
        {
            changed += 1;
        } else if !record.starts_with(b"# ") {
            return None;
        }
    }
    Some(Head {
        tip: tip?,
        branch: branch?,
        changed,
    })
}

/// Reads the one line `TRACKING_FORMAT` gives. None if there is not exactly one.
fn parse_tracking(out: &str) -> Option<Tracking> {
    let fields: Vec<_> = one_line(out)?.split('\0').collect();
    let [upstream, push, remote, remote_ref] = fields[..] else {
        return None;
    };
    Some(Tracking {
        upstream: upstream.to_owned(),
        push: push.to_owned(),
        remote: remote.to_owned(),
        remote_ref: remote_ref.to_owned(),
    })
}

/// Reads commits printed with `LOG_FORMAT`. None if any of it is not of that
/// form.
fn parse_log(out: &[u8]) -> Option<Vec<Commit>> {
    if out.is_empty() {
        return Some(Vec::new());
    }
    let fields: Vec<_> = out.strip_suffix(b"\0")?.split(|&b| b == 0).collect();
    let commits = fields.chunks(LOG_FIELDS).map(|commit| {
        let &[id, subject, tags] = commit else {
            return None;
        };
        Some(Commit {
            id: CommitId::parse(std::str::from_utf8(id).ok()?)?,
            subject: Clean::new(&String::from_utf8_lossy(subject)),
            tags: parse_tags(&String::from_utf8_lossy(tags))?,
        })
    });
    commits.collect()
}

/// Reads the commit printed by `SHOW`. None if any of it is not of that form.
fn parse_detail(id: &CommitId, out: &[u8]) -> Option<CommitDetail> {
    let mut fields = out.splitn(SHOW_FIELDS + 1, |&b| b == 0);
    let (author, date, message) = (fields.next()?, fields.next()?, fields.next()?);
    // A NUL ends the commit. Files, if any, come after a newline.
    let mut files = Vec::new();
    let rest = fields.next()?.strip_prefix(b"\0")?;
    if !rest.is_empty() {
        let rest = rest.strip_prefix(b"\n")?.strip_suffix(b"\0")?;
        let mut parts = rest.split(|&b| b == 0);
        while let Some(kind) = parts.next() {
            // For a rename or a copy, a number follows the letter.
            let kind = char::from(*kind.first()?);
            let mut path = String::from_utf8_lossy(parts.next()?).into_owned();
            if matches!(kind, 'R' | 'C') {
                path = format!("{path} -> {}", String::from_utf8_lossy(parts.next()?));
            }
            files.push((
                kind.is_ascii_uppercase().then_some(kind)?,
                Clean::new(&path),
            ));
        }
    }
    let text = |field| Clean::new(&String::from_utf8_lossy(field));
    Some(CommitDetail {
        id: id.clone(),
        author: text(author),
        date: text(date),
        message: Clean::lines(message),
        files,
    })
}

/// Reads the tags git lists next to a commit. No ref name holds a space, so
/// the separator is safe even though a name may hold a comma.
fn parse_tags(list: &str) -> Option<Vec<Clean>> {
    if list.is_empty() {
        return Some(Vec::new());
    }
    list.split(", ")
        .filter(|&mark| mark != SHALLOW_MARK)
        .map(|mark| mark.strip_prefix(TAG_MARK).map(Clean::new))
        .collect()
}

/// A repo on `main` at `https://github.com/example/<label>` that may push and
/// pull, with this many commits waiting.
#[cfg(test)]
pub(crate) fn sample(label: &str, unpushed: usize, to_pull: usize) -> RepoStatus {
    let commit = |position: usize| {
        let mut hasher = DefaultHasher::new();
        label.hash(&mut hasher);
        let id = format!("{:016x}{position:024x}", hasher.finish());
        Commit {
            id: CommitId::parse(&id).unwrap(),
            subject: Clean::new(&format!("commit {position} of {label}")),
            tags: Vec::new(),
        }
    };
    let repo = Repo {
        path: format!("/r/{label}").into(),
        label: Clean::new(label),
        may_push: true,
        missing: false,
    };
    let url = format!("https://github.com/example/{label}");
    let upstream = "refs/remotes/origin/main";
    let mut commits = (0..).map(commit);
    let unpushed: Vec<_> = commits.by_ref().take(unpushed).collect();
    let to_pull: Vec<_> = commits.by_ref().take(to_pull).collect();
    let recent: Vec<_> = if unpushed.is_empty() && to_pull.is_empty() {
        commits.take(10).collect()
    } else {
        Vec::new()
    };
    let tip = [&unpushed, &recent].into_iter().flatten().next();
    let tip = tip.map_or_else(|| commit(usize::MAX).id, |commit| commit.id.clone());
    RepoStatus {
        repo: repo.clone(),
        branch: Some(Clean::new("main")),
        changed: 0,
        unpushed,
        to_pull,
        recent,
        address: Some(RemoteAddr::parse(&url)),
        fetch_from: Some(DEFAULT_REMOTE.to_owned()),
        push: Ok(PushTarget {
            repo: repo.clone(),
            branch: "main".to_owned(),
            upstream: upstream.to_owned(),
            remote: DEFAULT_REMOTE.to_owned(),
            remote_branch: "main".to_owned(),
            address: RemoteAddr::parse(&url),
            push_url: url,
            tip,
        }),
        pull: Ok(PullTarget {
            repo,
            branch: "main".to_owned(),
            upstream: upstream.to_owned(),
        }),
        fetch_failed: None,
        seen: None,
    }
}

/// `sample`, but blocked. A block on the push alone leaves the pull allowed.
#[cfg(test)]
pub(crate) fn sample_blocked(label: &str, unpushed: usize, block: Block) -> RepoStatus {
    let mut status = sample(label, unpushed, 0);
    if !matches!(block, Block::PushElsewhere | Block::PullOnly) {
        status.pull = Err(block.clone());
    }
    status.repo.may_push = !matches!(block, Block::PullOnly | Block::NotFound);
    status.repo.missing = block == Block::NotFound;
    status.push = Err(block);
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn the_state_shows_what_blocks_first() {
        let topic = |mut status: RepoStatus| {
            status.changed = 2;
            status.branch = Some(Clean::new("fix-x"));
            status
        };
        let failed = |mut status: RepoStatus| {
            status.fetch_failed = Some(Vec::new());
            status
        };
        let idle = sample("api", 0, 0);
        assert_eq!((idle.state().as_str(), idle.recent.len()), ("", 10));
        let blocked = |block| failed(topic(sample_blocked("api", 1, block)));
        let unread = blocked(Block::ReadFailed(Vec::new()));
        let cases = [
            (unread, "read failed", None),
            (blocked(Block::Diverged), "diverged", Some(1)),
            (blocked(Block::PushElsewhere), "push elsewhere", Some(1)),
            (blocked(Block::PullOnly), "pull only", None),
            (failed(topic(sample("api", 1, 0))), "fetch failed", Some(1)),
            (topic(sample("api", 1, 0)), "on fix-x", Some(1)),
        ];
        for (status, state, count) in cases {
            assert_eq!(
                (status.state().as_str(), status.push_count()),
                (state, count)
            );
        }
    }

    #[test]
    fn the_summary_counts_what_waits_to_go_out() {
        let example = [
            sample("notes", 54, 0),
            sample("api", 12, 0),
            sample("website", 5, 0),
            sample("tools", 0, 3),
            sample_blocked("drafts", 3, Block::NoRemote),
            sample_blocked("site", 1, Block::Diverged),
        ];
        let line = "5 repos, 75 commits to push, 2 repos blocked";
        assert_eq!(summary_line(&example).as_deref(), Some(line));
        let one = summary_line(&[sample("api", 1, 0)]);
        assert_eq!(one.as_deref(), Some("1 repo, 1 commit to push"));
        assert_eq!(
            summary_line(&[sample_blocked("api", 2, Block::PullOnly)]),
            None
        );
        assert_eq!(summary_line(&[]), None);
    }

    #[test]
    fn a_row_leaves_a_zero_count_blank() {
        assert_eq!(
            row("api", "0", "2", "diverged", 5),
            "  api           2  diverged"
        );
        assert_eq!(row("api", "10", "0", "", 5), "  api     10");
    }

    #[test]
    fn status_output_of_another_form_is_refused() {
        let start = format!("# branch.oid {ID}\0# branch.head main\0");
        let read = |rest: &str| parse_status(format!("{start}{rest}").as_bytes());
        // Later gits may add headers, and `status.showStash` does.
        let head = read("# stash 1\x002 R. x\0? old\0? new\0").unwrap();
        assert_eq!((head.branch.as_deref(), head.changed), (Some("main"), 2));
        assert_eq!(head.tip, CommitId::parse(ID));
        for rest in ["? cut off", "2 R. no old path\0", "path\0", "\0"] {
            assert_eq!(read(rest), None, "{rest:?}");
        }
        for out in [
            "",
            "\0",
            "# branch.head main\0",
            &format!("# branch.oid {ID}\0"),
            "# branch.oid 0123\0# branch.head main\0",
        ] {
            assert_eq!(parse_status(out.as_bytes()), None, "{out:?}");
        }
    }

    #[test]
    fn tracking_output_of_another_form_is_refused() {
        assert!(parse_tracking("\0\0\0\n").is_some());
        for out in [
            "",
            "\n",
            "a\0b\0c\n",
            "a\0b\0c\0d",
            "a\0b\0c\0d\0e\n",
            "a\0b\0c\0d\na\0b\0c\0d\n",
        ] {
            assert_eq!(parse_tracking(out), None, "{out:?}");
        }
    }

    #[test]
    fn log_output_of_another_form_is_refused() {
        let tags = "grafted, tag: refs/tags/v1,rc, tag: refs/tags/a/b";
        let good = format!("{ID}\0one\0\x00{ID}\0\0{tags}\0");
        let commits = parse_log(good.as_bytes()).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[1].tags, [Clean::new("v1,rc"), Clean::new("a/b")]);
        assert_eq!(parse_log(b""), Some(Vec::new()));
        for out in [
            "\0".to_owned(),
            "warning: x\n".to_owned(),
            good[..good.len() - 1].to_owned(),
            format!("{ID}\0one\0"),
            format!("{ID}\0one\0\x00{ID}\0"),
            "0123\0one\0\0".to_owned(),
            format!("{ID}\0one\0refs/heads/main\0"),
        ] {
            assert_eq!(parse_log(out.as_bytes()), None, "{out:?}");
        }
    }
    #[test]
    fn show_output_of_another_form_is_refused() {
        let id = CommitId::parse(ID).unwrap();
        let read = |rest: &str| parse_detail(&id, format!("me\0now\0{rest}").as_bytes());
        let detail = read("one\n\ntwo\n\0\0\nM\0a\0R100\0b\0c\0C75\0d\0e\0").unwrap();
        let files = detail.files.iter();
        let files: Vec<_> = files.map(|(kind, path)| (*kind, path.as_str())).collect();
        assert_eq!(files, [('M', "a"), ('R', "b -> c"), ('C', "d -> e")]);
        assert_eq!(detail.message.len(), 3);
        assert_eq!(read("\0\0").map(|detail| detail.files), Some(vec![]));
        for rest in [
            "",
            "one",
            "one\0",
            "one\0\0M\0a\0",
            "one\0\0\n",
            "one\0\0\nM\0a",
            "one\0\0\nM\0",
            "one\0\0\nR100\0a\0",
            "one\0\0\n:100644\0a\0",
            "one\0\0\n\0a\0",
        ] {
            assert_eq!(read(rest), None, "{rest:?}");
        }
    }
}
