//! What the full screen view knows, and how a key or a result changes it.
//!
//! Nothing here draws, waits or runs git: `App::update` takes a message and
//! returns what should be done about it.

use std::collections::HashSet;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::cli::sort;
use crate::remote::PageUrl;
use crate::status::{Block, Commit, RepoStatus, counted};
use crate::text::Clean;
use crate::tui::view::Empty;

const ALREADY_REFRESHING: &str = "Already refreshing.";

/// What has the focus. With one pane, also what is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// The table.
    Repos,
    /// The highlighted repo's commits.
    Commits,
}

/// Something that happened.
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
}

/// Something to do outside the state.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    /// Find the repos, read them from local data, then fetch each one.
    Refresh,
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
            two_panes: false,
            page: 1,
            loading: true,
            load_error: None,
            notice: None,
            searched: None,
        }
    }

    /// Take in the size of the window: whether two panes are shown, and how many
    /// commits fit. The highlight is in view again as soon as this returns.
    pub fn set_layout(&mut self, two_panes: bool, page: usize) {
        self.two_panes = two_panes;
        self.page = page;
        self.keep_commit_in_view();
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
        }
        if !self.refreshing() && self.notice.as_deref() == Some(ALREADY_REFRESHING) {
            self.notice = None;
        }
        self.keep_commit_in_view();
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

        let selected = self.rows.drain(..).filter(|row| row.selected);
        let selected: HashSet<_> = selected.map(|row| row.status.repo.path).collect();
        let rows = statuses.into_iter().map(|status| Row {
            selected: selected.contains(&status.repo.path),
            fetching: true,
            status,
        });
        self.rows = rows.collect();
    }

    /// Act on a key.
    fn key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            return Some(Effect::Interrupt);
        }
        // Shift is part of typing an uppercase letter. With anything else held,
        // the key is not the plain one.
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        match key.code {
            KeyCode::Char('?') => self.help = !self.help,
            KeyCode::Esc | KeyCode::Char('q') if self.help => self.help = false,
            // Help covers what the other keys act on.
            _ if self.help => {}
            KeyCode::Esc | KeyCode::Char('q') if self.screen == Screen::Commits => {
                self.screen = Screen::Repos;
            }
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
            }
            KeyCode::Char('a') => {
                let all = self.rows.iter().all(|row| row.selected);
                self.select_all(!all);
            }
            KeyCode::Char('r') if self.refreshing() => {
                self.notice = Some(ALREADY_REFRESHING.to_owned());
            }
            KeyCode::Char('r') => {
                self.loading = true;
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

    /// Bring the highlight back into a list that got shorter, and move the first
    /// commit shown no further than needed.
    fn keep_commit_in_view(&mut self) {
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
}
