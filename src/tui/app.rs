//! What the full screen view knows, and how a key or a result changes it.
//!
//! Nothing here draws, waits or runs git: `App::update` takes a message and
//! returns what should be done about it.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::batch::{BatchEvent, Job, Outcome, Report};
use crate::cli::{in_total, place, sort, total, unfetched};
use crate::discover::Repo;
use crate::fetch::Seen;
use crate::git::CommitId;
use crate::push::{PushPlan, REFRESH_TO_SEE, Shown};
use crate::remote::PageUrl;
use crate::status::{Block, Commit, CommitDetail, RepoStatus, counted};
use crate::text::Clean;
use crate::tui::refresh::{OLD, RECHECK, RESORT, age};
use crate::tui::view::{self, Empty, TextLine};

/// `REFRESH_TO_SEE`, with the key that does it here.
const PRESS_R_TO_SEE: &str = "The remote has commits that are not here. Press r to see them.";
const ALREADY_REFRESHING: &str = "Already refreshing.";
const UNLISTED: &str = "This commit is no longer in the list.";

/// What has the focus. With one pane, also what is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// The table.
    Repos,
    /// The highlighted repo's commits.
    Commits,
    /// One of them in full, over the whole width.
    Commit,
}

/// What is in front of everything else.
#[derive(Debug, PartialEq, Eq)]
pub enum Overlay {
    /// Nothing.
    None,
    /// A push is being prepared: its repos wait for their fetch, then are read
    /// again.
    Preparing {
        /// Matches the answer to the request.
        ticket: u64,
        /// The repos to push, with what their rows listed when `P` was pressed.
        shown: Shown,
        /// Whether the request to read them is out.
        asked: bool,
    },
    /// The question whether to push. Nothing but its keys changes it.
    Confirm {
        /// What is asked, and exactly what a `y` pushes.
        plan: PushPlan,
        /// The first line shown of the list.
        scroll: usize,
        /// Whether `y` counts. Turns true once the dialog has been on the screen
        /// for a moment and earlier keys are thrown away.
        armed: bool,
    },
}

/// How far a repo is in a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    /// Its turn has not come.
    Waiting,
    /// Its push is under way.
    Pushing,
    /// Its pull is under way.
    Pulling,
    /// It is over.
    Finished(Outcome),
}

impl Activity {
    /// The State column's words.
    pub fn word(&self) -> String {
        match self {
            Self::Waiting => "waiting".to_owned(),
            Self::Pushing => "pushing".to_owned(),
            Self::Pulling => "pulling".to_owned(),
            Self::Finished(outcome) => outcome.word(),
        }
    }
}

/// What a run does to its repos.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Push,
    Pull,
}

impl Verb {
    fn activity(self) -> Activity {
        match self {
            Self::Push => Activity::Pushing,
            Self::Pull => Activity::Pulling,
        }
    }

    /// The key that does it.
    fn key(self) -> char {
        match self {
            Self::Push => 'P',
            Self::Pull => 'p',
        }
    }

    /// Said when there turns out to be no repo to do it to.
    fn nothing(self) -> &'static str {
        match self {
            Self::Push => "Nothing to push",
            Self::Pull => "Nothing to pull",
        }
    }
}

/// The run of pushes or pulls that is under way.
enum Run {
    /// There is none.
    None,
    /// The rows marked as waiting are pulled once their fetches have ended.
    Fetching,
    /// The jobs have been handed over.
    Going {
        verb: Verb,
        jobs: usize,
        /// The repo whose turn it is.
        current: Option<Clean>,
        /// How often Ctrl+C was pressed.
        stops: usize,
    },
}

/// The local pass that keeps an open view up to date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// There is none.
    Idle,
    /// Its results are taken in.
    Running,
    /// Its results are ignored, because something newer overtook it. The next
    /// one waits until this one has ended.
    Discarded,
}

/// Something that happened.
// Only a few exist at a time, so their size does not matter.
#[allow(clippy::large_enum_variant)]
pub enum Msg {
    /// A key was pressed, held or released.
    Key(KeyEvent),
    /// Repos found and read from local data, and where they were looked for.
    /// Fetches follow.
    Loaded(Vec<RepoStatus>, Empty),
    /// The config could not be read on `r`.
    LoadFailed(Clean),
    /// One repo's fetch ended, well or not, and the repo was read again.
    Fetched(Box<RepoStatus>),
    /// The page could not be opened.
    NotOpened(PageUrl),
    /// The answer to `Effect::Prepare`, unless `PlanFailed` is.
    Planned {
        /// The ticket of that request.
        ticket: u64,
        /// What there is to push.
        plan: PushPlan,
    },
    /// The config could not be read on `Effect::Prepare`.
    PlanFailed {
        /// The ticket of that request.
        ticket: u64,
        /// What is wrong with the config.
        why: Clean,
    },
    /// The answer to `Effect::ReadCommit`.
    Detail {
        /// The path of the repo it is in.
        repo: PathBuf,
        /// The commit that was asked for.
        id: CommitId,
        /// The commit, or git's output if it could not be read.
        detail: Result<CommitDetail, Vec<Clean>>,
    },
    /// A run got further.
    Batch(BatchEvent),
    /// A run is over. Every job has been reported.
    BatchDone,
    /// The time, from `clock`.
    Tick(Duration),
    /// Something may have changed on disk. Anyone may send it.
    Recheck,
    /// A pass began with these repos, found in these places.
    Found(Vec<Repo>, Empty),
    /// A repo that the pass found changed, read from local data.
    Reread(Box<RepoStatus>),
    /// A pass is over.
    PassDone {
        /// Why it could not even begin, if so.
        config_error: Option<Clean>,
    },
}

/// Something to do outside the state.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    /// Find the repos, read them from local data, then fetch each one.
    Refresh,
    /// Find the repos and read those that changed, from local data only.
    /// `Msg::PassDone` ends it.
    Recheck(Seen),
    /// Read these repos again and plan their push, by the push rules that the
    /// config holds by then. `Msg::Planned` or `Msg::PlanFailed` answers.
    Prepare {
        /// To be sent back with the answer.
        ticket: u64,
        /// The repos to push.
        repos: Vec<Repo>,
        /// The commits that the table listed.
        shown: Shown,
    },
    /// Read one commit in full. `Msg::Detail` answers.
    ReadCommit {
        /// The repo it is in.
        repo: Repo,
        /// The commit.
        id: CommitId,
    },
    /// Push or pull these, one at a time.
    Run(Vec<Job>),
    /// Stop the run: after the job under way or, the second time, at once.
    StopRun,
    /// Open a page in the browser.
    Open(PageUrl),
    /// Leave the program.
    Quit,
    /// Leave the program because of Ctrl+C, which has its own exit code.
    Interrupt,
}

/// One repo in the table.
pub struct Row {
    /// What the last read found.
    pub status: RepoStatus,
    /// Whether the person picked it.
    pub selected: bool,
    /// Whether its fetch has not ended yet.
    pub fetching: bool,
    /// How far it is in the current run, or how it ended in the last one.
    pub activity: Option<Activity>,
    /// When its last good fetch ended. None if it had none since opening.
    pub fetched_at: Option<Duration>,
}

impl Row {
    /// The State column.
    pub fn state(&self) -> Clean {
        match &self.activity {
            Some(activity) => Clean::new(&activity.word()),
            None => self.status.state(),
        }
    }

    /// Whether it has a pull count that a fetch keeps up to date.
    fn can_fetch(&self) -> bool {
        self.status.fetch_from.is_some()
    }
}

/// The state of the full screen view.
pub struct App {
    /// The repos in the order shown. Only `Loaded` changes the order, and `Tick`
    /// when the view is left alone.
    pub rows: Vec<Row>,
    /// The highlighted row. 0 if there are no rows.
    pub cursor: usize,
    /// What has the focus.
    pub screen: Screen,
    /// The highlighted line in the right pane, counted over commits.
    pub commit_cursor: usize,
    /// The first commit shown. It moves only to keep the highlight in view and
    /// the page full.
    pub commit_top: usize,
    /// The repo and id of the commit that is open in full. Set as long as
    /// `screen` is `Commit`. The highlight in the list can move away from it.
    pub open_commit: Option<(PathBuf, CommitId)>,
    /// That commit, once it is read.
    pub detail: Option<CommitDetail>,
    /// The first line shown of it.
    pub detail_scroll: usize,
    /// Git's output, if it could not be read.
    detail_error: Option<Vec<Clean>>,
    /// What is shown of the open commit, wrapped for the window. Kept, because a
    /// commit can have thousands of files.
    detail_lines: Vec<TextLine>,
    /// Whether the list of keys is open.
    pub help: bool,
    /// What covers the rest.
    pub overlay: Overlay,
    /// What came of each repo in the last run, in the order they finished.
    pub output: Vec<Report>,
    /// Whether the right pane shows that instead of commits.
    pub output_open: bool,
    /// The first line shown of it.
    pub output_scroll: usize,
    /// The repos that a pull left out, one line each, and then `output`, wrapped
    /// for the pane. Kept, because a hook can print thousands of lines.
    output_lines: Vec<TextLine>,
    /// The repos that the last pull left out, one line each.
    skipped: Vec<String>,
    run: Run,
    /// The total of the last run. Stays until its results are put away or the
    /// selection is changed.
    run_line: Option<String>,
    /// The ticket of the last push that was prepared.
    ticket: u64,
    /// Columns and rows of the window.
    window: (u16, u16),
    /// Whether two panes are shown.
    two_panes: bool,
    /// How many commits are shown at once, and how far a page key moves.
    page: usize,
    /// From opening or `r` until `Loaded` or `LoadFailed`.
    loading: bool,
    /// Why the config could not be read. Stays until it can be.
    load_error: Option<Clean>,
    /// Said once, until the next key.
    notice: Option<String>,
    /// Where the last `Loaded` looked for repos.
    searched: Option<Empty>,
    /// The time of the last `Tick`.
    now: Duration,
    /// When the last key came, or the table was last sorted by `Loaded`.
    last_key: Duration,
    pass: Pass,
    /// When the next pass is due.
    next_pass: Duration,
    /// Whether a pass is wanted sooner than that.
    recheck_wanted: bool,
    /// Whether the screen may differ from what was drawn last.
    changed: bool,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    /// An empty app that is already refreshing.
    pub fn new() -> Self {
        Self {
            rows: Vec::new(),
            cursor: 0,
            screen: Screen::Repos,
            commit_cursor: 0,
            commit_top: 0,
            open_commit: None,
            detail: None,
            detail_scroll: 0,
            detail_error: None,
            detail_lines: Vec::new(),
            help: false,
            overlay: Overlay::None,
            output: Vec::new(),
            output_open: false,
            output_scroll: 0,
            output_lines: Vec::new(),
            skipped: Vec::new(),
            run: Run::None,
            run_line: None,
            ticket: 0,
            window: view::MIN,
            two_panes: false,
            page: 1,
            loading: true,
            load_error: None,
            notice: None,
            searched: None,
            now: Duration::ZERO,
            last_key: Duration::ZERO,
            pass: Pass::Idle,
            next_pass: Duration::ZERO,
            recheck_wanted: false,
            changed: true,
        }
    }

    /// Whether anything on the screen may have changed since the last call.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// Take in the size of the window, in columns and rows. The highlight is in
    /// view again as soon as this returns.
    ///
    /// A window that is too small hides an open question, so that counts as new
    /// once it can be seen again.
    pub fn set_window(&mut self, columns: u16, rows: u16) {
        let before = self.window.0;
        // Not for the same size again, which waking the key reader reports.
        self.changed |= self.window != (columns, rows);
        self.window = (columns, rows);
        if view::output_columns(columns) != view::output_columns(before) {
            self.wrap_output();
        }
        if columns != before {
            self.wrap_detail();
        }
        if self.too_small()
            && let Overlay::Confirm { armed, .. } = &mut self.overlay
        {
            *armed = false;
        }
        self.set_layout(columns >= view::TWO_PANES, view::page(rows));
    }

    /// Whether two panes are shown, and how many commits fit.
    fn set_layout(&mut self, two_panes: bool, page: usize) {
        self.two_panes = two_panes;
        self.page = page;
        self.keep_in_view();
    }

    /// Whether the window has no room for anything but saying so.
    fn too_small(&self) -> bool {
        !view::fits(self.window.0, self.window.1)
    }

    /// Whether a run is under way, or a pull waits for its fetches.
    pub fn running(&self) -> bool {
        !matches!(self.run, Run::None)
    }

    /// Whether a question is on the screen that `y` does not answer yet.
    pub fn needs_arming(&self) -> bool {
        !self.too_small() && matches!(self.overlay, Overlay::Confirm { armed: false, .. })
    }

    /// Let `y` answer the question. Only for when it has been on the screen for
    /// a moment, and keys from before that are thrown away.
    pub fn arm(&mut self) {
        if self.needs_arming()
            && let Overlay::Confirm { armed, .. } = &mut self.overlay
        {
            *armed = true;
            self.changed = true;
        }
    }

    /// Take in what happened. Returns what to do about it, in order.
    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        let mut effects = Vec::new();
        // A key that a new question drops changes nothing.
        let dropping = matches!(msg, Msg::Key(_)) && self.needs_arming();
        // These come all the time by themselves, and see to `changed` where they
        // change something. Everything else is drawn, so that no new kind of
        // message can leave a question that was never on the screen.
        let from_the_timer = matches!(
            msg,
            Msg::Tick(_) | Msg::Recheck | Msg::Found(..) | Msg::Reread(_) | Msg::PassDone { .. }
        );
        let line = self.status_line();
        match msg {
            Msg::Key(key) if key.kind == KeyEventKind::Release => {}
            Msg::Key(key) => {
                self.notice = None;
                self.last_key = self.now;
                effects.extend(self.key(key));
            }
            Msg::Loaded(statuses, searched) => {
                self.searched = Some(searched);
                self.loaded(statuses);
            }
            Msg::LoadFailed(why) => {
                self.loading = false;
                self.load_error = Some(why);
                self.next_pass = self.now.saturating_add(RECHECK);
            }
            Msg::Fetched(status) => {
                // What the pass read may be from before the fetch.
                self.overtake_pass();
                // A repo that is gone by now has no row, and gets none.
                if let Some(at) = self.row_of(&status) {
                    let row = &mut self.rows[at];
                    row.fetching = false;
                    // Without a remote there was no fetch.
                    if status.fetch_failed.is_none() && status.fetch_from.is_some() {
                        row.fetched_at = Some(self.now);
                    }
                    let status = self.under_current_rules(at, *status);
                    self.replace(at, status);
                }
            }
            Msg::NotOpened(page) => {
                self.notice = Some(format!("No browser here. Open {}", page.as_str()));
            }
            Msg::Planned { ticket, plan } => self.planned(ticket, plan),
            Msg::PlanFailed { ticket, why } => {
                if self.is_prepared_by(ticket) {
                    self.overlay = Overlay::None;
                    self.load_error = Some(why);
                }
            }
            Msg::Detail { repo, id, detail } => self.detail_read(repo, id, detail),
            Msg::Batch(BatchEvent::Started(path)) => self.started(&path),
            Msg::Batch(BatchEvent::Finished(report)) => self.finished(report),
            Msg::BatchDone => self.batch_done(),
            Msg::Tick(now) => effects.extend(self.tick(now)),
            Msg::Recheck => self.recheck_wanted = true,
            // Late results of a pass that was overtaken change nothing.
            Msg::Found(repos, searched) if self.pass == Pass::Running => {
                self.found(&repos, searched);
            }
            Msg::Reread(status) if self.pass == Pass::Running => self.reread(*status),
            Msg::Found(..) | Msg::Reread(_) => {}
            Msg::PassDone { config_error } => self.pass_done(config_error),
        }
        // The timer can never set off a push or a pull, not even one that waits.
        if !from_the_timer {
            effects.extend(self.start_if_ready());
        }
        if !self.refreshing() && self.notice.as_deref() == Some(ALREADY_REFRESHING) {
            self.notice = None;
        }
        self.keep_in_view();
        let dropped = dropping && self.needs_arming();
        self.changed |= !(from_the_timer || dropped) || self.status_line() != line;
        effects
    }

    /// Whether the timer has to leave everything as it is.
    fn paused(&self) -> bool {
        self.loading || self.running() || self.overlay != Overlay::None
    }

    /// Take in the time, and start a pass if one is due. The only effect that
    /// ever comes of the timer is `Recheck`.
    fn tick(&mut self, now: Duration) -> Option<Effect> {
        self.now = now;
        // The clock never goes back. If it did, nothing may wait for hours.
        self.last_key = self.last_key.min(now);
        self.next_pass = self.next_pass.min(now.saturating_add(RECHECK));
        if self.paused() {
            return None;
        }
        let rested = now.saturating_sub(self.last_key) >= RESORT;
        if rested && !self.rows.iter().any(|row| row.selected) {
            self.sort_rows();
        }
        let due = self.recheck_wanted || now >= self.next_pass;
        if self.pass != Pass::Idle || !due {
            return None;
        }
        self.recheck_wanted = false;
        self.pass = Pass::Running;
        // From the rows and not from the last pass, so that a change is found
        // again if the pass that found it was thrown away.
        let rows = self.rows.iter().map(|row| &row.status);
        let seen = rows.filter_map(|status| Some((status.repo.path.clone(), status.seen?)));
        Some(Effect::Recheck(seen.collect()))
    }

    /// Ignore what a pass under way still finds, and make up for it afterwards.
    fn overtake_pass(&mut self) {
        if self.pass == Pass::Running {
            self.pass = Pass::Discarded;
            self.recheck_wanted = true;
        }
    }

    fn pass_done(&mut self, config_error: Option<Clean>) {
        if self.pass == Pass::Running {
            self.load_error = config_error;
        }
        if self.pass != Pass::Idle {
            self.next_pass = self.now.saturating_add(RECHECK);
        }
        self.pass = Pass::Idle;
    }

    /// Remove the rows of repos that are gone.
    fn found(&mut self, repos: &[Repo], searched: Empty) {
        self.changed |= self.searched.as_ref() != Some(&searched);
        self.searched = Some(searched);
        let paths: HashSet<_> = repos.iter().map(|repo| &repo.path).collect();
        let stays = |row: &Row| paths.contains(&row.status.repo.path);
        if self.rows.iter().all(stays) {
            return;
        }
        let place = |row: &Row| {
            let left = self.rows.iter().filter(|row| stays(row));
            let mut left = left.map(|row| &row.status.repo.path);
            left.position(|path| *path == row.status.repo.path)
        };
        let (cursor, vanished) = self.follow(place);
        self.cursor = cursor;
        if let Some(label) = vanished {
            self.close_vanished(&label);
        }
        if self.rows.iter().any(|row| row.selected && !stays(row)) {
            // It says which repos are still selected.
            self.run_line = None;
        }
        self.rows.retain(stays);
        self.changed = true;
    }

    /// Take in a repo that changed on disk. A new one goes last.
    fn reread(&mut self, mut status: RepoStatus) {
        let Some(at) = self.row_of(&status) else {
            self.rows.push(Row {
                status,
                selected: false,
                fetching: false,
                activity: None,
                fetched_at: None,
            });
            self.changed = true;
            return;
        };
        // A read does not fetch, so it cannot know whether the last fetch failed.
        status
            .fetch_failed
            .clone_from(&self.rows[at].status.fetch_failed);
        self.replace(at, status);
    }

    /// What to show of a status whose read began before the newest pass or
    /// refresh, which may have applied a changed config since.
    ///
    /// If so, only whether its fetch failed is taken over. Its push and pull
    /// targets go by the old rules too, and with them a repo that is now
    /// `push = false` could be pushed. The next pass reads what the fetch brought.
    ///
    /// After a push, the row can be the older one, because the read that follows a
    /// push has the rules from when it was prepared. The next pass then updates
    /// the row.
    fn under_current_rules(&mut self, at: usize, late: RepoStatus) -> RepoStatus {
        let current = &self.rows[at].status;
        if late.repo == current.repo {
            return late;
        }
        self.recheck_wanted = true;
        RepoStatus {
            fetch_failed: late.fetch_failed,
            ..current.clone()
        }
    }

    fn row_of(&self, status: &RepoStatus) -> Option<usize> {
        let mut rows = self.rows.iter();
        rows.position(|row| row.status.repo.path == status.repo.path)
    }

    /// Give a row another status.
    fn replace(&mut self, at: usize, status: RepoStatus) {
        let before = self.commit_ids();
        self.changed |= !self.rows[at].status.shows_same(&status);
        self.rows[at].status = status;
        self.follow_commit(&before);
    }

    /// The ids of `commits`.
    fn commit_ids(&self) -> Vec<CommitId> {
        let commits = self.commits().into_iter();
        commits.map(|commit| commit.id.clone()).collect()
    }

    /// Call after every change of a status, with the `commit_ids` from before it.
    /// If the commits are open, the highlighted one stays highlighted and on its
    /// line, as far as the ends of the list allow.
    fn follow_commit(&mut self, before: &[CommitId]) {
        let after = self.commit_ids();
        // Also so if it was not the status of the highlighted row.
        if before == after {
            return;
        }
        if self.screen == Screen::Repos {
            self.commit_cursor = 0;
            self.commit_top = 0;
            return;
        }
        let highlighted = before.get(self.commit_cursor);
        let moved_to = highlighted.and_then(|id| after.iter().position(|other| other == id));
        // If it is gone, the place in the list stays the same.
        if let Some(to) = moved_to {
            self.commit_top = (self.commit_top + to).saturating_sub(self.commit_cursor);
            self.commit_cursor = to;
        }
    }

    /// Sort the table again. The highlight stays on its repo.
    fn sort_rows(&mut self) {
        if self.rows.is_sorted_by_key(|row| place(&row.status)) {
            return;
        }
        let highlighted = self.current().map(|row| row.status.repo.path.clone());
        self.rows.sort_by_cached_key(|row| place(&row.status));
        let mut rows = self.rows.iter();
        let at = rows.position(|row| Some(&row.status.repo.path) == highlighted.as_ref());
        self.cursor = at.unwrap_or(0);
        self.changed = true;
    }

    /// The highlighted row. None only if there are no rows.
    pub fn current(&self) -> Option<&Row> {
        self.rows.get(self.cursor)
    }

    /// Where the last refresh that found its config looked for repos. None
    /// before the first.
    pub fn searched(&self) -> Option<&Empty> {
        self.searched.as_ref()
    }

    /// The right pane's commits in order: to push, to pull, or the latest.
    pub fn commits(&self) -> Vec<&Commit> {
        let row = self.current();
        row.map_or_else(Vec::new, |row| listed(&row.status).collect())
    }

    /// Whether one commit in full is what the screen shows, or would without
    /// help or a question. The output of a run covers it.
    pub fn shows_commit(&self) -> bool {
        self.screen == Screen::Commit && !self.output_open
    }

    /// The repo of the open commit. None if no commit is open.
    pub fn open_repo(&self) -> Option<&RepoStatus> {
        let (path, _) = self.open_commit.as_ref()?;
        let mut statuses = self.rows.iter().map(|row| &row.status);
        statuses.find(|status| status.repo.path == *path)
    }

    /// The open commit, if its repo still lists it.
    fn open_listed(&self) -> Option<&Commit> {
        let (_, id) = self.open_commit.as_ref()?;
        listed(self.open_repo()?).find(|commit| commit.id == *id)
    }

    /// The lines of the open commit, or what to say in their place.
    pub fn detail_lines(&self) -> &[TextLine] {
        &self.detail_lines
    }

    /// The line above the key hints.
    pub fn status_line(&self) -> String {
        if let Some(notice) = &self.notice {
            return notice.clone();
        }
        if let Some(line) = self.progress_line() {
            return line;
        }
        if let Some(error) = &self.load_error {
            return error.to_string();
        }
        if self.shows_commit() && self.open_listed().is_none() {
            return UNLISTED.to_owned();
        }
        if let Some(line) = &self.run_line {
            return self.with_age(line.clone());
        }
        if self.rows.iter().any(|row| row.selected) {
            return self.with_age(self.selection_line());
        }
        if self.loading {
            return "Looking for repos.".to_owned();
        }
        let fetching = self.rows.iter().filter(|row| row.fetching).count();
        if fetching > 0 {
            let all = self.rows.len();
            return format!("Fetching {} of {all}.", all - fetching);
        }
        self.with_age(self.idle_line())
    }

    /// How old the oldest pull count is, once that is worth saying.
    fn old(&self) -> Option<String> {
        let fetched = self.rows.iter().filter(|row| row.can_fetch());
        let oldest = fetched.filter_map(|row| row.fetched_at).min();
        let oldest = oldest.map(|at| self.now.saturating_sub(at));
        oldest.filter(|&old| old >= OLD).map(age)
    }

    /// Add how old the pull counts are, once that is worth saying.
    fn with_age(&self, line: String) -> String {
        let Some(old) = self.old() else {
            return line;
        };
        let note = format!("Pull counts are up to {old} old, r updates them.");
        if line.is_empty() {
            note
        } else {
            format!("{line} {note}")
        }
    }

    /// What a push or pull is doing. None if there is none under way.
    fn progress_line(&self) -> Option<String> {
        if let Overlay::Preparing { asked, .. } = self.overlay {
            let line = if asked {
                "Reading what there is to push. Esc cancels."
            } else {
                "Waiting for the fetch to end. Esc cancels the push."
            };
            return Some(line.to_owned());
        }
        let (verb, jobs, current, stops) = match &self.run {
            Run::None => return None,
            Run::Fetching => {
                let line = "Waiting for the fetch to end. Ctrl+C cancels the pull.";
                return Some(line.to_owned());
            }
            Run::Going {
                verb,
                jobs,
                current,
                stops,
            } => (verb, *jobs, current, stops),
        };
        let doing = match verb {
            Verb::Push => "Pushing",
            Verb::Pull => "Pulling",
        };
        Some(match (stops, current) {
            (0, None) => format!("{doing} {}.", counted(jobs, "repo")),
            (0, Some(label)) => {
                let place = (self.output.len() + 1).min(jobs);
                format!("{doing} {place} of {jobs}: {label}.")
            }
            (1, Some(label)) => {
                format!("Stopping once {label} is done. Ctrl+C again stops git now.")
            }
            (1, None) => "Stopping.".to_owned(),
            _ => "Stopping git.".to_owned(),
        })
    }

    /// Whether opening or `r` still has something under way. Worked out from the
    /// rows, so that it ends with the last fetch, however the results arrive.
    fn refreshing(&self) -> bool {
        self.loading || self.rows.iter().any(|row| row.fetching)
    }

    /// "4 selected: 71 commits to push, 1 repo blocked. 1 fetch failed."
    fn selection_line(&self) -> String {
        let selected = || self.rows.iter().filter(|row| row.selected);
        let sendable = selected().filter(|row| row.status.push.is_ok());
        let commits = sendable.map(|row| row.status.unpushed.len()).sum();
        let mut line = format!(
            "{} selected: {} to push",
            selected().count(),
            counted(commits, "commit")
        );
        let blocked = selected().filter(|row| is_skipped(&row.status)).count();
        if blocked > 0 {
            line += &format!(", {} blocked", counted(blocked, "repo"));
        }
        line.push('.');
        if let Some(failed) = self.failed_fetches() {
            line += &format!(" {failed}");
        }
        line
    }

    /// What to say with nothing selected and nothing under way. Empty if the
    /// table says it all.
    fn idle_line(&self) -> String {
        if self.rows.is_empty() {
            return "No repos found.".to_owned();
        }
        let statuses = || self.rows.iter().map(|row| &row.status);
        let nothing_to_push = statuses().all(|s| !is_unread(s) && s.push_count().unwrap_or(0) == 0);
        if !nothing_to_push {
            return self.failed_fetches().unwrap_or_default();
        }
        // Not counted among the failed ones as well.
        let is_missing = |row: &&Row| row.can_fetch() && row.fetched_at.is_none();
        let missing = self.rows.iter().filter(is_missing).count();
        let failed = self.failed_among(|row| !is_missing(&row));
        if missing == 0 && failed.is_none() && statuses().all(|s| s.to_pull.is_empty()) {
            let all = match self.old() {
                None => "Everything is pushed and up to date.",
                Some(_) => "Everything is pushed.",
            };
            return all.to_owned();
        }
        let mut line = "Nothing to push.".to_owned();
        if missing > 0 {
            let repos = counted(missing, "repo");
            line += &format!(" Pull counts are missing for {repos}.");
        }
        if let Some(failed) = failed {
            line += &format!(" {failed}");
        }
        line
    }

    /// "1 fetch failed.", or None if none did.
    fn failed_fetches(&self) -> Option<String> {
        self.failed_among(|_| true)
    }

    /// `failed_fetches` for some of the rows.
    fn failed_among(&self, counts: impl Fn(&Row) -> bool) -> Option<String> {
        let failed = |row: &&Row| row.status.fetch_failed.is_some() && counts(row);
        match self.rows.iter().filter(failed).count() {
            0 => None,
            1 => Some("1 fetch failed.".to_owned()),
            count => Some(format!("{count} fetches failed.")),
        }
    }

    /// Replace the rows. The highlight and the selection follow each repo's path.
    fn loaded(&mut self, mut statuses: Vec<RepoStatus>) {
        self.loading = false;
        self.load_error = None;
        self.next_pass = self.now.saturating_add(RECHECK);
        self.last_key = self.now;
        let commits = self.commit_ids();
        sort(&mut statuses);
        let place = |row: &Row| {
            let path = &row.status.repo.path;
            statuses.iter().position(|s| s.repo.path == *path)
        };
        let (cursor, vanished) = self.follow(place);
        self.cursor = cursor;
        if let Some(label) = vanished {
            self.close_vanished(&label);
        }

        let before = self.rows.drain(..);
        let before = before.map(|row| {
            let kept = (row.selected, row.activity, row.fetched_at);
            (row.status.repo.path, kept)
        });
        let mut before: HashMap<_, _> = before.collect();
        let rows = statuses.into_iter().map(|status| {
            let kept = before.remove(&status.repo.path).unwrap_or_default();
            let (selected, activity, fetched_at) = kept;
            Row {
                selected,
                fetching: true,
                activity,
                fetched_at,
                status,
            }
        });
        self.rows = rows.collect();
        self.follow_commit(&commits);
    }

    /// Where the highlight goes when only the rows that have a `place` are left,
    /// and the name of its repo if that has none.
    fn follow(&self, place: impl Fn(&Row) -> Option<usize>) -> (usize, Option<Clean>) {
        let vanished = self.current().filter(|row| place(row).is_none());
        let vanished = vanished.map(|row| row.status.repo.label.clone());
        // After a vanished row the next one that is left, or else the one before.
        let (before, after) = self.rows.split_at(self.cursor);
        let mut candidates = after.iter().chain(before.iter().rev());
        (candidates.find_map(place).unwrap_or(0), vanished)
    }

    /// Leave the commits of a repo that is no longer in the list.
    fn close_vanished(&mut self, label: &Clean) {
        self.commit_cursor = 0;
        self.commit_top = 0;
        if self.screen != Screen::Repos {
            self.go_back_to(Screen::Repos);
            self.notice = Some(format!("{label} is no longer in the list."));
        }
    }

    /// Open the highlighted commit in full.
    fn open_highlighted(&mut self) -> Option<Effect> {
        let repo = self.current()?.status.repo.clone();
        let id = self.commits().get(self.commit_cursor)?.id.clone();
        self.screen = Screen::Commit;
        self.open_commit = Some((repo.path.clone(), id.clone()));
        self.wrap_detail();
        Some(Effect::ReadCommit { repo, id })
    }

    /// Leave the open commit, if there is one, for the list or the table.
    fn go_back_to(&mut self, screen: Screen) {
        self.screen = screen;
        self.open_commit = None;
        self.detail = None;
        self.detail_error = None;
        self.detail_lines.clear();
        self.detail_scroll = 0;
    }

    /// Take in a commit, unless another one is open by now, or none.
    fn detail_read(
        &mut self,
        repo: PathBuf,
        id: CommitId,
        detail: Result<CommitDetail, Vec<Clean>>,
    ) {
        // A commit that was opened twice is read twice. It cannot have changed,
        // so what is there already stays, also if the second read failed.
        if self.open_commit != Some((repo, id)) || self.detail.is_some() {
            return;
        }
        match detail {
            Ok(detail) => self.detail = Some(detail),
            Err(output) => self.detail_error = Some(output),
        }
        self.wrap_detail();
    }

    /// Wrap the open commit, for a window of another width or once it is read.
    fn wrap_detail(&mut self) {
        // A smaller window shows none of it.
        let columns = self.window.0.max(view::MIN.0).into();
        self.detail_lines = match (&self.open_commit, &self.detail, &self.detail_error) {
            (None, ..) => Vec::new(),
            (_, Some(detail), _) => view::commit_lines(detail, columns),
            (_, None, Some(output)) => view::unread_commit_lines(output, columns),
            (_, None, None) => view::awaited_commit_lines(),
        };
    }

    /// The repos that `p` and `P` are for: the selected ones, or else the
    /// highlighted one.
    fn targets(&self) -> HashSet<PathBuf> {
        let selected = self.rows.iter().filter(|row| row.selected);
        let mut targets: Vec<_> = selected.collect();
        if targets.is_empty() {
            targets.extend(self.current());
        }
        let paths = targets.into_iter().map(|row| row.status.repo.path.clone());
        paths.collect()
    }

    /// Begin a push. `start_if_ready` goes on with it.
    fn prepare_push(&mut self) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        let rows = self.rows.iter().map(|row| &row.status);
        let rows = rows.filter(|status| targets.contains(&status.repo.path));
        let listed = |status: &RepoStatus| {
            let commits = status.unpushed.iter();
            commits.map(|commit| commit.id.clone()).collect()
        };
        self.ticket += 1;
        self.overlay = Overlay::Preparing {
            ticket: self.ticket,
            shown: rows.map(|s| (s.repo.path.clone(), listed(s))).collect(),
            asked: false,
        };
        self.overtake_pass();
    }

    /// Begin a pull. `start_if_ready` goes on with it.
    fn prepare_pull(&mut self) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        for row in &mut self.rows {
            let is_target = targets.contains(&row.status.repo.path);
            row.activity = is_target.then_some(Activity::Waiting);
        }
        self.overtake_pass();
        self.run_line = None;
        self.run = Run::Fetching;
    }

    /// Go on with a push or pull that waits for its fetches, once they ended.
    fn start_if_ready(&mut self) -> Option<Effect> {
        if self.loading {
            return None;
        }
        if let Overlay::Preparing {
            ticket,
            shown,
            asked: asked @ false,
        } = &mut self.overlay
        {
            let rows = self.rows.iter();
            let targets = rows.filter(|row| shown.contains_key(&row.status.repo.path));
            let targets: Vec<_> = targets.collect();
            if targets.iter().any(|row| row.fetching) {
                return None;
            }
            if targets.is_empty() {
                self.overlay = Overlay::None;
                self.say_gone(Verb::Push);
                return None;
            }
            *asked = true;
            return Some(Effect::Prepare {
                ticket: *ticket,
                repos: targets.iter().map(|row| row.status.repo.clone()).collect(),
                shown: shown.clone(),
            });
        }
        let waits = |row: &Row| row.activity.is_some() && row.fetching;
        if matches!(self.run, Run::Fetching) && !self.rows.iter().any(waits) {
            return self.start_pulls();
        }
        None
    }

    /// Pull the waiting repos that may be pulled.
    fn start_pulls(&mut self) -> Option<Effect> {
        let waiting = self.rows.iter().filter(|row| row.activity.is_some());
        let waiting: Vec<_> = waiting.map(|row| &row.status).collect();
        let any = !waiting.is_empty();
        let (mut jobs, mut skipped) = (Vec::new(), Vec::new());
        for status in waiting {
            match &status.pull {
                Ok(target) => jobs.push(Job::Pull(target.clone())),
                Err(block) => {
                    skipped.push(format!("Skipping {}: {}", status.repo.label, block.word()));
                }
            }
        }
        if !jobs.is_empty() {
            return Some(self.start(Verb::Pull, jobs, skipped));
        }
        self.run = Run::None;
        self.clear_activities();
        if any {
            self.say_nothing(Verb::Pull, &skipped);
        } else {
            self.say_gone(Verb::Pull);
        }
        None
    }

    /// Hand over a run. Exactly its repos are selected, so that what is left of
    /// them afterwards is what the same key tries again.
    fn start(&mut self, verb: Verb, jobs: Vec<Job>, skipped: Vec<String>) -> Effect {
        let paths: HashSet<_> = jobs.iter().map(|job| &job.repo().path).collect();
        for row in &mut self.rows {
            row.selected = paths.contains(&row.status.repo.path);
            row.activity = row.selected.then_some(Activity::Waiting);
        }
        self.run = Run::Going {
            verb,
            jobs: jobs.len(),
            current: None,
            stops: 0,
        };
        self.run_line = None;
        self.output.clear();
        self.skipped = skipped;
        self.output_open = true;
        self.output_scroll = 0;
        self.wrap_output();
        Effect::Run(jobs)
    }

    /// Whether this answers the push being prepared, and not one that was
    /// cancelled.
    fn is_prepared_by(&self, answered: u64) -> bool {
        matches!(self.overlay, Overlay::Preparing { ticket, .. } if ticket == answered)
    }

    /// Ask about a plan, unless its request was cancelled.
    fn planned(&mut self, answered: u64, mut plan: PushPlan) {
        if !self.is_prepared_by(answered) {
            return;
        }
        // The config has been read since.
        self.load_error = None;
        if plan.is_empty() {
            self.overlay = Overlay::None;
            self.say_nothing(Verb::Push, &plan.notes());
            return;
        }
        // The plan is made from local reads, which know of no fetch. A push can
        // then send more than it lists, and the question covers the table.
        plan.warn(|path| {
            let mut rows = self.rows.iter();
            let row = rows.find(|row| row.status.repo.path == *path)?;
            unfetched(&row.status)
        });
        self.overlay = Overlay::Confirm {
            plan,
            scroll: 0,
            armed: false,
        };
    }

    fn say_nothing(&mut self, verb: Verb, notes: &[String]) {
        let notes = notes.iter().map(|note| format!(" {note}."));
        let notes: String = notes.collect();
        self.notice = Some(format!("{}.{notes}", verb.nothing()));
    }

    fn say_gone(&mut self, verb: Verb) {
        self.notice = Some(format!("{}: no longer in the list.", verb.nothing()));
    }

    fn started(&mut self, path: &Path) {
        let Run::Going { verb, current, .. } = &mut self.run else {
            return;
        };
        let mut rows = self.rows.iter_mut();
        if let Some(row) = rows.find(|row| row.status.repo.path == *path) {
            row.activity = Some(verb.activity());
            *current = Some(row.status.repo.label.clone());
        }
    }

    fn finished(&mut self, mut report: Report) {
        if let Run::Going { current, .. } = &mut self.run {
            *current = None;
        }
        let mut rows = self.rows.iter();
        let at = rows.position(|row| row.status.repo.path == report.repo.path);
        if let Some(at) = at {
            let row = &mut self.rows[at];
            row.activity = Some(Activity::Finished(report.outcome));
            row.selected = !report.outcome.is_done();
            let fetched = match report.outcome {
                Outcome::Pulled(_) | Outcome::UpToDate => true,
                // Refused after the fetch, unless the remote is gone.
                Outcome::PullFailed => {
                    let after = report.after.as_ref();
                    after.is_some_and(|after| after.fetch_from.is_some())
                }
                _ => false,
            };
            if fetched {
                row.fetched_at = Some(self.now);
            }
            if let Some(mut after) = report.after.take() {
                // That read did not fetch, so it cannot know whether the last
                // fetch failed.
                after.fetch_failed = match report.outcome {
                    // These found the remote in the state that is now known.
                    Outcome::Pushed(_)
                    | Outcome::AlreadyPushed
                    | Outcome::Pulled(_)
                    | Outcome::UpToDate
                    | Outcome::PullFailed => None,
                    Outcome::FetchFailed => Some(report.output.clone()),
                    Outcome::PushFailed
                    | Outcome::Changed
                    | Outcome::Unknown
                    | Outcome::NotStarted => row.status.fetch_failed.take(),
                };
                let status = self.under_current_rules(at, after);
                self.replace(at, status);
            }
        }
        if report.outcome == Outcome::PushFailed {
            let lines = report.output.iter_mut();
            for line in lines.filter(|line| line.as_str() == REFRESH_TO_SEE) {
                *line = Clean::new(PRESS_R_TO_SEE);
            }
        }
        let columns = view::output_columns(self.window.0);
        self.output_lines
            .extend(view::report_lines(&report, columns));
        self.output.push(report);
    }

    /// Say what a run came to, and show it even if the output was closed
    /// meanwhile: it may hold why something failed.
    fn batch_done(&mut self) {
        let Run::Going { verb, .. } = self.run else {
            return;
        };
        self.run = Run::None;
        self.output_open = true;
        let mut counts = BTreeMap::new();
        for report in &self.output {
            *counts.entry(in_total(&report.outcome)).or_default() += 1;
        }
        let mut line = total(&counts).trim_end().to_owned();
        let left = self.output.iter().map(|report| report.outcome);
        let left: Vec<_> = left.filter(|outcome| !outcome.is_done()).collect();
        let failed = |outcome: &Outcome| {
            matches!(
                outcome,
                Outcome::PushFailed | Outcome::FetchFailed | Outcome::PullFailed
            )
        };
        let kind = if left.iter().all(failed) {
            "failed"
        } else {
            "unfinished"
        };
        let key = verb.key();
        match left.len() {
            0 => {}
            1 => line += &format!(" The {kind} repo is still selected: {key} tries again."),
            n => line += &format!(" The {n} {kind} repos are still selected: {key} tries again."),
        }
        self.run_line = Some(line);
    }

    /// The lines of the output pane: what is over, then the repos still to come.
    pub fn output_lines(&self) -> impl Iterator<Item = Cow<'_, TextLine>> {
        let over = self.output_lines.iter().map(Cow::Borrowed);
        let running = self.running();
        let to_come = self.rows.iter().filter_map(move |row| {
            let activity = row.activity.filter(|_| running)?;
            let over = matches!(activity, Activity::Finished(_));
            let line = || format!("{}: {}", row.status.repo.label, activity.word());
            (!over).then(|| Cow::Owned(TextLine::Heading(line())))
        });
        over.chain(to_come)
    }

    /// Wrap the output again, for a pane of another width or another run.
    fn wrap_output(&mut self) {
        let columns = view::output_columns(self.window.0);
        let skipped = self.skipped.iter();
        let mut lines: Vec<_> = skipped
            .flat_map(|line| view::heading_lines(line, columns))
            .collect();
        for report in &self.output {
            lines.extend(view::report_lines(report, columns));
        }
        self.output_lines = lines;
    }

    fn clear_activities(&mut self) {
        for row in &mut self.rows {
            row.activity = None;
        }
        self.run_line = None;
    }

    /// Put the output away and, once the run is over, its results too.
    fn close_output(&mut self) {
        self.output_open = false;
        if !self.running() {
            self.output.clear();
            self.skipped.clear();
            self.output_lines.clear();
            self.clear_activities();
        }
    }

    /// Ctrl+C: end what is under way, or the program if nothing is.
    fn interrupt(&mut self) -> Option<Effect> {
        if matches!(self.overlay, Overlay::Preparing { .. }) {
            self.overlay = Overlay::None;
            return None;
        }
        match &mut self.run {
            Run::None => Some(Effect::Interrupt),
            Run::Fetching => {
                self.run = Run::None;
                self.clear_activities();
                self.notice = Some("Nothing was pulled.".to_owned());
                None
            }
            Run::Going { stops, .. } => {
                *stops += 1;
                Some(Effect::StopRun)
            }
        }
    }

    /// Act on a key while something is in front of the rest. Nothing else sees
    /// the key then.
    fn overlay_key(&mut self, code: KeyCode) -> Option<Effect> {
        let armed = matches!(self.overlay, Overlay::Confirm { armed: true, .. });
        match code {
            KeyCode::Esc => self.overlay = Overlay::None,
            // Until it is armed, everything else was typed before the question
            // could be read.
            _ if !armed => {}
            KeyCode::Char('q') => self.overlay = Overlay::None,
            KeyCode::Char('y') => {
                let overlay = std::mem::replace(&mut self.overlay, Overlay::None);
                if let Overlay::Confirm { plan, .. } = overlay {
                    let jobs = plan.confirm().into_iter().map(Job::Push).collect();
                    return Some(self.start(Verb::Push, jobs, Vec::new()));
                }
            }
            code => {
                if let Overlay::Confirm { plan, scroll, .. } = &mut self.overlay {
                    let (lines, page) = view::plan_size(plan, self.window);
                    *scroll = scrolled(code, *scroll, lines, page);
                }
            }
        }
        None
    }

    /// Act on a key.
    fn key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            return self.interrupt();
        }
        // Shift is part of typing an uppercase letter. With anything else held,
        // the key is not the plain one.
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        // Nothing may happen that cannot be seen.
        if self.too_small() {
            let quits = key.code == KeyCode::Char('q') && !self.running();
            return quits.then_some(Effect::Quit);
        }
        if self.overlay != Overlay::None {
            return self.overlay_key(key.code);
        }
        let running = self.running();
        match key.code {
            KeyCode::Char('?') => self.help = !self.help,
            KeyCode::Esc | KeyCode::Char('q') if self.help => self.help = false,
            // Help covers what the other keys act on.
            _ if self.help => {}
            KeyCode::Esc | KeyCode::Char('q') if self.shows_commit() => {
                self.go_back_to(Screen::Commits);
            }
            // The commit is behind the output.
            KeyCode::Esc | KeyCode::Char('q') if self.screen == Screen::Commit => {
                self.close_output();
            }
            KeyCode::Esc | KeyCode::Char('q') if self.screen == Screen::Commits => {
                self.screen = Screen::Repos;
            }
            KeyCode::Esc if self.output_open => self.close_output(),
            KeyCode::Char('q') if running => {
                self.notice = Some("Ctrl+C stops the run.".to_owned());
            }
            // What a run is about stays as it is until the run is over.
            KeyCode::Esc | KeyCode::Char(' ' | 'a' | 'p' | 'P' | 'r') if running => {}
            KeyCode::Esc if self.any_selected() => self.select_all(false),
            KeyCode::Esc | KeyCode::Char('q') => return Some(Effect::Quit),
            KeyCode::Enter if self.screen == Screen::Repos && !self.rows.is_empty() => {
                self.screen = Screen::Commits;
            }
            KeyCode::Enter if self.screen == Screen::Commits && !self.output_open => {
                return self.open_highlighted();
            }
            // One commit takes the whole width, so there is no other pane.
            KeyCode::Tab if self.shows_commit() => {}
            KeyCode::Tab if self.two_panes && !self.rows.is_empty() => match self.screen {
                Screen::Repos => self.screen = Screen::Commits,
                Screen::Commits | Screen::Commit => self.go_back_to(Screen::Repos),
            },
            KeyCode::Char(' ') => {
                if let Some(row) = self.rows.get_mut(self.cursor) {
                    row.selected = !row.selected;
                }
                self.run_line = None;
            }
            KeyCode::Char('a') => {
                let all = self.rows.iter().all(|row| row.selected);
                self.select_all(!all);
            }
            KeyCode::Char('p') => self.prepare_pull(),
            KeyCode::Char('P') => self.prepare_push(),
            KeyCode::Char('r') if self.refreshing() => {
                self.notice = Some(ALREADY_REFRESHING.to_owned());
            }
            KeyCode::Char('r') => {
                self.overtake_pass();
                self.loading = true;
                self.clear_activities();
                return Some(Effect::Refresh);
            }
            KeyCode::Char('o') => return self.open(),
            code => self.go(code),
        }
        None
    }

    /// Whether Esc has a selection to clear before it quits.
    pub fn any_selected(&self) -> bool {
        self.rows.iter().any(|row| row.selected)
    }

    fn select_all(&mut self, selected: bool) {
        for row in &mut self.rows {
            row.selected = selected;
        }
        self.run_line = None;
    }

    /// Move the highlight that has the focus, if this is a key for that.
    fn go(&mut self, code: KeyCode) {
        match self.screen {
            Screen::Repos => {
                let to = moved(code, self.cursor, self.rows.len(), self.page);
                if to != self.cursor {
                    self.cursor = to;
                    self.commit_cursor = 0;
                    self.commit_top = 0;
                }
            }
            Screen::Commits | Screen::Commit if self.output_open => {
                let (lines, page) = self.output_size();
                self.output_scroll = scrolled(code, self.output_scroll, lines, page);
            }
            Screen::Commit => {
                let (lines, page) = self.detail_size();
                self.detail_scroll = scrolled(code, self.detail_scroll, lines, page);
            }
            Screen::Commits => {
                let count = self.commits().len();
                self.commit_cursor = moved(code, self.commit_cursor, count, self.page);
            }
        }
    }

    /// The page for the open or highlighted commit if GitHub has it, or for the
    /// repo.
    fn open(&mut self) -> Option<Effect> {
        let status = match self.screen {
            Screen::Commit => self.open_repo()?,
            Screen::Repos | Screen::Commits => &self.current()?.status,
        };
        let commit = match self.screen {
            Screen::Repos => None,
            // The commit is not in view.
            Screen::Commits | Screen::Commit if self.output_open => None,
            // None if it left the list: nothing says where it is now.
            Screen::Commit => self.open_listed(),
            Screen::Commits => self.commits().get(self.commit_cursor).copied(),
        };
        let only_here = commit.is_some_and(|commit| status.unpushed.contains(commit));
        let on_github = commit.filter(|_| !only_here).map(|commit| &commit.id);
        let address = status.address.as_ref();
        let Some(page) = address.and_then(|address| address.page(on_github)) else {
            self.notice = Some("No GitHub page for this repo.".to_owned());
            return None;
        };
        if only_here {
            self.notice = Some("Not on GitHub yet, opened the repo page.".to_owned());
        }
        Some(Effect::Open(page))
    }

    /// How many lines the output has, and how many are shown at once.
    fn output_size(&self) -> (usize, usize) {
        let page = view::output_page(self.window.1);
        (self.output_lines().count(), page)
    }

    /// How many lines the open commit has, and how many are shown at once.
    fn detail_size(&self) -> (usize, usize) {
        (self.detail_lines.len(), view::commit_page(self.window.1))
    }

    /// Bring the highlight back into a list that got shorter, and move the first
    /// commit shown no further than needed. Keep the pages of the output, of one
    /// commit and of the question full.
    fn keep_in_view(&mut self) {
        let (lines, page) = self.detail_size();
        self.detail_scroll = self.detail_scroll.min(lines.saturating_sub(page));
        let (lines, page) = self.output_size();
        self.output_scroll = self.output_scroll.min(lines.saturating_sub(page));
        if let Overlay::Confirm { plan, scroll, .. } = &mut self.overlay {
            let (lines, page) = view::plan_size(plan, self.window);
            *scroll = (*scroll).min(lines.saturating_sub(page));
        }
        let count = self.commits().len();
        let page = self.page.max(1);
        self.commit_cursor = self.commit_cursor.min(count.saturating_sub(1));
        let lowest = (self.commit_cursor + 1).saturating_sub(page);
        let highest = self.commit_cursor.min(count.saturating_sub(page));
        self.commit_top = self.commit_top.clamp(lowest, highest);
    }
}

/// The commits of a repo in order: to push, to pull, or the latest.
fn listed(status: &RepoStatus) -> impl Iterator<Item = &Commit> {
    // `recent` is empty unless both others are.
    let lists = [&status.unpushed, &status.to_pull, &status.recent];
    lists.into_iter().flatten()
}

/// Where a key moves a highlight in a list of `count` lines.
fn moved(code: KeyCode, from: usize, count: usize, page: usize) -> usize {
    let last = count.saturating_sub(1);
    let to = match code {
        KeyCode::Up | KeyCode::Char('k') => from.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => from + 1,
        KeyCode::PageUp => from.saturating_sub(page),
        KeyCode::PageDown => from + page,
        KeyCode::Char('g') => 0,
        KeyCode::Char('G') => last,
        _ => from,
    };
    to.min(last)
}

/// Where a key moves the first line shown, in a text of `lines` lines of which
/// `page` fit.
fn scrolled(code: KeyCode, from: usize, lines: usize, page: usize) -> usize {
    let places = lines.saturating_sub(page) + 1;
    moved(code, from, places, page)
}

/// Whether nothing is known about what it has to push.
fn is_unread(status: &RepoStatus) -> bool {
    matches!(status.push, Err(Block::NotFound | Block::ReadFailed(_)))
}

/// Whether a push would name it as skipped, as `PushPlan` does.
fn is_skipped(status: &RepoStatus) -> bool {
    status.push.is_err() && (is_unread(status) || !status.unpushed.is_empty())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::batch::BatchEvent;
    use crate::status::{sample, sample_blocked};

    /// An app that has read and fetched these repos, with two panes.
    pub(in crate::tui) fn app(statuses: &[RepoStatus]) -> App {
        let mut app = App::new();
        app.set_layout(true, 5);
        load(&mut app, statuses);
        app
    }

    /// Send `Loaded`, then `Fetched` for each repo.
    fn load(app: &mut App, statuses: &[RepoStatus]) {
        app.update(Msg::Loaded(statuses.to_vec(), Empty::default()));
        for status in statuses {
            fetched(app, status.clone());
        }
    }

    fn fetched(app: &mut App, status: RepoStatus) {
        assert_eq!(app.update(Msg::Fetched(Box::new(status))), []);
    }

    /// Send keys, named and separated by spaces. Returns every effect.
    pub(in crate::tui) fn press(app: &mut App, keys: &str) -> Vec<Effect> {
        let event = |name: &str| {
            let code = match name {
                "Esc" => KeyCode::Esc,
                "Enter" => KeyCode::Enter,
                "Tab" => KeyCode::Tab,
                "Space" => KeyCode::Char(' '),
                "Up" => KeyCode::Up,
                "Down" => KeyCode::Down,
                "PgUp" => KeyCode::PageUp,
                "PgDn" => KeyCode::PageDown,
                "^C" => return KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                _ => {
                    let mut chars = name.chars();
                    let key = chars.next().unwrap();
                    assert_eq!(chars.next(), None, "unknown key {name}");
                    KeyCode::Char(key)
                }
            };
            KeyEvent::new(code, KeyModifiers::NONE)
        };
        let events: Vec<_> = keys.split(' ').map(event).collect();
        let send = |event| app.update(Msg::Key(event));
        events.into_iter().flat_map(send).collect()
    }

    fn order(app: &App) -> Vec<&str> {
        let labels = app.rows.iter().map(|row| row.status.repo.label.as_str());
        labels.collect()
    }

    fn selected(app: &App) -> Vec<&str> {
        let rows = app.rows.iter().filter(|row| row.selected);
        rows.map(|row| row.status.repo.label.as_str()).collect()
    }

    /// The highlighted repo.
    fn label(app: &App) -> &str {
        app.current().unwrap().status.repo.label.as_str()
    }

    /// The one page these effects open.
    fn opened(effects: Vec<Effect>) -> String {
        match effects.as_slice() {
            [Effect::Open(page)] => page.as_str().to_owned(),
            other => panic!("{other:?}"),
        }
    }

    fn fetch_failed(label: &str) -> RepoStatus {
        let mut status = sample(label, 0, 0);
        status.fetch_failed = Some(vec![]);
        status
    }

    #[test]
    fn orders_by_work_and_does_not_move_on_fetch() {
        let mut a = App::new();
        a.update(Msg::Loaded(
            vec![
                sample("b", 0, 0),
                sample("a", 0, 0),
                sample("c", 1, 0),
                sample("d", 5, 0),
            ],
            Empty::default(),
        ));
        assert_eq!(order(&a), ["d", "c", "a", "b"]);
        a.update(Msg::Fetched(Box::new(sample("b", 9, 2))));
        assert_eq!(order(&a), ["d", "c", "a", "b"]);
        assert_eq!(a.rows[3].status.to_pull.len(), 2);
    }

    #[test]
    fn highlight_and_selection_follow_the_repo() {
        let mut a = app(&[sample("a", 3, 0), sample("b", 2, 0), sample("c", 1, 0)]);
        press(&mut a, "Down Space");
        assert_eq!(press(&mut a, "r"), [Effect::Refresh]);
        a.update(Msg::Loaded(
            vec![sample("b", 1, 0), sample("c", 9, 0), sample("new", 5, 0)],
            Empty::default(),
        ));
        assert_eq!(label(&a), "b");
        assert_eq!(selected(&a), ["b"]);
        let mut a = app(&[sample("a", 3, 0), sample("b", 2, 0), sample("c", 1, 0)]);
        press(&mut a, "Down r");
        a.update(Msg::Loaded(
            vec![sample("a", 3, 0), sample("c", 1, 0)],
            Empty::default(),
        ));
        assert_eq!(label(&a), "c"); // the next row after a vanished one

        // A second `api` appears, so the first one's label grows. Its path says it is the same repo.
        let mut a = app(&[sample("api", 1, 0), sample("web", 0, 0)]);
        press(&mut a, "Space r");
        let mut renamed = sample("api", 1, 0);
        renamed.repo.label = Clean::new("one/api");
        a.update(Msg::Loaded(
            vec![sample("two/api", 9, 0), renamed, sample("web", 0, 0)],
            Empty::default(),
        ));
        assert_eq!(label(&a), "one/api");
        assert_eq!(selected(&a), ["one/api"]);
    }

    #[test]
    fn moving_selecting_and_leaving() {
        let mut a = app(&[sample("a", 3, 0), sample("b", 2, 0), sample("c", 0, 0)]);
        press(&mut a, "G");
        assert_eq!(label(&a), "c");
        press(&mut a, "Down");
        assert_eq!(label(&a), "c");
        press(&mut a, "g j");
        assert_eq!(label(&a), "b");
        press(&mut a, "a");
        assert_eq!(selected(&a).len(), 3);
        press(&mut a, "a");
        assert_eq!(selected(&a).len(), 0);
        press(&mut a, "Space g Enter");
        assert_eq!(a.screen, Screen::Commits);
        press(&mut a, "Down PgDn");
        assert_eq!(a.commit_cursor, 2);
        assert_eq!(press(&mut a, "q"), []);
        assert_eq!(a.screen, Screen::Repos);
        press(&mut a, "? Esc");
        assert!(!a.help && selected(&a) == ["b"]);
        assert_eq!(press(&mut a, "Esc"), []);
        assert_eq!(selected(&a).len(), 0);
        press(&mut a, "Tab");
        assert_eq!(a.screen, Screen::Commits);
        a.set_layout(false, 5);
        press(&mut a, "Tab");
        assert_eq!(a.screen, Screen::Commits);
        assert_eq!(press(&mut a, "^C"), [Effect::Interrupt]);
        press(&mut a, "Esc");
        assert_eq!(press(&mut a, "q"), [Effect::Quit]);
    }

    #[test]
    fn esc_goes_back_one_step_at_a_time_and_then_quits() {
        type Start = fn() -> App;
        let table: Start = || app(&three());
        let pulling: Start = || {
            let mut a = App::new();
            a.update(Msg::Loaded(vec![sample("a", 0, 1)], Empty::default()));
            assert_eq!(press(&mut a, "p"), []); // waits for the fetch
            assert!(a.running());
            a
        };
        let pushing: Start = || {
            let mut a = confirming();
            press(&mut a, "y");
            a
        };
        let after = |outcome| {
            let mut a = pushing();
            finish(&mut a, "a", Outcome::Pushed(2), 0);
            finish(&mut a, "b", outcome, 1);
            a.update(Msg::BatchDone);
            a
        };
        let too_small = || {
            let mut a = table();
            a.set_window(79, 24);
            a
        };
        // How it starts, the keys before, how many times Esc does something
        // else first, and whether the next one quits.
        for (name, mut a, keys, steps, quits) in [
            ("no repos", app(&[]), "g", 0, true),
            ("still looking for repos", App::new(), "g", 0, true),
            ("table", table(), "g", 0, true),
            ("selection", table(), "a", 1, true),
            ("help", table(), "?", 1, true),
            ("help over a selection", table(), "Space ?", 2, true),
            ("commit list", table(), "Enter", 1, true),
            ("one commit", table(), "Enter Enter", 2, true),
            ("push being prepared", table(), "P", 1, true),
            ("question", confirming(), "G", 2, true),
            ("question, not armed", unarmed_with(&three()), "G", 2, true),
            ("output", after(Outcome::Pushed(1)), "g", 1, true),
            ("output, one left", after(Outcome::PushFailed), "g", 2, true),
            (
                "output in front",
                after(Outcome::Pushed(1)),
                "Enter",
                2,
                true,
            ),
            ("run", pushing(), "g", 3, false),
            ("run, help over the output", pushing(), "Enter ?", 5, false),
            ("pull waiting for its fetch", pulling(), "g", 3, false),
            ("window too small", too_small(), "g", 3, false),
        ] {
            press(&mut a, keys);
            let running = a.running();
            for step in 0..steps {
                assert_eq!(press(&mut a, "Esc"), [], "{name}, {step}");
                assert_eq!(a.running(), running, "{name}, {step}");
            }
            let last = if quits { vec![Effect::Quit] } else { vec![] };
            assert_eq!(press(&mut a, "Esc"), last, "{name}");
            assert_eq!(a.running(), running, "{name}");
        }
    }

    #[test]
    fn opening_pages() {
        let mut a = app(&[
            sample("api", 1, 1),
            sample_blocked("web", 0, Block::NoRemote),
        ]);
        assert!(opened(press(&mut a, "o")).ends_with("example/api"));
        assert!(opened(press(&mut a, "Enter o")).ends_with("example/api")); // not on GitHub yet
        assert_eq!(a.status_line(), "Not on GitHub yet, opened the repo page.");
        assert!(opened(press(&mut a, "Down o")).contains("example/api/commit/"));
        let page = sample("api", 0, 0).address.unwrap().page(None).unwrap();
        a.update(Msg::NotOpened(page));
        assert_eq!(
            a.status_line(),
            "No browser here. Open https://github.com/example/api"
        );

        a.rows[0].status.address = None;
        assert_eq!(press(&mut a, "o"), []);
        assert_eq!(a.status_line(), "No GitHub page for this repo.");
    }

    #[test]
    fn the_status_line() {
        let failed = fetch_failed("late");
        let mut a = app(&[
            sample("a", 54, 0),
            sample("b", 12, 0),
            sample("c", 5, 0),
            sample_blocked("d", 1, Block::Diverged),
            failed.clone(),
        ]);
        press(&mut a, "Space j Space j Space j Space");
        assert_eq!(
            a.status_line(),
            "4 selected: 71 commits to push, 1 repo blocked. 1 fetch failed."
        );
        assert_eq!(
            app(&[sample("a", 0, 0)]).status_line(),
            "Everything is pushed and up to date."
        );
        assert_eq!(
            app(&[failed, sample("a", 0, 0)]).status_line(),
            "Nothing to push. Pull counts are missing for 1 repo."
        );
        press(&mut a, "r r");
        assert_eq!(a.status_line(), "Already refreshing.");
    }

    #[test]
    fn the_status_line_claims_no_more_than_is_known() {
        let unread = || sample_blocked("bad", 0, Block::ReadFailed(vec![]));
        let cases = [
            (vec![sample("a", 0, 2)], "Nothing to push."),
            (vec![sample("a", 1, 0)], ""),
            (vec![sample("a", 0, 0), unread()], ""),
            (vec![sample_blocked("a", 0, Block::NotFound)], ""),
            (
                vec![sample("a", 1, 0), fetch_failed("b"), fetch_failed("c")],
                "2 fetches failed.",
            ),
        ];
        for (statuses, line) in cases {
            assert_eq!(app(&statuses).status_line(), line, "{statuses:?}");
        }
        // A blocked repo counts when a push would name it as skipped.
        let mut a = app(&[
            sample("a", 1, 0),
            sample_blocked("b", 0, Block::NoUpstream),
            unread(),
        ]);
        press(&mut a, "a");
        assert_eq!(
            a.status_line(),
            "3 selected: 1 commit to push, 1 repo blocked."
        );
    }

    #[test]
    fn no_repos_at_all() {
        let mut a = App::new();
        let keys = "Up Down k j g G PgUp PgDn Space a Enter Tab o ? ? ? Esc";
        assert_eq!(press(&mut a, keys), []);
        assert_eq!(a.status_line(), "Looking for repos.");
        a.update(Msg::Loaded(vec![], Empty::default()));
        for two_panes in [false, true] {
            a.set_layout(two_panes, 5);
            assert_eq!(press(&mut a, keys), []);
            assert_eq!((a.cursor, a.commit_cursor, a.commit_top), (0, 0, 0));
            assert!(a.current().is_none() && a.commits().is_empty());
            assert_eq!(a.screen, Screen::Repos);
            assert_eq!(a.status_line(), "No repos found.");
        }
        assert_eq!(press(&mut a, "r"), [Effect::Refresh]);
        // Every repo goes away while its commits are open.
        let mut a = app(&[sample("a", 1, 0), sample("b", 1, 0)]);
        press(&mut a, "G Enter r");
        a.update(Msg::Loaded(vec![], Empty::default()));
        assert_eq!((a.cursor, a.screen), (0, Screen::Repos));
        assert_eq!(press(&mut a, "q"), [Effect::Quit]);
    }

    #[test]
    fn a_vanished_repo_closes_its_commits() {
        let mut a = app(&[sample("a", 3, 0), sample("b", 3, 0), sample("c", 1, 0)]);
        press(&mut a, "G Enter r");
        a.update(Msg::Loaded(
            vec![sample("a", 3, 0), sample("b", 3, 0)],
            Empty::default(),
        ));
        assert_eq!(label(&a), "b"); // the last row vanished
        assert_eq!(a.screen, Screen::Repos);
        assert_eq!(a.status_line(), "c is no longer in the list.");
        // Its fetch may still end.
        fetched(&mut a, sample("c", 7, 7));
        assert_eq!(order(&a), ["a", "b"]);
        assert!(a.rows.iter().all(|row| row.fetching));
        assert!(a.rows.iter().all(|row| row.status.unpushed.len() == 3));
    }

    #[test]
    fn a_refresh_always_ends() {
        let two = [sample("a", 1, 0), sample("b", 1, 0)];
        let mut a = App::new();
        assert_eq!(press(&mut a, "r"), []); // opening is a refresh too
        a.update(Msg::Loaded(two.to_vec(), Empty::default()));
        assert_eq!(a.status_line(), "Already refreshing.");
        assert_eq!(press(&mut a, "j"), []);
        assert_eq!(a.status_line(), "Fetching 0 of 2.");
        for status in [&two[0], &two[0], &sample("gone", 1, 0)] {
            fetched(&mut a, status.clone());
            assert_eq!(a.status_line(), "Fetching 1 of 2.");
        }
        assert_eq!(press(&mut a, "r"), []);
        fetched(&mut a, two[1].clone());
        assert_eq!(a.status_line(), ""); // no longer "Already refreshing."
        assert_eq!(press(&mut a, "r"), [Effect::Refresh]);
        // A late result does not end a refresh that is still finding repos.
        fetched(&mut a, two[0].clone());
        assert_eq!(press(&mut a, "r"), []);
        a.update(Msg::Loaded(vec![], Empty::default()));
        assert_eq!(press(&mut a, "r"), [Effect::Refresh]);
    }

    #[test]
    fn a_config_error_stays_until_the_config_can_be_read() {
        let mut a = app(&[sample("a", 0, 0)]);
        press(&mut a, "r");
        a.update(Msg::LoadFailed(Clean::new("bad config")));
        assert_eq!(order(&a), ["a"]);
        press(&mut a, "j Space");
        assert_eq!(a.status_line(), "bad config");
        assert_eq!(press(&mut a, "Esc r"), [Effect::Refresh]);
        load(&mut a, &[sample("a", 0, 0)]);
        assert_eq!(a.status_line(), "Everything is pushed and up to date.");
    }

    #[test]
    fn the_highlighted_commit_stays_in_range_and_in_view() {
        let place = |a: &App| (a.commit_cursor, a.commit_top);
        let mut a = app(&[sample("a", 20, 0), sample("b", 9, 0)]);
        press(&mut a, "Enter j j j j");
        assert_eq!(place(&a), (4, 0));
        press(&mut a, "j");
        assert_eq!(place(&a), (5, 1));
        press(&mut a, "k k k");
        assert_eq!(place(&a), (2, 1)); // still in view, so nothing scrolls
        press(&mut a, "G");
        assert_eq!(place(&a), (19, 15));
        fetched(&mut a, sample("a", 8, 0));
        assert_eq!(place(&a), (7, 3));
        press(&mut a, "r");
        a.update(Msg::Loaded(
            vec![sample("a", 2, 0), sample("b", 1, 0)],
            Empty::default(),
        ));
        assert_eq!((label(&a), place(&a)), ("a", (1, 0)));
        // The same repo keeps its place, another one starts at the top.
        press(&mut a, "Esc k Enter");
        assert_eq!(place(&a), (1, 0));
        press(&mut a, "Esc j");
        assert_eq!((label(&a), place(&a)), ("b", (0, 0)));
        // A list can become empty, and a window too small to hold a row.
        a.set_layout(true, 0);
        fetched(&mut a, sample_blocked("b", 0, Block::NoCommits));
        a.rows[1].status.recent.clear();
        press(&mut a, "Enter j PgDn G");
        assert_eq!(place(&a), (0, 0));
        assert!(opened(press(&mut a, "o")).ends_with("example/b"));
    }

    #[test]
    fn a_resize_keeps_the_highlight_in_view_without_a_key() {
        let place = |a: &App| (a.commit_cursor, a.commit_top);
        let mut a = app(&[sample("a", 20, 0)]);
        a.set_layout(true, 10);
        press(&mut a, "Enter PgDn k");
        assert_eq!(place(&a), (9, 1));
        a.set_layout(false, 4);
        assert_eq!(place(&a), (9, 6)); // shrinking moves the list up to it
        a.set_layout(true, 8);
        assert_eq!(place(&a), (9, 6)); // growing with enough below moves nothing
        a.set_layout(true, 16);
        assert_eq!(place(&a), (9, 4)); // and otherwise keeps the page full
        a.set_layout(true, 100);
        assert_eq!(place(&a), (9, 0));
        // The new layout holds for the next key too.
        a.set_layout(false, 3);
        press(&mut a, "g PgDn Tab");
        assert_eq!((place(&a), a.screen), ((3, 1), Screen::Commits));
    }

    #[test]
    fn modifiers_and_releases() {
        let mut a = app(&[sample("a", 1, 0), sample("b", 0, 0)]);
        let mut send = |key: char, modifiers, kind| {
            let event = KeyEvent::new_with_kind(KeyCode::Char(key), modifiers, kind);
            let effects = a.update(Msg::Key(event));
            (effects, a.cursor, selected(&a).len())
        };
        let press = KeyEventKind::Press;
        for held in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            for key in ['a', 'q', 'r', 'o', 'j', 'G', ' ', '?'] {
                assert_eq!(send(key, held, press), (vec![], 0, 0), "{key} {held}");
            }
        }
        assert_eq!(send('c', KeyModifiers::ALT, press), (vec![], 0, 0));
        assert_eq!(send('G', KeyModifiers::SHIFT, press), (vec![], 1, 0));
        let none = KeyModifiers::NONE;
        assert_eq!(send('q', none, KeyEventKind::Release), (vec![], 1, 0));
        assert_eq!(send('k', none, KeyEventKind::Repeat), (vec![], 0, 0));
        assert!(!a.help);
    }

    #[test]
    fn help_covers_the_other_keys() {
        let mut a = app(&[sample("a", 1, 0), sample("b", 0, 0)]);
        assert_eq!(press(&mut a, "? j a r o Enter Tab"), []);
        assert_eq!((a.cursor, a.screen, a.help), (0, Screen::Repos, true));
        assert_eq!(selected(&a).len(), 0);
        assert_eq!(press(&mut a, "q"), []);
        assert!(!a.help);
        press(&mut a, "Enter ? Esc");
        assert_eq!(a.screen, Screen::Commits);
        assert_eq!(press(&mut a, "? ^C"), [Effect::Interrupt]);
    }

    /// What `P` leads to: the answer to `Prepare`, read from these repos.
    pub(in crate::tui) fn planned(app: &mut App, effects: &[Effect], statuses: &[RepoStatus]) {
        let [
            Effect::Prepare {
                ticket,
                repos,
                shown,
            },
        ] = effects
        else {
            panic!("{effects:?}")
        };
        let read = statuses.iter().filter(|s| repos.contains(&s.repo));
        let read: Vec<_> = read.cloned().collect();
        let plan = PushPlan::new(&read, Some(shown));
        let ticket = *ticket;
        assert_eq!(app.update(Msg::Planned { ticket, plan }), []);
    }

    /// All of these selected, with the dialog open but not armed yet.
    pub(in crate::tui) fn unarmed_with(statuses: &[RepoStatus]) -> App {
        let mut app = app(statuses);
        let effects = press(&mut app, "a P");
        planned(&mut app, &effects, statuses);
        assert!(matches!(app.overlay, Overlay::Confirm { armed: false, .. }));
        app
    }

    pub(in crate::tui) fn confirming_with(statuses: &[RepoStatus]) -> App {
        let mut app = unarmed_with(statuses);
        app.arm();
        app
    }

    fn three() -> [RepoStatus; 3] {
        [
            sample("a", 2, 0),
            sample("b", 1, 0),
            sample_blocked("d", 1, Block::Diverged),
        ]
    }

    fn confirming() -> App {
        confirming_with(&three())
    }

    /// The labels of the repos that a run is started for. Empty without one.
    pub(in crate::tui) fn names(effects: &[Effect]) -> Vec<&str> {
        match effects {
            [] => vec![],
            [Effect::Run(jobs)] => jobs.iter().map(|job| job.repo().label.as_str()).collect(),
            other => panic!("{other:?}"),
        }
    }

    /// A job is over, and its repo now has this many commits to push.
    pub(in crate::tui) fn finish_with(
        app: &mut App,
        label: &str,
        outcome: Outcome,
        left: usize,
        output: &[&str],
    ) {
        let after = sample(label, left, 0);
        let report = Report {
            repo: after.repo.clone(),
            outcome,
            output: output.iter().map(|line| Clean::new(line)).collect(),
            after: Some(after),
        };
        assert_eq!(app.update(Msg::Batch(BatchEvent::Finished(report))), []);
    }

    fn finish(app: &mut App, label: &str, outcome: Outcome, left: usize) {
        finish_with(app, label, outcome, left, &[]);
    }

    fn row<'a>(app: &'a App, label: &str) -> &'a Row {
        let mut rows = app.rows.iter();
        rows.find(|row| row.status.repo.label.as_str() == label)
            .unwrap()
    }

    fn state(app: &App, label: &str) -> String {
        row(app, label).state().to_string()
    }

    fn output_text(app: &App) -> Vec<String> {
        app.output_lines()
            .map(|line| line.as_str().to_owned())
            .collect()
    }

    /// Everything that a dead key must not change.
    fn held(app: &App) -> impl PartialEq + std::fmt::Debug + use<> {
        let rows = app.rows.iter();
        let rows: Vec<_> = rows.map(|row| (row.selected, row.state())).collect();
        let views = (app.screen, app.help, app.output_open, app.output_scroll);
        let overlay = std::mem::discriminant(&app.overlay);
        (app.cursor, app.commit_cursor, rows, views, overlay)
    }

    fn is_open(app: &App) -> bool {
        !matches!(app.overlay, Overlay::None)
    }

    #[test]
    fn only_y_confirms_and_only_once_armed() {
        for key in [
            "Enter", "Y", "n", "p", "P", "Space", "a", "r", "o", "Tab", "?", "Down",
        ] {
            let mut a = confirming();
            let before = held(&a);
            assert!(press(&mut a, key).is_empty(), "{key}");
            assert!(matches!(a.overlay, Overlay::Confirm { .. }), "{key}");
            assert_eq!(held(&a), before, "{key}");
        }
        let mut a = confirming();
        assert_eq!(names(&press(&mut a, "y")), ["a", "b"]);
        assert!(!is_open(&a) && a.running());
        // The answer counts once.
        assert_eq!(press(&mut a, "y"), []);
        for key in ["Esc", "q"] {
            let mut a = confirming();
            assert!(press(&mut a, key).is_empty());
            assert!(!is_open(&a) && !a.running(), "{key}");
            assert_eq!(selected(&a), ["a", "b", "d"]);
        }
        assert_eq!(press(&mut confirming(), "^C"), [Effect::Interrupt]);
    }

    #[test]
    fn before_it_is_armed_only_leaving_works() {
        let mut a = unarmed_with(&three());
        let before = held(&a);
        for key in ["y", "Y", "Enter", "q", "n", "G", "Down", "Space", "y"] {
            assert!(press(&mut a, key).is_empty(), "{key}");
            assert!(a.needs_arming(), "{key}");
            assert_eq!(held(&a), before, "{key}");
        }
        assert!(matches!(a.overlay, Overlay::Confirm { scroll: 0, .. }));
        a.arm();
        assert!(!a.needs_arming());
        assert_eq!(names(&press(&mut a, "y")), ["a", "b"]);
        let mut a = unarmed_with(&three());
        assert!(press(&mut a, "Esc").is_empty() && !is_open(&a) && !a.needs_arming());
        a.arm(); // changes nothing without a dialog
        assert_eq!(press(&mut a, "y"), []);
        assert_eq!(
            press(&mut unarmed_with(&three()), "^C"),
            [Effect::Interrupt]
        );
    }

    #[test]
    fn nothing_that_arrives_changes_an_open_confirmation() {
        let mut a = confirming();
        let Overlay::Confirm { plan, .. } = &a.overlay else {
            panic!()
        };
        let drawn = (plan.question(), plan.notes(), plan.body());
        let expected = PushPlan::new(&three(), None).confirm();
        fetched(&mut a, sample("a", 9, 0));
        a.update(Msg::LoadFailed(Clean::new("bad config")));
        a.update(Msg::Loaded(vec![sample("a", 7, 0)], Empty::default()));
        for ticket in 0..5 {
            let plan = PushPlan::new(&[sample("x", 4, 0)], None);
            a.update(Msg::Planned { ticket, plan });
        }
        let Overlay::Confirm { plan, armed, .. } = &a.overlay else {
            panic!()
        };
        assert_eq!((plan.question(), plan.notes(), plan.body()), drawn);
        assert!(*armed);
        let jobs = expected.into_iter().map(Job::Push).collect();
        assert_eq!(press(&mut a, "y"), [Effect::Run(jobs)]);
    }

    #[test]
    fn preparing_waits_for_the_fetch_and_can_be_cancelled() {
        for cancel in ["^C", "Esc"] {
            let mut a = App::new();
            let both = vec![sample("a", 2, 0), sample("b", 1, 0)];
            a.update(Msg::Loaded(both, Empty::default())); // both still fetching
            assert!(press(&mut a, "P").is_empty());
            fetched(&mut a, sample("b", 1, 0));
            assert!(matches!(a.overlay, Overlay::Preparing { .. }));
            let line = "Waiting for the fetch to end. Esc cancels the push.";
            assert_eq!(a.status_line(), line);
            let effects = a.update(Msg::Fetched(Box::new(sample("a", 2, 0))));
            let [
                Effect::Prepare {
                    ticket,
                    repos,
                    shown,
                },
            ] = &effects[..]
            else {
                panic!("{effects:?}")
            };
            // The highlighted repo only.
            assert_eq!((repos.len(), shown[&repos[0].path].len()), (1, 2));
            // Asked once, whatever else arrives.
            fetched(&mut a, sample("b", 1, 0));
            assert_eq!(
                a.status_line(),
                "Reading what there is to push. Esc cancels."
            );
            let before = held(&a);
            for key in [
                "y", "q", "Space", "a", "p", "P", "r", "o", "?", "Enter", "Tab", "Down", "G",
            ] {
                assert!(press(&mut a, key).is_empty(), "{key}");
                assert_eq!(held(&a), before, "{key}");
            }
            assert!(press(&mut a, cancel).is_empty()); // cancels, does not quit
            assert!(!is_open(&a) && !a.running());
            let late = |ticket| {
                let plan = PushPlan::new(&[sample("a", 2, 0)], None);
                Msg::Planned { ticket, plan }
            };
            let late_error = |ticket| Msg::PlanFailed {
                ticket,
                why: Clean::new("bad config"),
            };
            a.update(late(*ticket));
            a.update(late_error(*ticket));
            assert!(!is_open(&a)); // a late answer is dropped
            assert_ne!(a.status_line(), "bad config");
            // Also when the next push is being prepared.
            assert_eq!(press(&mut a, "P").len(), 1);
            a.update(late(*ticket));
            a.update(late_error(*ticket));
            assert!(matches!(a.overlay, Overlay::Preparing { .. }));
            a.update(late_error(*ticket + 1));
            assert!(!is_open(&a) && !a.running());
            assert_eq!(a.status_line(), "bad config");
        }
    }

    #[test]
    fn a_push_during_a_refresh_waits_for_all_of_it() {
        let two = [sample("a", 2, 0), sample("b", 1, 0)];
        let mut a = app(&two);
        press(&mut a, "r");
        assert_eq!(press(&mut a, "P"), []);
        assert_eq!(a.update(Msg::Loaded(two.to_vec(), Empty::default())), []);
        let effects = a.update(Msg::Fetched(Box::new(two[0].clone())));
        assert!(matches!(effects[..], [Effect::Prepare { .. }]));
        // The config could not be read, so the table stays and so does the push.
        let mut a = app(&two);
        press(&mut a, "r P");
        let effects = a.update(Msg::LoadFailed(Clean::new("bad config")));
        assert!(matches!(effects[..], [Effect::Prepare { .. }]));
        // The repo is gone by then.
        for (key, line) in [
            ("P", "Nothing to push: no longer in the list."),
            ("p", "Nothing to pull: no longer in the list."),
        ] {
            let mut a = app(&two);
            press(&mut a, "r");
            press(&mut a, key);
            let left = vec![two[1].clone()];
            assert_eq!(a.update(Msg::Loaded(left, Empty::default())), []);
            assert!(!is_open(&a) && !a.running());
            assert_eq!(a.status_line(), line);
        }
    }

    #[test]
    fn a_plan_with_nothing_to_push_says_so() {
        let diverged = sample_blocked("d", 1, Block::Diverged);
        let gone = sample_blocked("a", 0, Block::ReadFailed(vec![]));
        for (table, read, line) in [
            (sample("a", 0, 0), None, "Nothing to push."),
            (diverged, None, "Nothing to push. Skipping d: diverged."),
            // It vanished between the key and the read.
            (
                sample("a", 1, 0),
                Some(gone),
                "Nothing to push. Skipping a: read failed.",
            ),
        ] {
            let mut a = app(std::slice::from_ref(&table));
            let effects = press(&mut a, "P");
            let [Effect::Prepare { ticket, .. }] = effects[..] else {
                panic!()
            };
            let plan = PushPlan::new(&[read.unwrap_or(table)], None);
            assert_eq!(a.update(Msg::Planned { ticket, plan }), []);
            assert!(!is_open(&a) && !a.running());
            assert_eq!(a.status_line(), line);
        }
        assert_eq!(press(&mut app(&[]), "P p"), []);
        // A failed fetch does not keep commits from being pushed.
        let mut late = fetch_failed("late");
        late.unpushed = sample("late", 2, 0).unpushed;
        let mut a = confirming_with(&[late]);
        assert_eq!(names(&press(&mut a, "y")), ["late"]);
    }

    #[test]
    fn the_question_names_the_repos_that_could_not_be_fetched() {
        let failed = |mut status: RepoStatus, output: &[&str]| {
            status.fetch_failed = Some(output.iter().map(|line| Clean::new(line)).collect());
            status
        };
        let rows = [
            failed(sample("a", 3, 0), &["", "fatal: no route", "more"]),
            sample("b", 2, 0),
            failed(sample("c", 1, 0), &[]),
            // Neither of these is pushed.
            failed(
                sample_blocked("d", 1, Block::Diverged),
                &["fatal: no route"],
            ),
            failed(sample("e", 0, 0), &["fatal: no route"]),
        ];
        let mut a = app(&rows);
        let effects = press(&mut a, "a P");
        // Reading again contacts no remote, so it knows of no failure.
        let read = rows.map(|status| RepoStatus {
            fetch_failed: None,
            ..status
        });
        planned(&mut a, &effects, &read);
        let Overlay::Confirm { plan, .. } = &a.overlay else {
            panic!()
        };
        assert_eq!(
            plan.notes(),
            [
                "Could not fetch a, so this list may be out of date: fatal: no route",
                "Could not fetch c, so this list may be out of date",
                "Skipping d: diverged",
            ]
        );
        // Good fetches since then are not held against the next push.
        press(&mut a, "Esc r");
        load(&mut a, &read);
        let effects = press(&mut a, "P");
        planned(&mut a, &effects, &read);
        let Overlay::Confirm { plan, .. } = &a.overlay else {
            panic!()
        };
        assert_eq!(plan.notes(), ["Skipping d: diverged"]);
    }

    #[test]
    fn commits_that_arrive_after_the_key_are_marked() {
        let newer = sample("a", 3, 0);
        let mut drawn = newer.clone();
        drawn.unpushed.remove(0);
        let mut a = App::new();
        a.update(Msg::Loaded(vec![drawn], Empty::default()));
        press(&mut a, "P"); // waits for the fetch, which finds one more
        let effects = a.update(Msg::Fetched(Box::new(newer.clone())));
        planned(&mut a, &effects, &[newer]);
        let Overlay::Confirm { plan, .. } = &a.overlay else {
            panic!()
        };
        assert_eq!(plan.notes(), ["1 new commit since the table was drawn"]);
    }

    #[test]
    fn a_pull_waits_for_the_opening_fetch() {
        let start = || {
            let mut a = App::new();
            let both = vec![sample("a", 0, 1), sample("b", 0, 1)];
            a.update(Msg::Loaded(both, Empty::default()));
            assert!(press(&mut a, "p").is_empty());
            assert!(a.running() && state(&a, "a") == "waiting" && state(&a, "b").is_empty());
            assert_eq!(
                a.status_line(),
                "Waiting for the fetch to end. Ctrl+C cancels the pull."
            );
            a
        };
        let mut a = start();
        assert_eq!(press(&mut a, "q Esc Space r"), []);
        assert_eq!(
            names(&a.update(Msg::Fetched(Box::new(sample("a", 0, 1))))),
            ["a"]
        );
        assert_eq!(selected(&a), ["a"]);
        // The other repo's fetch does not start it again.
        fetched(&mut a, sample("b", 0, 1));
        let mut a = start();
        assert_eq!(press(&mut a, "^C"), []);
        assert!(!a.running() && state(&a, "a").is_empty() && selected(&a).is_empty());
        assert_eq!(a.status_line(), "Nothing was pulled.");
        fetched(&mut a, sample("a", 0, 1));
        assert_eq!(press(&mut a, "^C"), [Effect::Interrupt]);
    }

    #[test]
    fn a_pull_leaves_blocked_repos_out() {
        let blocked = sample_blocked("d", 1, Block::Diverged);
        let own = sample_blocked("m", 1, Block::PullOnly);
        let mut a = app(&[sample("a", 0, 2), blocked.clone(), own]);
        assert_eq!(names(&press(&mut a, "a p")), ["a", "m"]);
        assert_eq!(selected(&a), ["a", "m"]);
        assert_eq!(state(&a, "d"), "diverged");
        assert_eq!(
            output_text(&a),
            ["Skipping d: diverged", "a: waiting", "m: waiting"]
        );
        let mut a = app(&[blocked]);
        assert_eq!(press(&mut a, "p"), []);
        assert!(!a.running() && !a.output_open);
        assert_eq!(a.status_line(), "Nothing to pull. Skipping d: diverged.");
    }

    #[test]
    fn live_keys_during_a_run() {
        let mut a = confirming();
        press(&mut a, "y");
        assert_eq!(selected(&a), ["a", "b"]);
        let before = held(&a);
        for key in ["Space", "a", "p", "P", "r", "y", "q"] {
            assert!(press(&mut a, key).is_empty(), "{key}");
            assert_eq!(held(&a), before, "{key}");
        }
        assert_eq!(a.status_line(), "Ctrl+C stops the run.");
        press(&mut a, "Down Enter");
        assert_eq!((a.screen, a.cursor), (Screen::Commits, 1));
        assert!(opened(press(&mut a, "o")).ends_with("example/b"));
        press(&mut a, "q");
        assert_eq!(a.screen, Screen::Repos);
        press(&mut a, "Tab");
        assert_eq!(a.screen, Screen::Commits);
        press(&mut a, "?");
        // Each Esc closes one thing: help, the pane, the output, then nothing.
        for open in [
            (false, Screen::Commits, true),
            (false, Screen::Repos, true),
            (false, Screen::Repos, false),
            (false, Screen::Repos, false),
        ] {
            assert!(press(&mut a, "Esc").is_empty() && a.running());
            assert_eq!((a.help, a.screen, a.output_open), open);
            assert_eq!(selected(&a), ["a", "b"]);
        }
        assert!(matches!(press(&mut a, "^C")[..], [Effect::StopRun]));
        assert!(matches!(press(&mut a, "? ^C")[..], [Effect::StopRun]));
        // What came of it is shown again, even if the output was closed.
        press(&mut a, "Esc");
        a.update(Msg::BatchDone);
        assert!(a.output_open && !a.running());
    }

    #[test]
    fn the_line_during_a_run() {
        let mut a = confirming();
        press(&mut a, "y");
        assert_eq!(a.status_line(), "Pushing 2 repos.");
        assert_eq!(
            (state(&a, "a"), state(&a, "b")),
            ("waiting".into(), "waiting".into())
        );
        a.update(Msg::Batch(BatchEvent::Started("/r/a".into())));
        assert_eq!(a.status_line(), "Pushing 1 of 2: a.");
        assert_eq!(
            (state(&a, "a"), state(&a, "b")),
            ("pushing".into(), "waiting".into())
        );
        press(&mut a, "^C");
        assert_eq!(
            a.status_line(),
            "Stopping once a is done. Ctrl+C again stops git now."
        );
        press(&mut a, "^C");
        assert_eq!(a.status_line(), "Stopping git.");
        finish(&mut a, "a", Outcome::Unknown, 2);
        finish(&mut a, "b", Outcome::NotStarted, 1);
        a.update(Msg::BatchDone);
        assert_eq!(
            a.status_line(),
            "1 unknown, 1 not started. The 2 unfinished repos are still selected: P tries again."
        );
        let mut a = app(&[sample("a", 0, 1)]);
        press(&mut a, "p");
        a.update(Msg::Batch(BatchEvent::Started("/r/a".into())));
        assert_eq!(
            (a.status_line(), state(&a, "a")),
            ("Pulling 1 of 1: a.".into(), "pulling".into())
        );
    }

    #[test]
    fn after_a_run_only_unfinished_repos_stay_selected() {
        for (outcome, stays) in [
            (Outcome::PushFailed, true),
            (Outcome::Changed, true),
            (Outcome::NotStarted, true),
            (Outcome::Unknown, true),
            (Outcome::Pushed(1), false),
            (Outcome::AlreadyPushed, false),
        ] {
            let mut a = confirming();
            press(&mut a, "y");
            finish(&mut a, "a", Outcome::Pushed(2), 1); // one commit left behind
            finish(&mut a, "b", outcome, 1);
            a.update(Msg::BatchDone);
            let left = if stays { vec!["b"] } else { vec![] };
            assert_eq!(selected(&a), left, "{outcome:?}");
            assert_eq!(state(&a, "a"), "pushed 2");
            assert_eq!(state(&a, "b"), outcome.word());
            assert_eq!(row(&a, "a").status.unpushed.len(), 1);
            assert_eq!(order(&a)[0], "a"); // rows did not move
            assert!(a.output_open);
            press(&mut a, "Esc");
            assert!(!a.output_open && state(&a, "a").is_empty());
            assert_eq!(selected(&a), left); // the next Esc clears it, or quits
            assert_eq!(press(&mut a, "Esc").is_empty(), stays);
            assert!(selected(&a).is_empty());
        }
    }

    #[test]
    fn a_refresh_after_a_run_keeps_the_output_and_what_is_left() {
        let mut a = confirming();
        press(&mut a, "y");
        finish(&mut a, "a", Outcome::Changed, 2);
        finish(&mut a, "b", Outcome::PushFailed, 1);
        a.update(Msg::BatchDone);
        assert_eq!(press(&mut a, "r"), [Effect::Refresh]);
        assert!(a.output_open && state(&a, "a").is_empty() && state(&a, "b").is_empty());
        load(&mut a, &[sample("a", 2, 0), sample("c", 1, 0)]); // b vanished
        assert_eq!(selected(&a), ["a"]);
        assert!(a.output_open);
        press(&mut a, "Esc");
        assert!(!a.output_open);
    }

    #[test]
    fn the_line_after_a_run() {
        let mut a = confirming();
        press(&mut a, "y");
        finish(&mut a, "a", Outcome::Pushed(2), 0);
        finish(&mut a, "b", Outcome::PushFailed, 1);
        a.update(Msg::BatchDone);
        let line = "1 pushed, 1 failed. The failed repo is still selected: P tries again.";
        assert_eq!(a.status_line(), line);
        press(&mut a, "Down Up Enter Esc");
        assert_eq!(a.status_line(), line);

        // The same key retries only the failed one, and a push asks again.
        let effects = press(&mut a, "P");
        let [Effect::Prepare { repos, .. }] = &effects[..] else {
            panic!("{effects:?}")
        };
        let labels: Vec<_> = repos.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["b"]);
        planned(&mut a, &effects, &[sample("b", 1, 0)]);
        assert!(press(&mut a, "y").is_empty() && a.needs_arming());
        a.arm();
        assert_eq!(names(&press(&mut a, "y")), ["b"]);
        assert_eq!(output_text(&a), ["b: waiting"]);
        finish(&mut a, "b", Outcome::Pushed(1), 0);
        a.update(Msg::BatchDone);
        assert_eq!(a.status_line(), "1 pushed.");
        press(&mut a, "Space");
        assert!(
            a.status_line().starts_with("1 selected"),
            "{}",
            a.status_line()
        );
    }

    #[test]
    fn a_failed_pull_is_retried_alone() {
        let mut a = app(&[sample("a", 0, 2), sample("b", 0, 1)]);
        assert_eq!(names(&press(&mut a, "a p")), ["a", "b"]);
        finish(&mut a, "a", Outcome::Pulled(2), 0);
        finish(&mut a, "b", Outcome::PullFailed, 1);
        a.update(Msg::BatchDone);
        assert_eq!(
            a.status_line(),
            "1 pulled, 1 failed. The failed repo is still selected: p tries again."
        );
        assert_eq!(names(&press(&mut a, "p")), ["b"]);
    }

    #[test]
    fn a_run_only_forgets_a_failed_fetch_that_was_made_good() {
        // The read after a job does not fetch, so it knows of no failed fetch.
        for (key, outcome, failed) in [
            ("P", Outcome::Pushed(1), false),
            ("P", Outcome::PushFailed, true),
            ("P", Outcome::Changed, true),
            ("p", Outcome::UpToDate, false),
            ("p", Outcome::PullFailed, false),
            ("p", Outcome::FetchFailed, true),
        ] {
            let mut status = fetch_failed("a");
            status.unpushed = sample("a", 1, 0).unpushed;
            let mut a = app(std::slice::from_ref(&status));
            let effects = press(&mut a, key);
            if key == "P" {
                planned(&mut a, &effects, &[status]);
                a.arm();
                press(&mut a, "y");
            }
            finish(&mut a, "a", outcome, 1);
            a.update(Msg::BatchDone);
            press(&mut a, "Esc");
            let state = state(&a, "a");
            assert_eq!(state == "fetch failed", failed, "{outcome:?}: {state}");
        }
        // A pull whose own fetch failed is news, and git's words are kept.
        let mut a = app(&[sample("a", 0, 1)]);
        press(&mut a, "p");
        finish_with(&mut a, "a", Outcome::FetchFailed, 0, &["no route"]);
        assert_eq!(
            row(&a, "a").status.fetch_failed,
            Some(vec![Clean::new("no route")])
        );
    }

    #[test]
    fn a_window_too_small_takes_only_two_keys() {
        let (small, normal) = ((79, 24), (80, 24));
        let dead = "y Y Enter Esc Space a p P r o ? Tab j G";
        let mut a = confirming();
        a.set_window(small.0, small.1);
        let before = held(&a);
        assert_eq!(press(&mut a, dead), []);
        assert_eq!(held(&a), before);
        assert!(!a.needs_arming()); // there is nothing on the screen to arm
        a.set_window(normal.0, normal.1);
        assert!(a.needs_arming());
        assert_eq!(press(&mut a, "y"), []);
        a.arm();
        assert_eq!(names(&press(&mut a, "y")), ["a", "b"]);
        // A run goes on, and only Ctrl+C stops it.
        a.set_window(80, 23);
        let before = held(&a);
        assert_eq!(press(&mut a, dead), []);
        assert_eq!(press(&mut a, "q"), []);
        assert_eq!(held(&a), before);
        assert_eq!(press(&mut a, "^C"), [Effect::StopRun]);
        // Without one, `q` leaves from anywhere, because no level is in view.
        let mut waiting = app(&three());
        press(&mut waiting, "P");
        let mut commits = app(&three());
        press(&mut commits, "Enter ?");
        for mut a in [confirming(), unarmed_with(&three()), waiting, commits] {
            a.set_window(small.0, small.1);
            assert_eq!(press(&mut a, "q"), [Effect::Quit]);
        }
        // An answer that comes while nothing can be shown waits for the window.
        let mut a = app(&three());
        a.set_window(small.0, small.1);
        a.set_window(normal.0, normal.1);
        let effects = press(&mut a, "P");
        a.set_window(small.0, small.1);
        planned(&mut a, &effects, &three());
        assert!(!a.needs_arming());
        a.arm();
        a.set_window(normal.0, normal.1);
        assert!(a.needs_arming());
    }

    #[test]
    fn the_output_scrolls_and_stays_in_range() {
        let mut a = confirming();
        a.set_window(80, 24);
        press(&mut a, "y");
        let lines: Vec<_> = (0..100).map(|n| format!("line {n}")).collect();
        let lines: Vec<_> = lines.iter().map(String::as_str).collect();
        finish_with(&mut a, "a", Outcome::Pushed(2), 0, &lines);
        press(&mut a, "Down PgDn"); // the table has the focus
        assert_eq!(a.output_scroll, 0);
        // 102 rows, with both headings, and 19 fit.
        for (keys, top) in [
            ("Enter j", 1),
            ("PgDn", 20),
            ("G", 83),
            ("j", 83),
            ("k", 82),
            ("g PgUp", 0),
            ("G", 83),
        ] {
            press(&mut a, keys);
            assert_eq!(a.output_scroll, top, "{keys}");
        }
        a.set_window(80, 124);
        assert_eq!(a.output_scroll, 0);
    }

    #[test]
    fn a_rejected_push_names_the_key_that_refreshes() {
        let mut a = confirming();
        press(&mut a, "y");
        let moved_on = "The remote has commits that are not here. Refresh to see them.";
        finish_with(&mut a, "a", Outcome::PushFailed, 2, &["no", moved_on]);
        let lines = output_text(&a).join(" ");
        assert!(lines.contains("Press r to see them."), "{lines}");
        assert!(!lines.contains("Refresh to see"), "{lines}");
    }

    /// The time is now this many seconds. Returns every effect.
    fn tick(app: &mut App, seconds: u64) -> Vec<Effect> {
        app.update(Msg::Tick(Duration::from_secs(seconds)))
    }

    /// A whole pass that begins at this second and finds these repos.
    fn pass(app: &mut App, at: u64, statuses: &[RepoStatus]) {
        assert_eq!(app.update(Msg::Recheck), []);
        assert!(matches!(tick(app, at)[..], [Effect::Recheck(_)]), "{at}");
        let repos = statuses.iter().map(|status| status.repo.clone());
        app.update(Msg::Found(repos.collect(), Empty::default()));
        for status in statuses {
            app.update(Msg::Reread(Box::new(status.clone())));
        }
        assert_eq!(app.update(Msg::PassDone { config_error: None }), []);
    }

    /// `app` after a first pass at 0 seconds.
    fn watching(statuses: &[RepoStatus]) -> App {
        let mut app = app(statuses);
        pass(&mut app, 0, statuses);
        app
    }

    #[test]
    fn one_pass_at_a_time_and_one_after_a_long_gap() {
        let mut a = watching(&[sample("a", 1, 0)]);
        assert_eq!(tick(&mut a, 9), []);
        assert!(matches!(tick(&mut a, 10)[..], [Effect::Recheck(_)]));
        assert_eq!(tick(&mut a, 60), []); // still running, and nothing piles up
        a.update(Msg::Recheck); // anyone may ask; it waits its turn
        a.update(Msg::PassDone { config_error: None });
        assert!(matches!(tick(&mut a, 60)[..], [Effect::Recheck(_)]));
        // A slow pass, nobody asking, and then eight hours asleep: ten seconds of rest after each.
        for end in [65, 8 * 3600] {
            for second in end - 3..=end {
                assert_eq!(tick(&mut a, second), [])
            }
            a.update(Msg::PassDone { config_error: None });
            for second in end..end + 10 {
                assert_eq!(tick(&mut a, second), [], "{second}")
            }
            let next = if end == 65 { 8 * 3600 - 5 } else { end + 10 };
            assert!(matches!(tick(&mut a, next)[..], [Effect::Recheck(_)]));
        }
    }

    #[test]
    fn pauses_for_a_push_and_a_run_then_catches_up_once() {
        let mut a = watching(&[sample("a", 1, 1), sample("b", 0, 1)]);
        let Some(Effect::Prepare { ticket, .. }) = press(&mut a, "P").pop() else {
            panic!()
        };
        assert_eq!(tick(&mut a, 1000), []);
        a.update(Msg::Planned {
            ticket,
            plan: PushPlan::new(&[sample("a", 1, 0)], None),
        });
        a.arm();
        assert_eq!(tick(&mut a, 2000), []);
        press(&mut a, "y");
        assert_eq!(tick(&mut a, 3000), []);
        finish(&mut a, "a", Outcome::Pushed(1), 0);
        a.update(Msg::BatchDone);
        assert!(matches!(tick(&mut a, 3001)[..], [Effect::Recheck(_)]));
        assert_eq!(tick(&mut a, 3002), []);
    }

    #[test]
    fn an_overtaken_pass_is_thrown_away_and_made_up_for_once() {
        let late = |a: &mut App| {
            // changes nothing, and no other pass overlaps it
            a.update(Msg::Found(vec![], Empty::default()));
            a.update(Msg::Reread(Box::new(sample("a", 9, 0))));
            assert_eq!(tick(a, 12), []);
            (
                a.rows.len(),
                a.rows
                    .iter()
                    .find(|r| r.status.repo.label.as_str() == "a")
                    .unwrap()
                    .status
                    .unpushed
                    .len(),
            )
        };
        let new = sample("a", 3, 1); // what the fetch, `r` or the run found
        for how in ["cancel", "push", "pull", "r", "fetch"] {
            let mut a = watching(&[sample("a", 2, 1), sample("b", 0, 0)]);
            assert!(matches!(tick(&mut a, 10)[..], [Effect::Recheck(_)]));
            match how {
                "cancel" => {
                    press(&mut a, "P");
                    assert_eq!(late(&mut a), (2, 2));
                    press(&mut a, "Esc");
                }
                "push" => {
                    let Some(Effect::Prepare { ticket, .. }) = press(&mut a, "P").pop() else {
                        panic!()
                    };
                    a.update(Msg::Planned {
                        ticket,
                        plan: PushPlan::new(&[sample("a", 2, 0)], None),
                    });
                    assert_eq!(late(&mut a), (2, 2));
                    assert!(
                        matches!(&a.overlay, Overlay::Confirm { plan, .. } if plan.question() == "Push 2 commits from 1 repo?")
                    );
                    a.arm();
                    assert_eq!(names(&press(&mut a, "y")), ["a"]);
                    assert_eq!(late(&mut a), (2, 2));
                    finish(&mut a, "a", Outcome::Pushed(2), 3);
                    assert_eq!(
                        (late(&mut a), state(&a, "a").as_str()),
                        ((2, 3), "pushed 2")
                    );
                    a.update(Msg::BatchDone);
                }
                "pull" => {
                    press(&mut a, "p");
                    finish(&mut a, "a", Outcome::Pulled(1), 3);
                    a.update(Msg::BatchDone);
                }
                "r" => {
                    press(&mut a, "r");
                    assert_eq!(late(&mut a), (2, 2));
                    a.update(Msg::Loaded(
                        vec![new.clone(), sample("b", 0, 0)],
                        Empty::default(),
                    ));
                }
                _ => {
                    a.update(Msg::Fetched(Box::new(new.clone())));
                }
            }
            assert_eq!(
                late(&mut a),
                (2, if how == "cancel" { 2 } else { 3 }),
                "{how}"
            );
            a.update(Msg::PassDone { config_error: None });
            assert!(
                matches!(tick(&mut a, 13)[..], [Effect::Recheck(_)]),
                "{how}"
            ); // before the usual ten seconds
            a.update(Msg::PassDone { config_error: None });
            assert_eq!(tick(&mut a, 22), [], "{how}");
        }
    }

    #[test]
    fn the_table_re_sorts_only_when_left_alone() {
        let mut a = watching(&[sample("a", 2, 0), sample("b", 1, 0)]);
        pass(
            &mut a,
            40,
            &[sample("a", 2, 0), sample("b", 9, 0), sample("new", 5, 0)],
        );
        assert_eq!(order(&a), ["a", "b", "new"]); // counts change in place, new repos go last
        press(&mut a, "Down Space");
        pass(
            &mut a,
            500,
            &[sample("a", 2, 0), sample("b", 8, 3), sample("new", 5, 0)],
        );
        assert_eq!(
            (order(&a), label(&a), selected(&a)),
            (vec!["a", "b", "new"], "b", vec!["b"])
        );
        press(&mut a, "Space");
        tick(&mut a, 529);
        assert_eq!(order(&a), ["a", "b", "new"]);
        tick(&mut a, 530);
        assert_eq!((order(&a), label(&a)), (vec!["b", "new", "a"], "b"));
    }

    #[test]
    fn an_open_commit_list_does_not_move() {
        let newer = sample("a", 20, 0);
        let mut older = newer.clone();
        older.unpushed.drain(..2);
        let mut a = watching(&[older.clone(), sample("b", 0, 0)]);
        press(&mut a, "Enter PgDn PgDn Up Up");
        let (id, line) = (
            a.commits()[a.commit_cursor].id.clone(),
            a.commit_cursor - a.commit_top,
        );
        pass(&mut a, 40, &[newer.clone(), sample("b", 0, 0)]);
        assert_eq!(
            (
                &a.commits()[a.commit_cursor].id,
                a.commit_cursor - a.commit_top
            ),
            (&id, line)
        );
        let mut amended = newer.clone();
        amended.unpushed.truncate(3); // the highlighted commit is gone
        pass(&mut a, 60, &[amended, sample("b", 0, 0)]);
        assert_eq!(
            (a.screen, a.commit_cursor, a.commit_top),
            (Screen::Commits, 2, 0)
        );
        let mut bare = sample("a", 0, 0);
        bare.recent.clear(); // nothing left to list
        pass(&mut a, 70, &[bare, sample("b", 0, 0)]);
        assert_eq!(
            (a.screen, a.commit_cursor, a.commit_top),
            (Screen::Commits, 0, 0)
        );
        pass(&mut a, 80, &[sample("b", 0, 0)]);
        assert_eq!(
            (a.screen, label(&a), a.status_line().as_str()),
            (Screen::Repos, "b", "a is no longer in the list.")
        );

        // With the table in front, the list starts at the newest commit.
        let mut a = watching(&[older]);
        pass(&mut a, 40, std::slice::from_ref(&newer));
        assert_eq!(a.commits()[a.commit_cursor].id, newer.unpushed[0].id);
    }

    /// The highlighted commit and the line it is on, counted from the first one
    /// shown.
    fn highlight(app: &App) -> (CommitId, usize) {
        let id = app.commits()[app.commit_cursor].id.clone();
        (id, app.commit_cursor - app.commit_top)
    }

    #[test]
    fn a_refresh_or_a_run_does_not_move_an_open_commit_list_either() {
        const DOWN: &str = "Enter PgDn PgDn Up Up";
        let all = sample("a", 20, 0);
        let mut before = all.clone();
        before.unpushed.drain(..2);
        // Two commits more above the highlighted one, and one less.
        let mut moved = all.clone();
        moved.unpushed.remove(4);
        let by_refresh = |now: &RepoStatus, open: &str| {
            let mut a = app(&[before.clone(), sample("b", 1, 0)]);
            press(&mut a, &format!("{DOWN}{open}"));
            let was = (highlight(&a), a.commit_cursor);
            assert_eq!(press(&mut a, "r"), [Effect::Refresh]);
            // The other repo now comes first.
            let statuses = vec![now.clone(), sample("b", 30, 0)];
            a.update(Msg::Loaded(statuses, Empty::default()));
            assert_eq!((label(&a), a.cursor), ("a", 1));
            (a, was)
        };
        let by_run = |now: &RepoStatus, open: &str| {
            let mut a = confirming_with(&[before.clone(), sample("b", 1, 0)]);
            press(&mut a, &format!("y Esc {DOWN}{open}"));
            let was = (highlight(&a), a.commit_cursor);
            let report = Report {
                repo: now.repo.clone(),
                outcome: Outcome::PushFailed,
                output: Vec::new(),
                after: Some(now.clone()),
            };
            a.update(Msg::Batch(BatchEvent::Finished(report)));
            (a, was)
        };
        type Replaced<'a> = &'a dyn Fn(&RepoStatus, &str) -> (App, ((CommitId, usize), usize));
        for replaced in [&by_refresh as Replaced, &by_run] {
            for (open, screen) in [("", Screen::Commits), (" Enter", Screen::Commit)] {
                let (mut a, (was, cursor)) = replaced(&moved, open);
                assert_eq!(a.screen, screen);
                if screen == Screen::Commit {
                    assert_eq!(a.open_commit.as_ref().unwrap().1, was.0);
                    press(&mut a, "Esc");
                }
                assert_eq!((a.screen, highlight(&a)), (Screen::Commits, was.clone()));
                assert_eq!(a.commit_cursor, cursor + 1);
                // Without the highlighted commit, the place stays the same.
                let mut gone = before.clone();
                gone.unpushed.retain(|commit| commit.id != was.0);
                let (mut a, _) = replaced(&gone, open);
                if screen == Screen::Commit {
                    press(&mut a, "Esc");
                }
                assert_eq!((a.commit_cursor, highlight(&a).1), (cursor, was.1));
                // Or the last one is highlighted, if the list is shorter now.
                gone.unpushed.truncate(3);
                let (a, _) = replaced(&gone, open);
                assert_eq!((a.commit_cursor, a.commit_top), (2, 0));
            }
        }

        // With the table in front, the list starts at the newest commit.
        let mut a = app(&[before.clone()]);
        press(&mut a, &format!("{DOWN} Esc r"));
        a.update(Msg::Loaded(vec![all.clone()], Empty::default()));
        assert_eq!((a.commit_cursor, a.commit_top), (0, 0));
    }

    #[test]
    fn the_output_of_a_run_survives_a_pass() {
        let mut a = watching(&[sample("a", 0, 2), sample("b", 0, 0)]);
        press(&mut a, "p");
        let lines: Vec<_> = (0..40).map(|n| Clean::new(&format!("line {n}"))).collect();
        let after = Some(sample("a", 0, 0));
        a.update(Msg::Batch(BatchEvent::Finished(Report {
            repo: sample("a", 0, 0).repo,
            outcome: Outcome::Pulled(2),
            output: lines.clone(),
            after,
        })));
        a.update(Msg::BatchDone);
        a.output_scroll = 4;
        pass(&mut a, 40, &[sample("a", 1, 0), sample("b", 1, 0)]);
        assert_eq!(
            (
                a.output_open,
                a.output_scroll,
                &a.output[0].output,
                state(&a, "a").as_str()
            ),
            (true, 4, &lines, "pulled 2")
        );
    }

    #[test]
    fn nothing_automatic_fetches_pulls_or_pushes() {
        let mut late = sample("c", 0, 2);
        late.fetch_failed = Some(vec![]);
        let all = [sample("a", 3, 0), sample("b", 0, 2), late];
        let mut idle = watching(&all);
        press(&mut idle, "a"); // everything selected
        let mut after_a_run = watching(&all);
        press(&mut after_a_run, "a p");
        finish(&mut after_a_run, "b", Outcome::PullFailed, 1);
        after_a_run.update(Msg::BatchDone);
        for mut a in [idle, after_a_run] {
            for second in 10..90_000 {
                let mut effects = tick(&mut a, second);
                if second % 7 == 0 {
                    effects.extend(a.update(Msg::Found(
                        all.iter().map(|s| s.repo.clone()).collect(),
                        Empty::default(),
                    )));
                    for s in &all {
                        effects.extend(a.update(Msg::Reread(Box::new(s.clone()))));
                        effects.extend(a.update(Msg::Fetched(Box::new(s.clone()))));
                    }
                    effects.extend(a.update(Msg::PassDone { config_error: None }));
                    effects.extend(a.update(Msg::Recheck));
                }
                assert!(
                    effects.iter().all(|e| matches!(e, Effect::Recheck(_))),
                    "{effects:?}"
                );
            }
            assert!(matches!(a.overlay, Overlay::None) && !a.running());
        }
    }

    #[test]
    fn old_pull_counts_say_so() {
        const OLD_BY: [(u64, &str); 4] = [
            (599, "Everything is pushed and up to date."),
            (
                600,
                "Everything is pushed. Pull counts are up to 10 min old, r updates them.",
            ),
            (
                25 * 60,
                "Everything is pushed. Pull counts are up to 25 min old, r updates them.",
            ),
            (
                3 * 3600,
                "Everything is pushed. Pull counts are up to 3 h old, r updates them.",
            ),
        ];
        let mut a = watching(&[sample("a", 0, 0), sample("b", 0, 0)]);
        for (at, line) in OLD_BY {
            tick(&mut a, at);
            assert_eq!(a.status_line(), line);
        }
        let mut failed = sample("a", 0, 0);
        failed.fetch_failed = Some(vec![]);
        let refresh = |a: &mut App, at, first: &RepoStatus| {
            tick(a, at);
            press(a, "r");
            a.update(Msg::Loaded(
                vec![sample("a", 0, 0), sample("b", 0, 0)],
                Empty::default(),
            ));
            a.update(Msg::Fetched(Box::new(first.clone())));
            a.update(Msg::Fetched(Box::new(sample("b", 0, 0))));
            tick(a, at);
        };
        refresh(&mut a, 20_000, &sample("a", 0, 0));
        assert_eq!(a.status_line(), "Everything is pushed and up to date.");
        refresh(&mut a, 20_300, &failed); // `a` keeps the time of its last good fetch
        assert_eq!(a.status_line(), "Nothing to push. 1 fetch failed.");
        tick(&mut a, 20_600);
        assert_eq!(
            a.status_line(),
            "Nothing to push. 1 fetch failed. Pull counts are up to 10 min old, r updates them."
        );

        // A pull whose fetch worked counts, even if the merge was refused.
        for (outcome, line) in [
            (Outcome::Pulled(1), "Everything is pushed and up to date."),
            (Outcome::PullFailed, "Everything is pushed and up to date."),
            (
                Outcome::FetchFailed,
                "Nothing to push. 1 fetch failed. Pull counts are up to 11 min old, r updates them.",
            ),
        ] {
            let mut a = watching(&[sample("a", 0, 0)]);
            tick(&mut a, 660);
            press(&mut a, "p");
            finish(&mut a, "a", outcome, 0);
            a.update(Msg::BatchDone);
            press(&mut a, "Esc Esc");
            tick(&mut a, 661);
            assert_eq!(a.status_line(), line, "{outcome:?}");
        }

        let mut a = watching(&[sample("a", 0, 0)]);
        pass(&mut a, 20, &[sample("a", 0, 0), sample("new", 0, 0)]);
        assert_eq!(
            a.status_line(),
            "Nothing to push. Pull counts are missing for 1 repo."
        );
        let a = app(&[sample("a", 0, 3)]);
        assert_eq!(a.status_line(), "Nothing to push.");
    }

    #[test]
    fn an_idle_window_is_not_redrawn() {
        let same = [sample("a", 1, 0), sample("b", 0, 0)];
        let mut a = watching(&same);
        tick(&mut a, 31);
        a.take_changed();
        for second in 32..299 {
            tick(&mut a, second);
            a.update(Msg::Found(
                same.iter().map(|s| s.repo.clone()).collect(),
                Empty::default(),
            ));
            same.iter().for_each(|s| {
                a.update(Msg::Reread(Box::new(s.clone())));
            });
            a.update(Msg::PassDone { config_error: None });
            assert!(!a.take_changed(), "{second}");
        }
        let packed = RepoStatus {
            seen: Some(7),
            ..same[0].clone()
        }; // the check differs, the screen does not
        pass(&mut a, 330, &[packed, same[1].clone()]);
        assert!(!a.take_changed());
        assert_eq!(a.rows[0].status.seen, Some(7));
        pass(&mut a, 350, &[sample("a", 2, 0), sample("b", 0, 0)]);
        assert!(a.take_changed());
        for (second, redrawn) in [(599, false), (600, true), (659, false), (660, true)] {
            // the age appears, then grows
            tick(&mut a, second);
            assert_eq!(a.take_changed(), redrawn, "{second}");
        }
    }

    #[test]
    fn a_failed_fetch_or_a_missing_repo_does_not_draw_an_idle_window_again() {
        // Neither is ever skipped by the cheap check.
        let same = [fetch_failed("a"), sample_blocked("b", 0, Block::NotFound)];
        let mut a = watching(&same);
        pass(&mut a, 31, &same);
        a.take_changed();
        for at in (50..200).step_by(20) {
            let read = same.clone().map(|status| RepoStatus {
                fetch_failed: None, // a read cannot know
                ..status
            });
            pass(&mut a, at, &read);
            assert!(!a.take_changed(), "{at}");
        }
    }

    #[test]
    fn a_broken_config_keeps_the_table_and_says_so() {
        let mut a = watching(&[sample("a", 1, 0)]);
        tick(&mut a, 10);
        a.update(Msg::PassDone {
            config_error: Some(Clean::new("c.toml line 2: x")),
        });
        press(&mut a, "j");
        assert_eq!(
            (a.rows.len(), a.status_line().as_str()),
            (1, "c.toml line 2: x")
        );
        pass(&mut a, 30, &[sample("a", 1, 0)]);
        assert_ne!(a.status_line(), "c.toml line 2: x");
    }

    #[test]
    fn a_pass_compares_with_what_the_table_shows() {
        let status = |seen| RepoStatus {
            seen: Some(seen),
            ..sample("a", 1, 0)
        };
        let asked = |effects: &[Effect]| match effects {
            [Effect::Recheck(seen)] => seen.values().copied().collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        let mut a = watching(&[status(1)]);
        assert_eq!(asked(&tick(&mut a, 10)), [1]);
        press(&mut a, "P Esc"); // throws the pass away, with the change it found
        a.update(Msg::Reread(Box::new(status(2))));
        a.update(Msg::PassDone { config_error: None });
        assert_eq!(asked(&tick(&mut a, 20)), [1]); // so the next pass finds it again
        a.update(Msg::Reread(Box::new(status(2))));
        a.update(Msg::PassDone { config_error: None });
        assert_eq!(asked(&tick(&mut a, 30)), [2]);
    }

    #[test]
    fn help_does_not_stop_the_refreshing() {
        let mut a = watching(&[sample("a", 1, 0)]);
        press(&mut a, "?");
        assert!(matches!(tick(&mut a, 300)[..], [Effect::Recheck(_)]));
        a.update(Msg::Reread(Box::new(sample("a", 2, 0))));
        assert_eq!((a.help, a.rows[0].status.unpushed.len()), (true, 2));
    }

    #[test]
    fn a_clock_that_jumps_neither_panics_nor_stops_the_passes() {
        let mut a = watching(&[sample("a", 1, 0)]);
        assert!(matches!(tick(&mut a, 50_000)[..], [Effect::Recheck(_)]));
        a.update(Msg::PassDone { config_error: None });
        // Back to before anything happened: ten seconds from there.
        assert_eq!(tick(&mut a, 5), []);
        assert_eq!(tick(&mut a, 14), []);
        assert!(matches!(tick(&mut a, 15)[..], [Effect::Recheck(_)]));
        assert_eq!(a.update(Msg::Tick(Duration::MAX)), []);
        a.update(Msg::PassDone { config_error: None });
        a.update(Msg::Tick(Duration::MAX));
        press(&mut a, "j");
        assert_eq!(tick(&mut a, 0), []);
    }

    #[test]
    fn a_pass_cannot_take_the_target_of_a_push_or_pull_away() {
        let both = [sample("a", 1, 1), sample("b", 0, 0)];
        let gone = |a: &mut App| {
            a.update(Msg::Found(vec![both[1].repo.clone()], Empty::default()));
            a.update(Msg::PassDone { config_error: None });
        };
        // While `a` still waits for its fetch.
        for key in ["P", "p"] {
            let mut a = App::new();
            a.update(Msg::Loaded(both.to_vec(), Empty::default()));
            assert!(matches!(tick(&mut a, 10)[..], [Effect::Recheck(_)]));
            assert_eq!(press(&mut a, key), []);
            gone(&mut a);
            assert_eq!(tick(&mut a, 30), []);
            assert_eq!(order(&a), ["a", "b"]);
            let effects = a.update(Msg::Fetched(Box::new(both[0].clone())));
            if key == "P" {
                planned(&mut a, &effects, &both);
                assert!(is_open(&a));
                press(&mut a, "Esc");
            } else {
                assert_eq!(names(&effects), ["a"]);
                finish(&mut a, "a", Outcome::Pulled(1), 1);
                a.update(Msg::BatchDone);
            }
            // Nothing is left waiting, and now the repo does go.
            pass(&mut a, 40, &both[1..]);
            assert_eq!(
                (order(&a), a.running(), is_open(&a)),
                (vec!["b"], false, false)
            );
        }
    }

    #[test]
    fn a_pass_changes_neither_an_open_question_nor_a_run() {
        let mut a = confirming();
        tick(&mut a, 100);
        let late = |a: &mut App| {
            let before = held(a);
            assert_eq!(a.update(Msg::Recheck), []);
            a.update(Msg::Found(vec![], Empty::default()));
            a.update(Msg::Reread(Box::new(sample("a", 9, 0))));
            a.update(Msg::PassDone {
                config_error: Some(Clean::new("late")),
            });
            assert_eq!(tick(a, 200), []);
            assert_eq!(held(a), before);
            assert_eq!(
                (order(a), row(a, "a").status.unpushed.len()),
                (vec!["a", "b", "d"], 2)
            );
        };
        late(&mut a);
        assert!(!a.needs_arming());
        let jobs = PushPlan::new(&three(), None).confirm();
        let jobs = jobs.into_iter().map(Job::Push).collect();
        assert_eq!(press(&mut a, "y"), [Effect::Run(jobs)]);
        late(&mut a);
        assert_eq!(a.status_line(), "Pushing 2 repos.");
    }

    #[test]
    fn a_reread_row_keeps_what_the_read_cannot_know() {
        let mut a = watching(&[fetch_failed("a"), sample("b", 1, 0)]);
        press(&mut a, "G Space"); // `a`, which is below `b`
        let mut ruled = sample_blocked("a", 2, Block::PullOnly);
        ruled.repo.label = Clean::new("one/a");
        pass(&mut a, 20, &[ruled, sample("b", 1, 0)]);
        assert_eq!((label(&a), selected(&a)), ("one/a", vec!["one/a"]));
        let kept = row(&a, "one/a");
        assert!(kept.status.fetch_failed.is_some() && !kept.status.repo.may_push);
        // What a run came to stays too, and is no longer claimed for a repo that is gone.
        let mut a = watching(&[sample("a", 0, 1), sample("b", 0, 0)]);
        press(&mut a, "p");
        finish(&mut a, "a", Outcome::PullFailed, 0);
        a.update(Msg::BatchDone);
        pass(&mut a, 20, &[sample("a", 1, 1), sample("b", 0, 0)]);
        assert_eq!(
            (state(&a, "a"), selected(&a)),
            ("pull failed".to_owned(), vec!["a"])
        );
        assert!(a.status_line().contains("is still selected"));
        pass(&mut a, 40, &[sample("b", 0, 0)]);
        assert!(!a.status_line().contains("selected"), "{}", a.status_line());
    }

    #[test]
    fn a_repo_gone_from_the_table_moves_the_highlight_to_the_next() {
        let three = [sample("a", 3, 0), sample("b", 2, 0), sample("c", 1, 0)];
        for (keys, left, highlighted) in
            [("j", [0, 2], "c"), ("G", [0, 1], "b"), ("G", [1, 2], "c")]
        {
            let mut a = watching(&three);
            press(&mut a, keys);
            pass(&mut a, 20, &left.map(|at| three[at].clone()));
            assert_eq!((label(&a), a.screen), (highlighted, Screen::Repos));
        }
        let mut a = watching(&three);
        pass(&mut a, 20, &[]);
        assert!(a.current().is_none() && a.status_line() == "No repos found.");
    }

    #[test]
    fn a_pass_with_no_repos_names_the_folders_it_searched() {
        let place = |root: &str| Empty {
            config: "c".into(),
            roots: vec![(root.into(), 3)],
        };
        let mut a = App::new();
        a.update(Msg::Loaded(vec![], place("old")));
        tick(&mut a, 10);
        a.take_changed();
        a.update(Msg::Found(vec![], place("old")));
        assert!(!a.take_changed());
        a.update(Msg::Found(vec![], place("new")));
        assert!(a.take_changed());
        assert_eq!(a.searched(), Some(&place("new")));
    }

    #[test]
    fn an_overtaken_pass_says_nothing_about_the_config() {
        let mut a = watching(&[sample("a", 1, 0)]);
        tick(&mut a, 10);
        press(&mut a, "r");
        load(&mut a, &[sample("a", 1, 0)]);
        a.update(Msg::PassDone {
            config_error: Some(Clean::new("old error")),
        });
        assert_eq!(a.status_line(), "");
        // The other way round, a pass that reads the config clears an older error.
        press(&mut a, "r");
        a.update(Msg::LoadFailed(Clean::new("bad config")));
        assert_eq!(a.status_line(), "bad config");
        pass(&mut a, 30, &[sample("a", 1, 0)]);
        assert_eq!(a.status_line(), "");
    }

    #[test]
    fn a_repo_with_no_remote_has_no_pull_count_to_miss() {
        let mut local = sample_blocked("local", 0, Block::NoRemote);
        local.fetch_from = None;
        let mut a = watching(&[sample("a", 0, 0)]);
        pass(&mut a, 20, &[sample("a", 0, 0), local]);
        assert_eq!(a.status_line(), "Everything is pushed and up to date.");
    }

    #[test]
    fn a_late_result_never_brings_an_older_rule_back() {
        let old = sample("a", 2, 0);
        let mut ruled = sample_blocked("a", 2, Block::PullOnly);
        ruled.repo.label = Clean::new("one/a"); // another `a` was added as well
        ruled.seen = Some(1);
        // The opening fetch of `a` is slow. Meanwhile a pass applies the rule.
        let opened = || {
            let mut a = App::new();
            a.update(Msg::Loaded(vec![old.clone()], Empty::default()));
            pass(&mut a, 10, std::slice::from_ref(&ruled));
            assert!(a.rows[0].fetching && !a.rows[0].status.repo.may_push);
            a
        };
        let mut failed = old.clone();
        failed.fetch_failed = Some(vec![]);
        for (late, fetched_at) in [(&old, Some(Duration::from_secs(10))), (&failed, None)] {
            let mut a = opened();
            fetched(&mut a, late.clone());
            let kept = RepoStatus {
                fetch_failed: late.fetch_failed.clone(),
                ..ruled.clone()
            };
            let row = &a.rows[0];
            assert_eq!(
                (&row.status, row.fetching, row.fetched_at),
                (&kept, false, fetched_at)
            );
            // What the fetch brought is read at once, under the rule.
            let seen = Seen::from([(ruled.repo.path.clone(), 1)]);
            assert_eq!(tick(&mut a, 11), [Effect::Recheck(seen)]);
        }
        // `P` afterwards, and `P` that already waited for the fetch.
        for waited in [false, true] {
            let mut a = opened();
            let effects = if waited {
                assert_eq!(press(&mut a, "P"), []);
                a.update(Msg::Fetched(Box::new(old.clone())))
            } else {
                fetched(&mut a, old.clone());
                press(&mut a, "P")
            };
            assert!(
                matches!(&effects[..], [Effect::Prepare { repos, .. }] if *repos == [ruled.repo.clone()]),
                "{effects:?}"
            );
            planned(&mut a, &effects, std::slice::from_ref(&ruled));
            assert!(!is_open(&a));
            assert_eq!(
                a.status_line(),
                "Nothing to push. Skipping one/a: pull only."
            );
            assert_eq!(press(&mut a, "y"), []);
        }
        // Another name alone is a change as well.
        let mut renamed = old.clone();
        renamed.repo.label = Clean::new("one/a");
        let mut a = App::new();
        a.update(Msg::Loaded(vec![old.clone()], Empty::default()));
        pass(&mut a, 10, &[renamed]);
        fetched(&mut a, old);
        assert_eq!(label(&a), "one/a");
    }

    #[test]
    fn the_read_after_a_run_never_brings_an_older_rule_back() {
        let mut ruled = sample_blocked("a", 1, Block::PullOnly);
        ruled.to_pull = sample("a", 0, 1).to_pull;
        let mut a = watching(std::slice::from_ref(&ruled));
        assert_eq!(names(&press(&mut a, "p")), ["a"]);
        finish(&mut a, "a", Outcome::FetchFailed, 1); // read with `may_push`
        let kept = RepoStatus {
            fetch_failed: Some(vec![]),
            ..ruled
        };
        assert_eq!(a.rows[0].status, kept);
        a.update(Msg::BatchDone);
        assert!(matches!(tick(&mut a, 1)[..], [Effect::Recheck(_)]));
    }

    #[test]
    fn the_line_of_a_finished_run_says_how_old_pull_counts_are() {
        const DONE: &str = "1 pulled.";
        let mut a = watching(&[sample("a", 0, 1), sample("b", 0, 0)]);
        tick(&mut a, 599);
        press(&mut a, "p");
        tick(&mut a, 660);
        assert_eq!(a.status_line(), "Pulling 1 repo."); // it has no room for more
        finish(&mut a, "a", Outcome::Pulled(1), 0);
        a.update(Msg::BatchDone);
        let done = a.run_line.clone().unwrap();
        assert!(a.output_open && done.starts_with(DONE), "{done}");
        for (at, old) in [(660, "11 min"), (3 * 3600, "3 h")] {
            tick(&mut a, at);
            assert_eq!(
                a.status_line(),
                format!("{done} Pull counts are up to {old} old, r updates them.")
            );
        }

        // Counts that the run itself updated are not called old, not even before
        // the next tick.
        let mut a = watching(&[sample("a", 0, 1)]);
        tick(&mut a, 660);
        press(&mut a, "p");
        finish(&mut a, "a", Outcome::Pulled(1), 0);
        a.update(Msg::BatchDone);
        assert_eq!(a.status_line(), done);
    }

    #[test]
    fn a_repo_that_gains_a_remote_misses_its_pull_count() {
        const MISSING: &str = "Nothing to push. Pull counts are missing for 1 repo.";
        let mut local = sample_blocked("a", 0, Block::NoRemote);
        local.fetch_from = None;
        let mut a = watching(std::slice::from_ref(&local)); // opened, with nothing to fetch
        pass(&mut a, 20, &[sample("a", 0, 0)]);
        assert_eq!(a.status_line(), MISSING);

        // A pull does not fetch either if the remote is gone by then.
        let mut a = App::new();
        a.update(Msg::Loaded(vec![local.clone()], Empty::default()));
        fetched(&mut a, local.clone());
        pass(&mut a, 20, &[sample("a", 0, 0)]);
        press(&mut a, "p");
        a.update(Msg::Batch(BatchEvent::Finished(Report {
            repo: local.repo.clone(),
            outcome: Outcome::PullFailed,
            output: vec![],
            after: Some(local),
        })));
        a.update(Msg::BatchDone);
        press(&mut a, "Esc Esc a a"); // away with the line of the run
        pass(&mut a, 40, &[sample("a", 0, 0)]);
        assert_eq!(a.rows[0].fetched_at, None);
    }

    #[test]
    fn every_step_of_a_question_is_drawn_and_dropped_keys_are_not() {
        let mut a = app(&three());
        let effects = press(&mut a, "a P");
        a.take_changed();
        planned(&mut a, &effects, &three());
        assert!(a.take_changed() && a.needs_arming());
        for key in ["y", "n", "Down", "Enter"] {
            press(&mut a, key);
            assert!(!a.take_changed(), "{key}");
        }
        a.set_window(80, 24); // the same size, as when the reader is woken
        assert!(!a.take_changed());
        a.arm();
        assert!(a.take_changed());
        a.set_window(79, 24);
        assert!(a.take_changed() && !a.needs_arming());
        a.set_window(80, 24);
        assert!(a.take_changed() && a.needs_arming());
        press(&mut a, "Esc");
        assert!(a.take_changed() && !is_open(&a));
    }
    /// What git says about a commit, with this many files.
    pub(in crate::tui) fn detail(id: &CommitId, files: usize) -> CommitDetail {
        CommitDetail {
            id: id.clone(),
            author: Clean::new("Example"),
            date: Clean::new("2026-12-28 10:00:00 +0100"),
            message: ["subject", "", "body"].map(Clean::new).to_vec(),
            files: (0..files)
                .map(|n| ('M', Clean::new(&format!("src/{n}.rs"))))
                .collect(),
        }
    }

    /// The answer to the one `ReadCommit` in these effects.
    pub(in crate::tui) fn answer(app: &mut App, effects: &[Effect], files: usize) {
        let [Effect::ReadCommit { repo, id }] = effects else {
            panic!("{effects:?}")
        };
        tell(app, repo, id, Ok(detail(id, files)));
    }

    fn tell(app: &mut App, repo: &Repo, id: &CommitId, detail: Result<CommitDetail, Vec<Clean>>) {
        let (repo, id) = (repo.path.clone(), id.clone());
        assert_eq!(app.update(Msg::Detail { repo, id, detail }), []);
    }

    /// `watching`, with the first commit of the first repo open and read.
    fn reading(statuses: &[RepoStatus]) -> App {
        let mut app = watching(statuses);
        let effects = press(&mut app, "Enter Enter");
        answer(&mut app, &effects, 40);
        assert_eq!(app.screen, Screen::Commit);
        app
    }

    /// A repo with one commit to push that no other sample lists.
    fn lone(label: &str) -> RepoStatus {
        let mut status = sample(label, 1, 1);
        status.unpushed[0].id = CommitId::parse(&"f".repeat(40)).unwrap();
        status
    }

    fn detail_text(app: &App) -> Vec<&str> {
        app.detail_lines().iter().map(TextLine::as_str).collect()
    }

    #[test]
    fn enter_opens_the_highlighted_commit_and_esc_and_q_go_back() {
        // Also one that is only pulled, and one that only the upstream has.
        let local = sample_blocked("b", 2, Block::PullOnly);
        for (status, keys, at) in [
            (sample("a", 2, 1), "Enter Down Enter", 1),
            (sample("a", 2, 1), "Enter G Enter", 2),
            (local, "Enter Enter", 0),
            (sample("a", 0, 0), "Enter Enter", 0),
        ] {
            for back in ["Esc", "q"] {
                let mut a = app(std::slice::from_ref(&status));
                let id = a.commits()[at].id.clone();
                let repo = status.repo.clone();
                let opened = Some((repo.path.clone(), id.clone()));
                assert_eq!(press(&mut a, keys), [Effect::ReadCommit { repo, id }]);
                assert_eq!((a.screen, &a.open_commit), (Screen::Commit, &opened));
                assert_eq!(press(&mut a, "Enter"), []);
                assert_eq!(press(&mut a, back), []);
                assert_eq!((a.screen, &a.open_commit), (Screen::Commits, &None));
                assert_eq!(a.commit_cursor, at);
                assert_eq!(press(&mut a, back), []);
                assert_eq!(a.screen, Screen::Repos);
            }
        }
        // Nothing to open.
        let mut a = app(&[sample_blocked("a", 0, Block::NoCommits)]);
        a.rows[0].status.recent.clear();
        assert_eq!(press(&mut a, "Enter Enter"), []);
        assert_eq!(a.screen, Screen::Commits);
        // From the table, Enter opens only the list, also with two panes.
        assert_eq!(press(&mut app(&[sample("a", 1, 0)]), "Enter"), []);
        assert_eq!(
            press(&mut reading(&[sample("a", 1, 0)]), "^C"),
            [Effect::Interrupt]
        );
    }

    #[test]
    fn only_the_answer_for_the_open_commit_counts() {
        let both = [sample("a", 2, 0), sample("b", 1, 0)];
        let mut a = app(&both);
        let first = press(&mut a, "Enter Enter");
        assert_eq!(detail_text(&a), ["Reading this commit."]);
        let second = press(&mut a, "Esc Down Enter");
        answer(&mut a, &first, 1); // of the commit that was open before
        assert_eq!(
            (&a.detail, detail_text(&a)),
            (&None, vec!["Reading this commit."])
        );
        // The same id in another repo.
        let id = &both[0].unpushed[1].id;
        tell(&mut a, &both[1].repo, id, Ok(detail(id, 1)));
        assert_eq!(a.detail, None);
        answer(&mut a, &second, 1);
        assert_eq!(a.detail.as_ref().map(|detail| &detail.id), Some(id));
        // After the view was closed.
        press(&mut a, "Esc");
        answer(&mut a, &second, 1);
        assert_eq!((a.screen, &a.detail), (Screen::Commits, &None));
        assert!(a.detail_lines().is_empty());
    }

    #[test]
    fn a_commit_opened_twice_takes_the_first_good_answer() {
        let status = sample("a", 1, 0);
        let (repo, id) = (&status.repo, &status.unpushed[0].id);
        let failed = || Err(vec![Clean::new("fatal: slow")]);
        let mut a = app(std::slice::from_ref(&status));
        let effects = press(&mut a, "Enter Enter Esc Enter");
        assert_eq!(effects.len(), 2);
        tell(&mut a, repo, id, failed());
        assert_eq!(
            detail_text(&a),
            ["Could not read this commit.", "fatal: slow"]
        );
        tell(&mut a, repo, id, Ok(detail(id, 40)));
        assert!(detail_text(&a).contains(&"M src/39.rs"));
        press(&mut a, "G");
        let scroll = a.detail_scroll;
        assert!(scroll > 0);
        // Neither a failure nor the same again changes what is being read.
        tell(&mut a, repo, id, failed());
        tell(&mut a, repo, id, Ok(detail(id, 40)));
        assert_eq!((a.detail.is_some(), a.detail_scroll), (true, scroll));
        assert!(detail_text(&a).contains(&"M src/39.rs"));
        // Another commit starts at the top, with nothing of this one.
        press(&mut a, "Esc Enter");
        assert_eq!((a.detail_scroll, &a.detail), (0, &None));
    }

    #[test]
    fn a_commit_scrolls_to_its_end_and_no_further() {
        let mut a = reading(&[sample("a", 1, 0)]);
        let last = |a: &App| a.detail_lines().len() - view::commit_page(a.window.1);
        press(&mut a, "k");
        assert_eq!(a.detail_scroll, 0);
        press(&mut a, "j j PgDn");
        assert_eq!(a.detail_scroll, 2 + view::commit_page(24));
        press(&mut a, "k PgUp g G j PgDn");
        assert_eq!(a.detail_scroll, last(&a));
        // Another size keeps the page full, and a very high window shows it all.
        a.set_window(120, 40);
        assert_eq!(a.detail_scroll, last(&a));
        a.set_window(120, 200);
        assert_eq!(a.detail_scroll, 0);
        a.set_window(80, 24);
        press(&mut a, "G");
        assert_eq!(a.detail_scroll, last(&a));
        assert_eq!(a.commit_cursor, 0);
    }

    #[test]
    fn a_commit_that_leaves_the_list_stays_open() {
        let mut a = reading(&[sample("a", 2, 0), sample("b", 1, 0)]);
        press(&mut a, "j j");
        let before = (a.detail.clone(), a.detail_scroll);
        // One more commit moves it, and changes nothing here.
        let mut more = sample("a", 3, 0);
        more.unpushed.rotate_left(2);
        pass(&mut a, 20, &[more, sample("b", 1, 0)]);
        assert_eq!(a.status_line(), "");
        assert_eq!(opened(press(&mut a, "o")), "https://github.com/example/a");
        assert_eq!(a.status_line(), "Not on GitHub yet, opened the repo page.");
        // Pushed outside the tool, or amended.
        let mut other = sample("a", 2, 0);
        other.unpushed.remove(0);
        a.take_changed();
        pass(&mut a, 40, &[other, sample("b", 1, 0)]);
        assert!(a.take_changed());
        assert_eq!((a.detail.clone(), a.detail_scroll), before);
        press(&mut a, "k j");
        assert_eq!(
            (a.screen, a.status_line().as_str()),
            (Screen::Commit, UNLISTED)
        );
        // The highlight is on another commit by now, whose page this is not.
        assert_eq!(opened(press(&mut a, "o")), "https://github.com/example/a");
        assert_eq!(a.status_line(), UNLISTED);
        press(&mut a, "Esc");
        assert_eq!((a.screen, a.status_line().as_str()), (Screen::Commits, ""));
    }

    #[test]
    fn a_refresh_or_a_push_can_drop_the_open_commit_too() {
        let left = [sample("a", 0, 0), sample("b", 1, 0)];
        let mut a = reading(&[lone("a"), sample("b", 1, 0)]);
        press(&mut a, "r");
        load(&mut a, &left);
        assert_eq!(
            (a.screen, a.status_line().as_str()),
            (Screen::Commit, UNLISTED)
        );

        let mut a = reading(&[lone("a")]);
        let effects = press(&mut a, "P");
        planned(&mut a, &effects, &[lone("a")]);
        a.arm();
        assert_eq!(names(&press(&mut a, "y")), ["a"]);
        finish(&mut a, "a", Outcome::Pushed(1), 0);
        a.update(Msg::BatchDone);
        // The output lies over the commit, with its own line and its own keys.
        assert_eq!(a.status_line(), "1 pushed.");
        assert!(a.output_open && !a.shows_commit());
        press(&mut a, "Esc");
        assert!(a.shows_commit() && a.detail.is_some());
        assert_eq!(a.status_line(), UNLISTED);
    }

    #[test]
    fn an_answer_after_the_commit_left_the_list_still_counts() {
        let mut a = watching(&[lone("a")]);
        let effects = press(&mut a, "Enter Enter");
        pass(&mut a, 20, &[sample("a", 0, 0)]);
        assert_eq!(a.status_line(), UNLISTED);
        answer(&mut a, &effects, 1);
        assert!(a.detail.is_some());
        assert_eq!(a.status_line(), UNLISTED);
    }

    #[test]
    fn the_open_commit_goes_with_its_repo() {
        let both = [sample("a", 2, 0), sample("b", 1, 0)];
        for refresh in [false, true] {
            let mut a = reading(&both);
            if refresh {
                press(&mut a, "r");
                a.update(Msg::Loaded(both[1..].to_vec(), Empty::default()));
            } else {
                pass(&mut a, 20, &both[1..]);
            }
            assert_eq!((a.screen, label(&a)), (Screen::Repos, "b"));
            assert_eq!(a.status_line(), "a is no longer in the list.");
            assert_eq!((&a.open_commit, &a.detail), (&None, &None));
            assert!(a.detail_lines().is_empty() && a.detail_scroll == 0);
        }
        // Another repo that goes changes nothing.
        let mut a = reading(&both);
        pass(&mut a, 20, &both[..1]);
        assert_eq!((a.screen, a.status_line().as_str()), (Screen::Commit, ""));
    }

    #[test]
    fn the_page_of_the_open_commit() {
        let mut a = watching(&[sample("a", 1, 1)]);
        let effects = press(&mut a, "Enter G Enter");
        let [Effect::ReadCommit { id, .. }] = &effects[..] else {
            panic!("{effects:?}")
        };
        let page = format!("https://github.com/example/a/commit/{}", id.as_str());
        assert_eq!(opened(press(&mut a, "o")), page); // before it is read, too
        answer(&mut a, &effects, 1);
        assert_eq!(opened(press(&mut a, "o")), page);
        a.rows[0].status.address = None;
        assert_eq!(press(&mut a, "o"), []);
        assert_eq!(a.status_line(), "No GitHub page for this repo.");
    }

    #[test]
    fn more_important_lines_come_before_an_unlisted_commit() {
        let mut a = reading(&[lone("a")]);
        pass(&mut a, 20, &[sample("a", 0, 1)]);
        assert_eq!(a.status_line(), UNLISTED);
        tick(&mut a, 40);
        a.update(Msg::PassDone {
            config_error: Some(Clean::new("bad config")),
        });
        assert_eq!(a.status_line(), "bad config");
        assert_eq!(names(&press(&mut a, "p")), ["a"]);
        press(&mut a, "Esc");
        assert!(a.shows_commit());
        assert_eq!(a.status_line(), "Pulling 1 repo.");
    }

    #[test]
    fn a_commit_can_be_read_during_a_run() {
        let mut a = confirming();
        press(&mut a, "y Esc");
        let effects = press(&mut a, "Enter Enter");
        answer(&mut a, &effects, 40);
        press(&mut a, "j");
        assert_eq!(a.detail_scroll, 1);
        assert_eq!(opened(press(&mut a, "o")), "https://github.com/example/a");
        for dead in ["Space", "a", "p", "P", "r"] {
            assert_eq!(press(&mut a, dead), [], "{dead}");
        }
        assert_eq!(selected(&a), ["a", "b"]);
        assert_eq!(press(&mut a, "^C"), [Effect::StopRun]);
        // The end of the run shows its output. The commit is still behind it.
        finish(&mut a, "a", Outcome::Pushed(2), 0);
        finish(&mut a, "b", Outcome::NotStarted, 1);
        a.update(Msg::BatchDone);
        assert!(!a.shows_commit() && !a.running());
        press(&mut a, "j q");
        assert!(a.shows_commit());
        assert_eq!(a.detail_scroll, 1);
        assert_eq!(press(&mut a, "q q"), []);
        assert_eq!(a.screen, Screen::Repos);
    }

    #[test]
    fn help_and_tab_over_a_commit() {
        let mut a = reading(&[sample("a", 1, 0)]);
        a.set_window(120, 30);
        assert_eq!(press(&mut a, "? j G Enter o"), []);
        assert_eq!(a.detail_scroll, 0);
        press(&mut a, "q");
        assert!(!a.help && a.shows_commit());
        press(&mut a, "Tab"); // there is one pane
        assert!(a.shows_commit());
        // With the output over it there are two again.
        press(&mut a, "p");
        assert!(a.output_open);
        press(&mut a, "Tab");
        assert_eq!((a.screen, &a.open_commit), (Screen::Repos, &None));
    }

    #[test]
    fn a_pass_that_changes_nothing_does_not_draw_an_open_commit_again() {
        let mut a = reading(&[sample("a", 1, 0)]);
        a.take_changed();
        pass(&mut a, 20, &[sample("a", 1, 0)]);
        assert!(!a.take_changed());
        a.set_window(80, 24);
        assert!(!a.take_changed());
    }
}
