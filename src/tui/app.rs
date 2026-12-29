//! What the full screen view knows, and how a key or a result changes it.
//!
//! Nothing here draws, waits or runs git: `App::update` takes a message and
//! returns what should be done about it.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::batch::{BatchEvent, Job, Outcome, Report};
use crate::cli::{in_total, sort, total};
use crate::discover::Repo;
use crate::push::{PushPlan, REFRESH_TO_SEE, Shown};
use crate::remote::PageUrl;
use crate::status::{Block, Commit, RepoStatus, counted};
use crate::text::Clean;
use crate::tui::view::{self, Empty, TextLine};

/// `REFRESH_TO_SEE`, with the key that does it here.
const PRESS_R_TO_SEE: &str = "The remote has commits that are not here. Press r to see them.";
const ALREADY_REFRESHING: &str = "Already refreshing.";

/// What has the focus. With one pane, also what is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// The table.
    Repos,
    /// The highlighted repo's commits.
    Commits,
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
    /// The answer to `Effect::Prepare`.
    Planned {
        /// The ticket of that request.
        ticket: u64,
        /// What there is to push.
        plan: PushPlan,
    },
    /// A run got further.
    Batch(BatchEvent),
    /// A run is over. Every job has been reported.
    BatchDone,
}

/// Something to do outside the state.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    /// Find the repos, read them from local data, then fetch each one.
    Refresh,
    /// Read these repos again and plan their push. `Msg::Planned` answers.
    Prepare {
        /// To be sent back with the answer.
        ticket: u64,
        /// The repos to push.
        repos: Vec<Repo>,
        /// The commits that the table listed.
        shown: Shown,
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
}

impl Row {
    /// The State column.
    pub fn state(&self) -> Clean {
        match &self.activity {
            Some(activity) => Clean::new(&activity.word()),
            None => self.status.state(),
        }
    }
}

/// The state of the full screen view.
pub struct App {
    /// The repos in the order shown. Only `Loaded` changes the order.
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
        }
    }

    /// Take in the size of the window, in columns and rows. The highlight is in
    /// view again as soon as this returns.
    ///
    /// A window that is too small hides an open question, so that counts as new
    /// once it can be seen again.
    pub fn set_window(&mut self, columns: u16, rows: u16) {
        let output_columns = view::output_columns(self.window.0);
        self.window = (columns, rows);
        if view::output_columns(columns) != output_columns {
            self.wrap_output();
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
        }
    }

    /// Take in what happened. Returns what to do about it, in order.
    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        let mut effects = Vec::new();
        match msg {
            Msg::Key(key) if key.kind == KeyEventKind::Release => {}
            Msg::Key(key) => {
                self.notice = None;
                effects.extend(self.key(key));
            }
            Msg::Loaded(statuses, searched) => {
                self.searched = Some(searched);
                self.loaded(statuses);
            }
            Msg::LoadFailed(why) => {
                self.loading = false;
                self.load_error = Some(why);
            }
            Msg::Fetched(status) => {
                let path = &status.repo.path;
                // A repo that is gone by now has no row, and gets none.
                if let Some(row) = self.rows.iter_mut().find(|r| r.status.repo.path == *path) {
                    row.status = *status;
                    row.fetching = false;
                }
            }
            Msg::NotOpened(page) => {
                self.notice = Some(format!("No browser here. Open {}", page.as_str()));
            }
            Msg::Planned { ticket, plan } => self.planned(ticket, plan),
            Msg::Batch(BatchEvent::Started(path)) => self.started(&path),
            Msg::Batch(BatchEvent::Finished(report)) => self.finished(report),
            Msg::BatchDone => self.batch_done(),
        }
        effects.extend(self.start_if_ready());
        if !self.refreshing() && self.notice.as_deref() == Some(ALREADY_REFRESHING) {
            self.notice = None;
        }
        self.keep_in_view();
        effects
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
        let Some(Row { status, .. }) = self.current() else {
            return Vec::new();
        };
        // `recent` is empty unless both others are.
        let lists = [&status.unpushed, &status.to_pull, &status.recent];
        lists.into_iter().flatten().collect()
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
        if self.rows.iter().any(|row| row.selected) {
            return self.selection_line();
        }
        if self.loading {
            return "Looking for repos.".to_owned();
        }
        let fetching = self.rows.iter().filter(|row| row.fetching).count();
        if fetching > 0 {
            let all = self.rows.len();
            return format!("Fetching {} of {all}.", all - fetching);
        }
        self.idle_line()
    }

    /// What a push or pull is doing, or came to. None if there is nothing to say.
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
            Run::None => return self.run_line.clone(),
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
        let missing = statuses().filter(|s| s.fetch_failed.is_some()).count();
        if nothing_to_push && missing > 0 {
            let repos = counted(missing, "repo");
            return format!("Nothing to push. Pull counts are missing for {repos}.");
        }
        if nothing_to_push && statuses().all(|s| s.to_pull.is_empty()) {
            return "Everything is pushed and up to date.".to_owned();
        }
        self.failed_fetches().unwrap_or_default()
    }

    /// "1 fetch failed.", or None if none did.
    fn failed_fetches(&self) -> Option<String> {
        let failed = |row: &&Row| row.status.fetch_failed.is_some();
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
        sort(&mut statuses);
        let place = |row: &Row| {
            let path = &row.status.repo.path;
            statuses.iter().position(|s| s.repo.path == *path)
        };
        let vanished = self.current().filter(|row| place(row).is_none());
        if let Some(label) = vanished.map(|row| row.status.repo.label.clone()) {
            self.commit_cursor = 0;
            self.commit_top = 0;
            if self.screen == Screen::Commits {
                self.screen = Screen::Repos;
                self.notice = Some(format!("{label} is no longer in the list."));
            }
        }
        // After a vanished row the next one that is left, or else the one before.
        let (before, after) = self.rows.split_at(self.cursor);
        let mut candidates = after.iter().chain(before.iter().rev());
        self.cursor = candidates.find_map(place).unwrap_or(0);

        let before = self.rows.drain(..);
        let before = before.map(|row| (row.status.repo.path, (row.selected, row.activity)));
        let mut before: HashMap<_, _> = before.collect();
        let rows = statuses.into_iter().map(|status| {
            let (selected, activity) = before.remove(&status.repo.path).unwrap_or_default();
            Row {
                selected,
                fetching: true,
                activity,
                status,
            }
        });
        self.rows = rows.collect();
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

    /// Ask about a plan, unless its request was cancelled.
    fn planned(&mut self, answered: u64, plan: PushPlan) {
        if !matches!(self.overlay, Overlay::Preparing { ticket, .. } if ticket == answered) {
            return;
        }
        if plan.is_empty() {
            self.overlay = Overlay::None;
            self.say_nothing(Verb::Push, &plan.notes());
            return;
        }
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
        let mut rows = self.rows.iter_mut();
        let row = rows.find(|row| row.status.repo.path == report.repo.path);
        if let Some(row) = row {
            row.activity = Some(Activity::Finished(report.outcome));
            row.selected = !report.outcome.is_done();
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
                row.status = after;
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
            KeyCode::Esc | KeyCode::Char('q') if self.screen == Screen::Commits => {
                self.screen = Screen::Repos;
            }
            KeyCode::Esc if self.output_open => self.close_output(),
            KeyCode::Char('q') if running => {
                self.notice = Some("Ctrl+C stops the run.".to_owned());
            }
            // What a run is about stays as it is until the run is over.
            KeyCode::Esc | KeyCode::Char(' ' | 'a' | 'p' | 'P' | 'r') if running => {}
            KeyCode::Esc => self.select_all(false),
            KeyCode::Char('q') => return Some(Effect::Quit),
            KeyCode::Enter if !self.rows.is_empty() => self.screen = Screen::Commits,
            KeyCode::Tab if self.two_panes && !self.rows.is_empty() => {
                self.screen = match self.screen {
                    Screen::Repos => Screen::Commits,
                    Screen::Commits => Screen::Repos,
                };
            }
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
                self.loading = true;
                self.clear_activities();
                return Some(Effect::Refresh);
            }
            KeyCode::Char('o') => return self.open(),
            code => self.go(code),
        }
        None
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
            Screen::Commits if self.output_open => {
                let (lines, page) = self.output_size();
                self.output_scroll = scrolled(code, self.output_scroll, lines, page);
            }
            Screen::Commits => {
                let count = self.commits().len();
                self.commit_cursor = moved(code, self.commit_cursor, count, self.page);
            }
        }
    }

    /// The page for the highlighted commit if GitHub has it, or for the repo.
    fn open(&mut self) -> Option<Effect> {
        let status = &self.current()?.status;
        let commit = match self.screen {
            Screen::Repos => None,
            // The highlighted commit is not in view.
            Screen::Commits if self.output_open => None,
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

    /// Bring the highlight back into a list that got shorter, and move the first
    /// commit shown no further than needed. Keep the pages of the output and of
    /// the question full.
    fn keep_in_view(&mut self) {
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
        assert_eq!(press(&mut a, "Esc Esc Esc"), []);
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
            (vec![sample("a", 0, 2)], ""),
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
        let keys = "Up Down k j g G PgUp PgDn Space a Enter Tab o ? ? Esc";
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
            a.update(late(*ticket));
            assert!(!is_open(&a)); // a late answer is dropped
            // Also when the next push is being prepared.
            assert_eq!(press(&mut a, "P").len(), 1);
            a.update(late(*ticket));
            assert!(matches!(a.overlay, Overlay::Preparing { .. }));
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
            assert_eq!(selected(&a), left); // the next Esc clears it
            press(&mut a, "Esc");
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
}
