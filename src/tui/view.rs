//! Draw the state of the full screen view.
//!
//! Only shows what `App` holds, and changes nothing. The text of repos and git
//! gets here as `Clean`.

use std::ffi::OsStr;
use std::path::PathBuf;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::batch::{Outcome, Report};
use crate::cli::{NAME_HEADING, no_repos};
use crate::push::{PlanLine, PushPlan};
use crate::status::{self, Block, Commit, CommitDetail, RepoStatus};
use crate::text::{Clean, cut_end, cut_middle, width, wrap};
use crate::tui::app::{Activity, App, Overlay, Row, Screen};

/// The smallest window that can be drawn, in columns and rows.
pub const MIN: (u16, u16) = (80, 24);
/// From this width on, the table and the commits are shown side by side.
pub const TWO_PANES: u16 = 100;
const TOO_SMALL: &str = "Window too small: need 80 by 24.";

/// Rows of the status line, so that a page address fits.
const STATUS_ROWS: u16 = 2;
/// Rows of the key hints.
const HINT_ROWS: u16 = 1;
/// The table with two panes: marks 2, name 23, two counts of 4, state 14, and
/// the spaces between them.
const TABLE_WIDTH: u16 = 51;
/// The line between the panes, and the space on each side of it.
const LINE_WIDTH: u16 = 1;
const GAP_WIDTH: u16 = 1;
const MARKS_WIDTH: u16 = 2;
const NAME_WIDTH: usize = 23;
/// Where the State column starts.
const STATE_AT: u16 = 37;
/// The largest count that fits its column.
const WIDEST_COUNT: usize = 9999;

/// Rows of the right pane that a page of commits always leaves free: the title,
/// the address, a blank row, two headings and the place in the list.
const FIXED_ROWS: u16 = 6;
/// Rows left free on top of that, for a long title or address and for why a repo
/// is blocked or its fetch failed. Kept free in every repo, because the page
/// must depend on the height alone.
const SPARE_ROWS: u16 = 4;
const TITLE_ROWS: usize = 2;

/// In the table. Where this is too wide, `GITHUB_KEY` is left out.
const HINT: &str =
    "space select | a all | p pull | P push | enter commits | esc quit | o GitHub | ? help";
/// The same while repos are selected.
const HINT_SELECTED: &str =
    "space select | a all | p pull | P push | enter commits | esc clear | o GitHub | ? help";
const GITHUB_KEY: &str = "o GitHub | ";
/// In a list with a commit to open.
const HINT_IN_LIST: &str =
    "space select | p pull | P push | enter open | esc back | o GitHub | ? help";
/// In the right pane otherwise, and in one commit.
const HINT_IN_COMMITS: &str =
    "space select | a all | p pull | P push | esc back | o GitHub | ? help";
const HINT_IN_HELP: &str = "esc back";
const HINT_WITH_OUTPUT: &str =
    "space select | a all | p pull | P push | enter output | esc close | ? help";
const HINT_IN_RUN: &str = "enter commits | o GitHub | ? help | ctrl+c stop";
const HINT_IN_RUN_WITH_OUTPUT: &str = "enter output | esc close | o GitHub | ? help | ctrl+c stop";
const HINT_IN_RUN_IN_LIST: &str = "enter open | esc back | o GitHub | ? help | ctrl+c stop";
const HINT_IN_RUN_IN_PANE: &str = "esc back | o GitHub | ? help | ctrl+c stop";
const HINT_PREPARING: &str = "esc cancel";
/// In the dialog, before and after `y` counts.
const ANSWERS_UNARMED: &str = "Esc cancel";
const ANSWERS: &str = "y push | Esc cancel";

/// Rows of the dialog besides the lines at the top and the list: a blank row on
/// each side of the list, and the place in it with the keys.
const DIALOG_ROWS: u16 = 3;
/// The most rows that stay in view at the top of the dialog. If the notes need
/// more, they scroll with the list, so that nothing is left out.
const FIXED_NOTE_ROWS: usize = 8;

/// Rows of the output pane besides its text: the title, and the place in it.
const OUTPUT_ROWS: u16 = 2;
/// The most rows that one line of output takes. Git and hooks can print a line
/// of any length.
const OUTPUT_LINE_ROWS: usize = 10;
const INDENT: &str = "  ";

/// Rows of one commit besides its text: the title, and the place in it.
const COMMIT_ROWS: u16 = 2;
/// How many rows of a long line of a message are wrapped at a time.
const WRAPPED_AT_ONCE: usize = 4;
/// The letter for the kind of change, and the space after it.
const FILE_KIND_WIDTH: usize = 2;
const READING: &str = "Reading this commit.";
const UNREAD: &str = "Could not read this commit.";

/// Every key and what it does.
const KEYS: [(&str, &str); 15] = [
    ("Up, Down, j, k", "Move by line"),
    ("PgUp, PgDn", "Move by page"),
    ("g, G", "Go to the top or bottom"),
    ("Space", "Select or clear the highlighted repo"),
    ("a", "Select every repo; again to clear all"),
    ("p", "Pull the selected repos, or the highlighted one"),
    ("P", "Push, same rule, after confirmation"),
    (
        "Enter",
        "Open the repo's commits or a run's output, then one commit",
    ),
    (
        "Esc",
        "Go back, clear the selection, then quit. Never stops a run",
    ),
    ("Tab", "Switch panes when two are shown"),
    (
        "o",
        "Open on GitHub: the commit if it is there, or the repo",
    ),
    ("r", "Find repos again, fetch, refresh and re-sort"),
    ("?", "Show or close this list"),
    ("q", "Go back one level; quit from the table"),
    (
        "Ctrl+C",
        "Stop a run, again to stop git too. With no run, quit",
    ),
];
/// Where the second column of the keys starts.
const ACTION_AT: usize = 18;

/// How the screen may look.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    /// Whether to use the terminal's 16 colors. Without it none is set at all.
    pub color: bool,
}

impl Theme {
    /// From the value of `NO_COLOR`, which turns color off unless it is empty.
    pub fn new(no_color: Option<&OsStr>) -> Self {
        Self {
            color: no_color.is_none_or(OsStr::is_empty),
        }
    }

    /// Text in this color, or as it is without color.
    fn paint(self, color: Color) -> Style {
        if self.color {
            Style::new().fg(color)
        } else {
            // Not even `Color::Reset`: Crossterm turns a change of color into a
            // reset, and that would end reverse video in the middle of a row.
            Style::new()
        }
    }
}

/// What to name when there are no repos. The paths are shown as they are here,
/// so with `~` for the home folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Empty {
    /// The config file.
    pub config: PathBuf,
    /// The folders searched, each with its depth.
    pub roots: Vec<(PathBuf, u8)>,
}

/// A line of a longer text, wrapped to the pane it is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextLine {
    /// Names the repo that the lines below are about.
    Heading(String),
    /// Anything else.
    Plain(String),
}

impl TextLine {
    /// The text.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Heading(text) | Self::Plain(text) => text,
        }
    }

    fn draw(&self, theme: Theme) -> Line<'static> {
        let style = match self {
            Self::Heading(_) => theme.paint(Color::Cyan),
            Self::Plain(_) => Style::new(),
        };
        Line::styled(self.as_str().to_owned(), style)
    }
}

/// Draw the whole screen. `empty` is shown in place of the table while there
/// are no repos.
pub fn draw(frame: &mut Frame, app: &App, empty: Option<&Empty>, theme: Theme) {
    let area = frame.area();
    let buffer = frame.buffer_mut();
    if !fits(area.width, area.height) {
        show(
            buffer,
            area,
            plain(&wrap(TOO_SMALL, area.width.into(), area.height.into())),
        );
        return;
    }
    if let Overlay::Confirm {
        plan,
        scroll,
        armed,
    } = &app.overlay
    {
        draw_question(buffer, area, plan, *scroll, *armed, theme);
        return;
    }
    let parts = [
        Constraint::Fill(1),
        Constraint::Length(STATUS_ROWS),
        Constraint::Length(HINT_ROWS),
    ];
    let [body, status, hint] = Layout::vertical(parts).areas(area);

    if app.help {
        show(buffer, body, help());
    } else if let (true, Some(empty)) = (app.rows.is_empty(), empty) {
        let lines = wrap(
            &where_it_looked(empty),
            body.width.into(),
            body.height.into(),
        );
        show(buffer, body, plain(&lines));
    } else if app.shows_commit() {
        show(buffer, body, one_commit(app, body, theme));
    } else if area.width >= TWO_PANES {
        let parts = [
            Constraint::Length(TABLE_WIDTH),
            Constraint::Length(GAP_WIDTH),
            Constraint::Length(LINE_WIDTH),
            Constraint::Length(GAP_WIDTH),
            Constraint::Fill(1),
        ];
        let [left, _, line, _, right] = Layout::horizontal(parts).areas(body);
        draw_table(buffer, left, app, theme);
        show(buffer, line, line.rows().map(|_| Line::from("|")));
        show(buffer, right, right_pane(app, right, theme));
    } else {
        match app.screen {
            Screen::Repos => draw_table(buffer, body, app, theme),
            Screen::Commits | Screen::Commit => {
                show(buffer, body, right_pane(app, body, theme));
            }
        }
    }

    let mut lines = wrap(&app.status_line(), status.width.into(), STATUS_ROWS.into());
    if lines.len() < STATUS_ROWS.into() {
        lines.insert(0, String::new());
    }
    show(buffer, status, plain(&lines));
    let mut keys = hint_for(app).to_owned();
    // Only the two hints of the table can be too wide.
    if width(&keys) > hint.width.into() {
        keys = keys.replace(GITHUB_KEY, "");
    }
    show(buffer, hint, [Line::from(keys)]);
}

/// The keys that matter now.
fn hint_for(app: &App) -> &'static str {
    if app.help {
        return HINT_IN_HELP;
    }
    if app.overlay != Overlay::None {
        return HINT_PREPARING;
    }
    let lists_commits = app.screen == Screen::Commits && !app.output_open;
    if lists_commits && !app.commits().is_empty() {
        return if app.running() {
            HINT_IN_RUN_IN_LIST
        } else {
            HINT_IN_LIST
        };
    }
    match (app.screen, app.running(), app.output_open) {
        (Screen::Repos, false, false) if app.any_selected() => HINT_SELECTED,
        (Screen::Repos, false, false) => HINT,
        (Screen::Repos, false, true) => HINT_WITH_OUTPUT,
        (Screen::Commits | Screen::Commit, false, _) => HINT_IN_COMMITS,
        (Screen::Repos, true, false) => HINT_IN_RUN,
        (Screen::Repos, true, true) => HINT_IN_RUN_WITH_OUTPUT,
        (Screen::Commits | Screen::Commit, true, _) => HINT_IN_RUN_IN_PANE,
    }
}

/// Whether a window of this size can show anything.
pub fn fits(columns: u16, rows: u16) -> bool {
    columns >= MIN.0 && rows >= MIN.1
}

/// The question whether to push, as it is drawn: the lines that stay at the
/// top, and the list that scrolls below them.
fn question(plan: &PushPlan, columns: usize) -> (Vec<String>, Vec<TextLine>) {
    let whole = |text: &String| wrap(text, columns, usize::MAX);
    let mut top = whole(&plan.question());
    let notes: Vec<_> = plan.notes().iter().flat_map(whole).collect();
    let mut list = Vec::new();
    if notes.len() <= FIXED_NOTE_ROWS {
        top.extend(notes);
    } else {
        list.extend(notes.into_iter().map(TextLine::Plain));
    }
    for line in plan.lines(columns) {
        match line {
            // Whole, because it says where the commits go.
            PlanLine::Heading(line) => list.extend(whole(&line).into_iter().map(TextLine::Heading)),
            PlanLine::Commit(line) => list.push(TextLine::Plain(cut_end(&line, columns))),
        }
    }
    (top, list)
}

/// How many lines the list of the question has in this window, and how many are
/// shown at once.
pub fn plan_size(plan: &PushPlan, (columns, rows): (u16, u16)) -> (usize, usize) {
    let (top, list) = question(plan, columns.into());
    (list.len(), list_rows(rows, top.len()))
}

fn list_rows(rows: u16, top: usize) -> usize {
    usize::from(rows.saturating_sub(DIALOG_ROWS)).saturating_sub(top)
}

/// Draw the question over the whole window.
fn draw_question(
    buffer: &mut Buffer,
    area: Rect,
    plan: &PushPlan,
    scroll: usize,
    armed: bool,
    theme: Theme,
) {
    let columns = usize::from(area.width);
    let (top, list) = question(plan, columns);
    let shown = list_rows(area.height, top.len());
    let styled = |(at, text)| Line::styled(text, title(at == 0));
    let mut lines: Vec<_> = top.into_iter().enumerate().map(styled).collect();
    lines.push(Line::default());
    let in_view = list.iter().skip(scroll).take(shown);
    lines.extend(in_view.map(|line| line.draw(theme)));
    show(buffer, area, lines);

    let place = format!("Line {} of {}", scroll + 1, list.len());
    let answers = if armed { ANSWERS } else { ANSWERS_UNARMED };
    let room = columns.saturating_sub(place.len());
    let last = area.rows().next_back().unwrap_or_default();
    show(
        buffer,
        last,
        [Line::from(format!("{place}{answers:>room$}"))],
    );
}

/// How wide the output pane is in a window of this width.
pub fn output_columns(columns: u16) -> usize {
    let left = if columns >= TWO_PANES {
        TABLE_WIDTH + GAP_WIDTH + LINE_WIDTH + GAP_WIDTH
    } else {
        0
    };
    usize::from(columns - left)
}

/// How many lines of output are shown at once in a window of this height.
pub fn output_page(rows: u16) -> usize {
    let taken = STATUS_ROWS + HINT_ROWS + OUTPUT_ROWS;
    rows.saturating_sub(taken).into()
}

/// What became of one repo, with what git and its hooks printed below it.
pub fn report_lines(report: &Report, columns: usize) -> Vec<TextLine> {
    let heading = format!("{}: {}", report.repo.label, report.outcome.word());
    let mut lines = heading_lines(&heading, columns);
    let room = columns.saturating_sub(INDENT.len());
    for line in &report.output {
        let rows = wrap_start(line.as_str(), room).into_iter();
        // `wrap` gives no row for an empty line.
        let rows = rows.chain(line.as_str().is_empty().then(String::new));
        lines.extend(rows.map(|row| TextLine::Plain(format!("{INDENT}{row}"))));
    }
    lines
}

/// A heading of the output pane.
pub fn heading_lines(text: &str, columns: usize) -> Vec<TextLine> {
    let rows = wrap(text, columns, OUTPUT_LINE_ROWS).into_iter();
    rows.map(TextLine::Heading).collect()
}

/// Wrap a line of output. Only its start is looked at, because measuring all of
/// a line of a million characters for each of its rows would take seconds.
fn wrap_start(line: &str, columns: usize) -> Vec<String> {
    match line.char_indices().nth(columns * OUTPUT_LINE_ROWS) {
        Some((end, _)) => wrap(&format!("{}~", &line[..end]), columns, OUTPUT_LINE_ROWS),
        None => wrap(line, columns, OUTPUT_LINE_ROWS),
    }
}

/// How many lines of one commit are shown at once in a window of this height.
pub fn commit_page(rows: u16) -> usize {
    let taken = STATUS_ROWS + HINT_ROWS + COMMIT_ROWS;
    rows.saturating_sub(taken).into()
}

/// One commit: who wrote it and when, its whole message, and its files.
pub fn commit_lines(detail: &CommitDetail, columns: usize) -> Vec<TextLine> {
    let mut lines = wrap_whole(&format!("Author: {}", detail.author), columns);
    lines.extend(wrap_whole(&format!("Date:   {}", detail.date), columns));
    lines.push(TextLine::Plain(String::new()));
    if !detail.message.is_empty() {
        let message = detail.message.iter();
        lines.extend(message.flat_map(|line| wrap_whole(line.as_str(), columns)));
        lines.push(TextLine::Plain(String::new()));
    }
    lines.push(TextLine::Heading(format!("Files ({})", detail.files.len())));
    let files = detail.files.iter();
    lines.extend(files.map(|(kind, path)| {
        let room = columns.saturating_sub(FILE_KIND_WIDTH);
        TextLine::Plain(format!("{kind} {}", cut_middle(path.as_str(), room)))
    }));
    lines
}

/// What to show of a commit that could not be read, with git's output.
pub fn unread_commit_lines(output: &[Clean], columns: usize) -> Vec<TextLine> {
    let output = output.iter().map(Clean::as_str);
    let lines = [UNREAD].into_iter().chain(output);
    lines.flat_map(|line| wrap_whole(line, columns)).collect()
}

/// What to show of a commit until it is read.
pub fn awaited_commit_lines() -> Vec<TextLine> {
    vec![TextLine::Plain(READING.to_owned())]
}

/// Wrap a line and leave nothing out. Every character has to fit in a row.
///
/// Only a piece of it is looked at at a time, because measuring all of a line
/// of a million characters for each of its rows would take minutes.
fn wrap_whole(line: &str, columns: usize) -> Vec<TextLine> {
    if line.is_empty() {
        // `wrap` gives no row for it.
        return vec![TextLine::Plain(String::new())];
    }
    let mut lines = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        let end = rest.char_indices().nth(columns * WRAPPED_AT_ONCE);
        let piece = end.map_or(rest, |(end, _)| &rest[..end]);
        let mut rows = wrap(piece, columns, usize::MAX);
        if piece.len() < rest.len() && rows.len() > 1 {
            // The next piece may have more to put on this row.
            rows.pop();
        }
        for row in &rows {
            // `wrap` leaves out one space where it ends a row.
            let after = &rest[row.len()..];
            rest = after.strip_prefix(' ').unwrap_or(after);
        }
        lines.extend(rows.into_iter().map(TextLine::Plain));
    }
    lines
}

/// The open commit, over the whole width.
fn one_commit(app: &App, area: Rect, theme: Theme) -> Vec<Line<'static>> {
    let (Some(status), Some((_, id))) = (app.open_repo(), &app.open_commit) else {
        return Vec::new();
    };
    let columns = usize::from(area.width);
    let room = columns.saturating_sub(id.as_str().len() + INDENT.len());
    let label = cut_middle(status.repo.label.as_str(), room);
    let heading = format!("{label}{INDENT}{}", id.as_str());
    let page = usize::from(area.height.saturating_sub(COMMIT_ROWS));
    let (top, text) = (app.detail_scroll, app.detail_lines());
    let mut lines = vec![Line::styled(heading, title(true))];
    let in_view = text.iter().skip(top).take(page);
    lines.extend(in_view.map(|line| line.draw(theme)));
    lines.extend(place_below(top, page, text.len(), columns));
    lines
}

/// The output of a run while that is open, or else the highlighted repo.
fn right_pane(app: &App, area: Rect, theme: Theme) -> Vec<Line<'static>> {
    if app.output_open {
        output(app, area, theme)
    } else {
        details(app, area, theme)
    }
}

/// What became of each repo in the run.
fn output(app: &App, area: Rect, theme: Theme) -> Vec<Line<'static>> {
    let (columns, page) = (
        usize::from(area.width),
        usize::from(area.height.saturating_sub(OUTPUT_ROWS)),
    );
    let total = app.output_lines().count();
    let top = app.output_scroll;
    let mut lines = vec![Line::styled("Output", title(app.screen != Screen::Repos))];
    let in_view = app.output_lines().skip(top).take(page);
    lines.extend(in_view.map(|line| line.draw(theme)));
    lines.extend(place_below(top, page, total, columns));
    lines
}

/// The place in a text that does not fit, for the row below its page.
fn place_below(top: usize, page: usize, total: usize, columns: usize) -> Option<Line<'static>> {
    let place = format!("{}-{} of {total}", top + 1, (top + page).min(total));
    (total > page).then(|| Line::from(format!("{place:>columns$}")))
}

/// How many commits are shown at once in a window of this height, if the repo
/// has that many. The same for every repo and either number of panes.
pub fn page(height: u16) -> usize {
    let taken = STATUS_ROWS + HINT_ROWS + FIXED_ROWS + SPARE_ROWS;
    height.saturating_sub(taken).into()
}

/// Draw lines from the top of an area, cut at its edges. The style of a line
/// covers its whole row.
fn show<'a>(buffer: &mut Buffer, area: Rect, lines: impl IntoIterator<Item = Line<'a>>) {
    for (row, line) in area.rows().zip(lines) {
        buffer.set_line(row.x, row.y, &line, row.width);
        buffer.set_style(row, line.style);
    }
}

fn plain(lines: &[String]) -> impl Iterator<Item = Line<'_>> {
    lines.iter().map(|line| Line::from(line.as_str()))
}

/// The style of a pane's title.
fn title(focused: bool) -> Style {
    if focused {
        Style::new().bold()
    } else {
        Style::new()
    }
}

/// The list of keys.
fn help() -> Vec<Line<'static>> {
    let keys = KEYS.iter();
    let lines = keys.map(|(keys, action)| Line::from(format!("{keys:ACTION_AT$}{action}")));
    let heading = Line::styled("Keys", title(true));
    [heading, Line::default()]
        .into_iter()
        .chain(lines)
        .collect()
}

fn where_it_looked(empty: &Empty) -> String {
    let clean = |path: &PathBuf| Clean::new(&path.to_string_lossy());
    let roots = empty
        .roots
        .iter()
        .map(|(path, depth)| (clean(path), *depth));
    no_repos(roots, &clean(&empty.config))
}

/// Draw the heading and as many repos as fit, the highlighted one among them.
fn draw_table(buffer: &mut Buffer, area: Rect, app: &App, theme: Theme) {
    let focused = app.screen == Screen::Repos;
    let heading = status::row(NAME_HEADING, "push", "pull", "State", NAME_WIDTH);
    show(buffer, area, [Line::styled(heading, title(focused))]);

    let fitting = usize::from(area.height) - 1;
    let last_top = app.rows.len().saturating_sub(fitting);
    // In the middle where possible, so that the rows on both sides show.
    let top = app.cursor.saturating_sub(fitting / 2).min(last_top);
    for (line, (at, row)) in area
        .rows()
        .skip(1)
        .zip(app.rows.iter().enumerate().skip(top))
    {
        draw_row(buffer, line, row, at == app.cursor, focused, theme);
    }
}

/// Draw one repo of the table.
fn draw_row(
    buffer: &mut Buffer,
    line: Rect,
    row: &Row,
    current: bool,
    focused: bool,
    theme: Theme,
) {
    let status = &row.status;
    let label = cut_middle(status.repo.label.as_str(), NAME_WIDTH);
    let state = cut_end(row.state().as_str(), (line.width - STATE_AT).into());
    let push = short_count(status.push_count().unwrap_or(0));
    let pull = short_count(status.to_pull.len());
    // The name goes on top, because a name can take another number of columns
    // on the screen than its width says, and would then move the counts.
    show(
        buffer,
        line,
        [Line::from(status::row(
            "", &push, &pull, &state, NAME_WIDTH,
        ))],
    );
    let marks = [
        if current { ">" } else { " " },
        if row.selected { "*" } else { " " },
    ];
    buffer.set_string(line.x, line.y, marks.concat(), Style::new());
    buffer.set_stringn(
        line.x + MARKS_WIDTH,
        line.y,
        label,
        NAME_WIDTH,
        Style::new(),
    );
    if current && focused {
        buffer.set_style(line, Style::new().reversed());
    } else {
        let state = Rect {
            x: line.x + STATE_AT,
            width: line.width - STATE_AT,
            ..line
        };
        let style = match &row.activity {
            Some(activity) => activity_style(activity, theme),
            None => state_style(status, theme),
        };
        buffer.set_style(state, style);
    }
}

/// A count in at most 4 columns. The right pane has the exact one.
fn short_count(count: usize) -> String {
    if count <= WIDEST_COUNT {
        return count.to_string();
    }
    format!("{}k", (count / 1000).min(999))
}

/// Red for what failed, yellow for what the person has to sort out.
fn state_style(status: &RepoStatus, theme: Theme) -> Style {
    match &status.push {
        Err(Block::NotFound | Block::ReadFailed(_)) => theme.paint(Color::Red),
        Err(Block::PullOnly) | Ok(_) if status.fetch_failed.is_some() => theme.paint(Color::Red),
        Err(Block::PullOnly) | Ok(_) => Style::new(),
        Err(_) => theme.paint(Color::Yellow),
    }
}

/// The same colors for how far a repo is in a run.
fn activity_style(activity: &Activity, theme: Theme) -> Style {
    match activity {
        Activity::Finished(Outcome::PushFailed | Outcome::FetchFailed | Outcome::PullFailed) => {
            theme.paint(Color::Red)
        }
        Activity::Finished(outcome) if !outcome.is_done() => theme.paint(Color::Yellow),
        _ => Style::new(),
    }
}

/// The right pane: which repo, what is wrong with it, and its commits.
fn details(app: &App, area: Rect, theme: Theme) -> Vec<Line<'static>> {
    let Some(Row { status, .. }) = app.current() else {
        return Vec::new();
    };
    let focused = app.screen == Screen::Commits;
    let (columns, height) = (usize::from(area.width), usize::from(area.height));
    let commits = app.commits();
    let headings = headings(status);
    let shown = commits
        .len()
        .min(page(area.height + STATUS_ROWS + HINT_ROWS));
    let all_shown = shown == commits.len();

    let below = 1 + headings.len() + shown + usize::from(!all_shown);
    let mut lines = about(status, columns, height - below, focused);
    if commits.is_empty() {
        return lines;
    }
    lines.push(Line::default());
    let end = lines.len() + headings.len() + shown;
    let top = app.commit_top;
    for (at, commit) in commits.iter().enumerate().skip(top).take(shown) {
        // The first row says which list it is in, also in the middle of one.
        let heading = headings.iter().rev().find(|(start, _)| *start <= at);
        if let Some((_, text)) = heading.filter(|(start, _)| at == top || *start == at) {
            lines.push(Line::styled(text.clone(), theme.paint(Color::Cyan)));
        }
        let highlighted = focused && at == app.commit_cursor;
        lines.push(commit_line(commit, columns, highlighted, theme));
    }
    if !all_shown {
        // Always on the same row, however many headings are in view.
        lines.resize(end, Line::default());
        let last = (top + shown).min(commits.len());
        let place = format!("{}-{last} of {}", top + 1, commits.len());
        lines.push(Line::from(format!("{place:>columns$}")));
    }
    lines
}

/// The heading of each list of commits, with where it starts in `App::commits`.
fn headings(status: &RepoStatus) -> Vec<(usize, String)> {
    let own = if status.repo.may_push {
        "To push"
    } else {
        "Local only"
    };
    let (own_count, to_pull) = (status.unpushed.len(), status.to_pull.len());
    let mut headings = Vec::new();
    if own_count > 0 {
        headings.push((0, format!("{own} ({own_count})")));
    }
    if to_pull > 0 {
        headings.push((own_count, format!("To pull ({to_pull})")));
    }
    if !status.recent.is_empty() {
        headings.push((0, "Latest".to_owned()));
    }
    headings
}

/// The title, the address, and why the repo is blocked or its fetch failed, in
/// at most `rows` rows.
fn about(status: &RepoStatus, columns: usize, rows: usize, focused: bool) -> Vec<Line<'static>> {
    let mut name = status.repo.label.to_string();
    if let Some(branch) = &status.branch {
        name += &format!("  {branch}");
    }
    let remote = status.address.as_ref();
    let page = remote.and_then(|address| address.page(None));
    let mut address = page.map(|page| page.as_str().to_owned());
    if let Ok(target) = &status.push {
        let branch = Clean::new(target.remote_branch());
        name += &format!(" -> {} {branch}", target.address().label());
    } else if address.is_none() {
        // No arrow above and no page, so nothing else names the remote.
        address = remote.map(|address| address.label().to_string());
    }
    let notes = notes(status);

    let title_rows = wrap(&name, columns, TITLE_ROWS);
    let room = rows - title_rows.len() - usize::from(!notes.is_empty());
    let address_rows = wrap(&address.unwrap_or_default(), columns, room);
    let room = rows - title_rows.len() - address_rows.len();
    let title_lines = title_rows
        .into_iter()
        .map(|row| Line::styled(row, title(focused)));
    let others = address_rows
        .into_iter()
        .chain(wrap_all(&notes, columns, room));
    title_lines.chain(others.map(Line::from)).collect()
}

/// Why the repo is blocked and why its fetch failed, as far as either holds.
fn notes(status: &RepoStatus) -> Vec<String> {
    let block = status.pull.as_ref().err().or(status.push.as_ref().err());
    let block = block.map(Block::explain).unwrap_or_default();
    // Git can print empty lines, and there is no room to waste on them.
    let has_text = |line: &String| !line.trim().is_empty();
    let mut notes: Vec<_> = block
        .iter()
        .map(Clean::to_string)
        .filter(has_text)
        .collect();
    if let Some(output) = &status.fetch_failed {
        let mut output = output.iter().map(Clean::to_string).filter(has_text);
        notes.push(match output.next() {
            Some(first) => format!("The last fetch failed: {first}"),
            None => "The last fetch failed.".to_owned(),
        });
        notes.extend(output);
    }
    notes
}

/// Wrap each text. The last row ends in `~` if not everything fit.
fn wrap_all(texts: &[String], columns: usize, rows: usize) -> Vec<String> {
    let mut wrapped: Vec<String> = Vec::new();
    for text in texts {
        let left = rows - wrapped.len();
        if left == 0 {
            if let Some(last) = wrapped.last_mut().filter(|last| !last.ends_with('~')) {
                *last = cut_end(&format!("{last} ~"), columns);
            }
            break;
        }
        wrapped.extend(wrap(text, columns, left));
    }
    wrapped
}

/// One commit. Its tags stay in view beside a subject that is cut.
fn commit_line(commit: &Commit, columns: usize, highlighted: bool, theme: Theme) -> Line<'static> {
    let id = commit.id.short().to_owned();
    let room = columns - id.len() - 1;
    let tags: Vec<_> = commit.tags.iter().map(Clean::as_str).collect();
    let tags = if tags.is_empty() {
        String::new()
    } else {
        cut_end(&format!(" ({})", tags.join(", ")), room / 2)
    };
    let subject = cut_end(commit.subject.as_str(), room - width(&tags));
    if highlighted {
        // One color for the whole row.
        return Line::styled(format!("{id} {subject}{tags}"), Style::new().reversed());
    }
    Line::from(vec![
        Span::styled(id, theme.paint(Color::Yellow)),
        Span::raw(format!(" {subject}")),
        Span::styled(tags, theme.paint(Color::Green)),
    ])
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;

    use super::*;
    use crate::batch::BatchEvent;
    use crate::git::CommitId;
    use crate::remote::RemoteAddr;
    use crate::status::{Operation, sample, sample_blocked};
    use crate::tui::app::tests::{app, confirming_with, detail, finish_with, planned, press};
    use crate::tui::app::{Effect, Msg};

    const PLAIN: Theme = Theme { color: false };
    const COLOR: Theme = Theme { color: true };

    fn draw_in(app: &App, empty: Option<&Empty>, (w, h): (u16, u16), theme: Theme) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        let shown = terminal.draw(|frame| draw(frame, app, empty, theme));
        shown.unwrap().buffer.clone()
    }

    fn screen_in(app: &App, w: u16, h: u16, theme: Theme) -> Buffer {
        draw_in(app, None, (w, h), theme)
    }

    fn screen(app: &App, w: u16, h: u16) -> Buffer {
        screen_in(app, w, h, COLOR)
    }

    /// What the event loop does with the size of the window.
    fn resize(app: &mut App, w: u16, h: u16) {
        app.set_window(w, h);
    }

    /// One line of text for each row. A wide character fills two cells, and the
    /// second one reads as a space.
    fn text(buffer: &Buffer) -> String {
        let row = |y| (0..buffer.area.width).map(move |x| buffer[(x, y)].symbol());
        let rows = (0..buffer.area.height).map(|y| row(y).collect::<String>());
        rows.map(|row| row.trim_end().to_owned() + "\n").collect()
    }

    fn rows_with(buffer: &Buffer, modifier: Modifier) -> Vec<u16> {
        let has =
            |y: &u16| (0..buffer.area.width).any(|x| buffer[(x, *y)].modifier.contains(modifier));
        (0..buffer.area.height).filter(has).collect()
    }

    fn columns_with(buffer: &Buffer, modifier: Modifier) -> impl Iterator<Item = u16> {
        let has = move |x: &u16| {
            (0..buffer.area.height).any(|y| buffer[(*x, y)].modifier.contains(modifier))
        };
        (0..buffer.area.width).filter(has)
    }

    /// The text of the only row in reverse video.
    fn highlighted(buffer: &Buffer) -> String {
        let rows = rows_with(buffer, Modifier::REVERSED);
        assert_eq!(rows.len(), 1, "{}", text(buffer));
        text(buffer).lines().nth(rows[0].into()).unwrap().to_owned()
    }

    fn fetch_failed(mut status: RepoStatus, output: &[&str]) -> RepoStatus {
        status.fetch_failed = Some(output.iter().map(|line| Clean::new(line)).collect());
        status
    }

    /// Eight repos in most of the states, the first highlighted and four selected.
    fn demo() -> App {
        let mut api = sample("api", 54, 0);
        api.changed = 1;
        let subjects = [
            (0x01e3_89fc, "docs: add pinned reference files"),
            (0x0fd4_574d, "docs: vet the reference files"),
            (0x059a_c008, "docs: compare the options"),
            (0x0fdd_dd2e, "docs: check the second round"),
        ];
        for (at, commit) in api.unpushed.iter_mut().enumerate() {
            let other = (0x0a00_0000 + at, format!("feat: add part {}", 54 - at));
            let known = subjects.get(at).map(|&(id, text)| (id, text.to_owned()));
            let (id, subject) = known.unwrap_or(other);
            commit.id = CommitId::parse(&format!("{id:07x}{at:033x}")).unwrap();
            commit.subject = Clean::new(&subject);
        }
        api.unpushed[2].tags = vec![Clean::new("v0.9.2")];
        let mut mobile = sample_blocked("mobile", 1, Block::Diverged);
        mobile.to_pull = sample("mobile", 1, 2).to_pull;
        // Fixed ids, because those of `sample` may change with the compiler.
        let commits = mobile.unpushed.iter_mut().chain(&mut mobile.to_pull);
        for (at, commit) in commits.enumerate() {
            commit.id = CommitId::parse(&format!("{:07x}{at:033x}", 0x0b00_0000 + at)).unwrap();
        }
        let no_route = "fatal: unable to access 'https://github.com/example/infra/'";
        let mut app = app(&[
            api,
            sample("billing", 12, 0),
            sample("website", 5, 0),
            sample_blocked("scratch", 3, Block::NoRemote),
            mobile,
            sample("handbook", 0, 3),
            fetch_failed(sample("infra", 0, 0), &[no_route]),
            sample("notes", 0, 0),
        ]);
        press(&mut app, "Space j Space j Space j j Space g");
        app
    }

    #[test]
    fn screens() {
        for (w, h) in [(120, 30), (100, 30), (80, 24)] {
            insta::assert_snapshot!(format!("main_{w}x{h}"), text(&screen(&demo(), w, h)));
            let mut a = demo();
            press(&mut a, "Enter Down");
            insta::assert_snapshot!(format!("commits_{w}x{h}"), text(&screen(&a, w, h)));
            press(&mut a, "?");
            insta::assert_snapshot!(format!("help_{w}x{h}"), text(&screen(&a, w, h)));
        }
    }

    #[test]
    fn a_diverged_repo() {
        let mut a = demo();
        press(&mut a, "j j j j");
        insta::assert_snapshot!("diverged_100x30", text(&screen(&a, 100, 30)));
    }

    #[test]
    fn no_repos_says_where_it_looked() {
        let empty = Empty {
            config: "~/.config/outbox/config.toml".into(),
            roots: vec![("~/Work".into(), 3)],
        };
        let drawn = |app: &App| text(&draw_in(app, Some(&empty), MIN, COLOR));
        insta::assert_snapshot!("empty_80x24", drawn(&app(&[])));
        // Repos that turn up replace it.
        assert!(!drawn(&demo()).contains("Check roots"));
    }

    #[test]
    fn too_small() {
        for (w, h) in [(79, 24), (80, 23), (10, 2)] {
            let got = text(&screen(&demo(), w, h));
            assert!(
                "Window too small: need 80 by 24."
                    .starts_with(got.lines().next().unwrap().trim_end()),
                "{got}"
            );
        }
        let got = text(&screen(&demo(), 79, 24));
        assert_eq!(got.trim_end(), "Window too small: need 80 by 24.");
    }

    #[test]
    fn one_reversed_row_in_the_focused_pane() {
        let mut a = demo();
        for (keys, pane) in [("", 0..52), ("Enter", 52..120)] {
            if !keys.is_empty() {
                press(&mut a, keys);
            }
            for color in [true, false] {
                let b = screen_in(&a, 120, 30, Theme { color });
                let rows = rows_with(&b, Modifier::REVERSED);
                assert_eq!(rows.len(), 1);
                assert!(columns_with(&b, Modifier::REVERSED).all(|x| pane.contains(&x)));
                assert!(columns_with(&b, Modifier::BOLD).all(|x| pane.contains(&x)));
                assert!(columns_with(&b, Modifier::BOLD).any(|x| pane.contains(&x)));
            }
        }
    }

    #[test]
    fn no_color_sets_no_color() {
        let mut a = demo();
        for keys in ["g", "G", "Enter", "?"] {
            press(&mut a, keys);
            let b = screen_in(&a, 120, 30, PLAIN);
            let plain = |c: &ratatui::buffer::Cell| c.fg == Color::Reset && c.bg == Color::Reset;
            assert!(b.content().iter().all(plain));
            // Color adds nothing that the text does not say.
            assert_eq!(text(&b), text(&screen(&a, 120, 30)));
        }
        let b = screen(&demo(), 120, 30);
        assert!(b.content().iter().any(|c| c.fg != Color::Reset));
    }

    #[test]
    fn only_a_value_in_no_color_turns_color_off() {
        for (value, color) in [
            (None, true),
            (Some(""), true),
            (Some("1"), false),
            (Some("0"), false),
        ] {
            assert_eq!(Theme::new(value.map(OsStr::new)).color, color, "{value:?}");
        }
    }

    #[test]
    fn blocked_repos_explain_themselves() {
        let mut a = app(&[sample_blocked(
            "web",
            2,
            Block::ReadFailed(vec![Clean::new("fatal: bad object")]),
        )]);
        press(&mut a, "Enter");
        assert!(text(&screen(&a, 80, 24)).contains("fatal: bad object"));
    }

    #[test]
    fn a_failed_fetch_shows_beside_a_block() {
        let status = fetch_failed(
            sample_blocked("web", 2, Block::Diverged),
            &["", "fatal: no route", "second line"],
        );
        let got = text(&screen(&app(&[status]), 120, 30));
        for part in [
            "Merge or rebase it yourself.",
            "The last fetch failed: fatal: no route",
            "second line",
        ] {
            assert!(got.contains(part), "{part}: {got}");
        }
        let status = fetch_failed(sample("web", 0, 0), &[]);
        assert!(text(&screen(&app(&[status]), 120, 30)).contains("The last fetch failed.\n"));
    }

    #[test]
    fn headings_name_what_the_commits_are() {
        let shown = |status: RepoStatus| text(&screen(&app(&[status]), 120, 30));
        let both = shown(sample("web", 54, 3));
        assert!(
            both.contains("To push (54)") && !both.contains("To pull"),
            "{both}"
        );
        let both = shown(sample("web", 2, 3));
        assert!(
            both.contains("To push (2)") && both.contains("To pull (3)"),
            "{both}"
        );
        assert!(shown(sample("web", 0, 0)).contains("| Latest\n"));
        let own = shown(sample_blocked("web", 2, Block::PullOnly));
        assert!(
            own.contains("Local only (2)") && !own.contains("To push"),
            "{own}"
        );
        // Scrolled past the first list, the heading is that of the commits in view.
        let mut a = app(&[sample("web", 30, 40)]);
        resize(&mut a, 120, 30);
        press(&mut a, "Enter G");
        let below = text(&screen(&a, 120, 30));
        assert!(
            below.contains("To pull (40)") && !below.contains("To push ("),
            "{below}"
        );
        assert!(below.contains("54-70 of 70"), "{below}");
    }

    #[test]
    fn a_title_names_where_a_push_goes() {
        let first = |status| {
            let b = screen(&app(&[status]), 120, 30);
            let text = text(&b);
            text.lines()
                .next()
                .unwrap()
                .split_once("| ")
                .unwrap()
                .1
                .to_owned()
        };
        assert_eq!(first(sample("web", 1, 0)), "web  main -> example/web main");
        // Not where nothing would be pushed.
        assert_eq!(
            first(sample_blocked("web", 1, Block::PullOnly)),
            "web  main"
        );
        let mut detached = sample_blocked("web", 0, Block::Detached);
        detached.branch = None;
        assert_eq!(first(detached), "web");
    }

    /// Repos with much to say above their commits, and enough commits to fill
    /// any window tried.
    fn crowded() -> Vec<RepoStatus> {
        let long = "x".repeat(100);
        let output: Vec<_> = (0..200)
            .map(|n| format!("{n} {}", "word ".repeat(300)))
            .collect();
        let output: Vec<_> = output.iter().map(String::as_str).collect();
        let mut elsewhere = fetch_failed(sample_blocked(&long, 50, Block::PushElsewhere), &output);
        elsewhere.to_pull = sample(&long, 50, 50).to_pull;
        elsewhere.branch = Some(Clean::new(&long));
        let mut far = sample("api", 50, 50);
        far.branch = Some(Clean::new(&"\u{65e5}".repeat(200)));
        far.address = Some(RemoteAddr::parse(&format!(
            "https://github.com/{}/{long}",
            "o".repeat(39)
        )));
        let mut diverged = sample_blocked("web", 7, Block::Diverged);
        diverged.to_pull = sample("web", 7, 93).to_pull;
        vec![
            sample("plain", 100, 0),
            sample("both", 50, 50),
            fetch_failed(sample("late", 50, 50), &output),
            elsewhere,
            far,
            fetch_failed(diverged, &[&long, &long]),
        ]
    }

    #[test]
    fn a_page_of_commits_is_what_is_drawn() {
        for status in crowded() {
            let label = status.repo.label.to_string();
            let total = status.unpushed.len() + status.to_pull.len();
            let id = status.unpushed[0].id.short().to_owned();
            let mut a = app(&[status]);
            press(&mut a, "Enter");
            for (w, h) in [(80, 24), (99, 25), (100, 24), (120, 30), (300, 100)] {
                resize(&mut a, w, h);
                press(&mut a, "g");
                for at in (0..total).step_by(3) {
                    let b = screen(&a, w, h);
                    let text = text(&b);
                    let drawn = text.lines().filter(|line| line.contains(&id)).count();
                    assert_eq!(drawn, page(h), "{label} {w}x{h} at {at}:\n{text}");
                    let subject = format!("commit {at} of ");
                    assert!(
                        highlighted(&b).contains(&subject),
                        "{label} {w}x{h} at {at}:\n{text}"
                    );
                    let place = format!("{}-{} of {total}", a.commit_top + 1, a.commit_top + drawn);
                    assert!(text.contains(&place), "{place}:\n{text}");
                    press(&mut a, "j j j");
                }
            }
        }
    }

    #[test]
    fn every_explanation_fits_above_a_page_of_commits() {
        for block in [
            Block::InProgress(Operation::CherryPicking),
            Block::Detached,
            Block::NoRemote,
            Block::NoUpstream,
            Block::Diverged,
            Block::PushElsewhere,
            Block::PullOnly,
        ] {
            let text = text(&screen(
                &app(&[sample_blocked("web", 100, block.clone())]),
                TWO_PANES,
                24,
            ));
            let rows = text.lines().filter_map(|line| line.split_once("| "));
            let right: Vec<_> = rows.map(|(_, right)| right).collect();
            let whole = block.explain()[0].to_string();
            assert!(right.join(" ").contains(&whole), "{text}");
        }
    }

    #[test]
    fn the_longest_github_address_is_shown_whole() {
        let address = format!("https://github.com/{}/{}", "o".repeat(39), "r".repeat(100));
        let mut status = sample("web", 100, 0);
        status.address = Some(RemoteAddr::parse(&address));
        let text = text(&screen(&app(&[status]), TWO_PANES, 24));
        let rows = text.lines().filter_map(|line| line.split_once("| "));
        let right: String = rows.skip(1).take(4).map(|(_, right)| right).collect();
        assert_eq!(right, address);
    }

    #[test]
    fn a_long_error_takes_no_more_room_than_is_left() {
        let output = ["word ".repeat(3000), "second".to_owned()];
        let output: Vec<_> = output.iter().map(String::as_str).collect();
        let shown = |commits| {
            let status = fetch_failed(sample("web", commits, 0), &output);
            text(&screen(&app(&[status]), 120, 30))
        };
        let words = |text: &str| {
            text.lines()
                .filter(|line| line.contains("word word"))
                .count()
        };
        let (few, many) = (shown(2), shown(90));
        assert!(few.contains("commit 1 of web") && many.contains("commit 16 of web"));
        assert!(
            words(&few) > words(&many) && words(&many) > 0,
            "{few}{many}"
        );
        assert!(many.contains("~\n"), "{many}"); // it says that more is left out
    }

    #[test]
    fn the_highlighted_repo_is_in_view() {
        let repos: Vec<_> = (0..60)
            .map(|n| sample(&format!("repo-{n:02}"), 0, 1))
            .collect();
        for (w, h) in [(80, 24), (99, 25), (100, 24), (120, 30), (300, 100)] {
            let mut a = app(&repos);
            resize(&mut a, w, h);
            for at in 0..repos.len() {
                let row = highlighted(&screen(&a, w, h));
                assert!(
                    row.starts_with(&format!("> repo-{at:02} ")),
                    "{w}x{h}: {row}"
                );
                press(&mut a, "j");
            }
            // No empty rows at the end while others are out of view.
            let drawn = text(&screen(&a, w, h));
            let rows = drawn
                .lines()
                .filter(|line| line.get(2..7) == Some("repo-"))
                .count();
            assert_eq!(rows, repos.len().min(usize::from(h) - 4), "{drawn}");
        }
    }

    #[test]
    fn a_long_status_line_takes_two_rows() {
        let bottom = |app: &App| {
            let text = text(&screen(app, 80, 24));
            text.lines().skip(21).map(str::to_owned).collect::<Vec<_>>()
        };
        let mut a = demo();
        let normal = "4 selected: 71 commits to push, 1 repo blocked. 1 fetch failed.";
        assert_eq!(bottom(&a), ["", normal, NARROW_SELECTED]);
        // Too long for the rest of the first row, but not for a row.
        let address = format!("https://github.com/example/{}", "r".repeat(50));
        let page = RemoteAddr::parse(&address).page(None).unwrap();
        a.update(Msg::NotOpened(page));
        assert_eq!(
            bottom(&a),
            ["No browser here. Open", &address, NARROW_SELECTED]
        );
        // Too long for one row, so it uses the first one too. Nothing is lost.
        let id = sample("api", 1, 0).unpushed[0].id.clone();
        let page = RemoteAddr::parse("https://github.com/example/bootstrap-website");
        let page = page.page(Some(&id)).unwrap();
        let line = format!("No browser here. Open {}", page.as_str());
        a.update(Msg::NotOpened(page));
        let rows = bottom(&a);
        assert_eq!(
            (format!("{}{}", rows[0], rows[1]), rows[2].as_str()),
            (line, NARROW_SELECTED)
        );
    }

    #[test]
    fn the_hint_does_not_offer_enter_where_it_does_nothing() {
        let mut a = demo();
        let offers = |a: &mut App, keys, offered| {
            press(a, keys);
            let text = text(&screen(a, 80, 24));
            assert_eq!(text.lines().last(), Some(offered));
        };
        offers(&mut a, "g", NARROW_SELECTED);
        offers(&mut a, "Enter", HINT_IN_LIST);
        offers(&mut a, "Enter", HINT_IN_COMMITS);
        offers(&mut a, "?", HINT_IN_HELP);
        let mut bare = app(&[sample_blocked("api", 0, Block::NoCommits)]);
        bare.rows[0].status.recent.clear();
        offers(&mut bare, "Enter", HINT_IN_COMMITS); // there is no commit to open
    }

    #[test]
    fn help_fits_the_smallest_window() {
        let mut a = demo();
        press(&mut a, "?");
        let text = text(&screen(&a, MIN.0, MIN.1));
        for (keys, action) in KEYS {
            assert!(text.contains(action), "{action}");
            assert!(text.lines().any(|line| line.starts_with(keys)), "{keys}");
        }
    }

    #[test]
    fn odd_names_do_not_move_the_columns() {
        let labels = [
            "\u{65e5}\u{672c}\u{8a9e}".to_owned(),
            "\u{65e5}".repeat(40),
            "a\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}b\u{2764}\u{fe0f}\u{1f1ef}\u{1f1f5}"
                .to_owned(),
            // Narrower together than drawn one by one.
            "\u{644}\u{627}\u{ff8a}\u{ff9e}e\u{301}".to_owned(),
            "\u{301}".to_owned(),
            String::new(),
            "n".repeat(500),
        ];
        for label in &labels {
            let mut status = sample("web", 41, 42);
            status.repo.label = Clean::new(label);
            status.branch = Some(Clean::new(label));
            status.unpushed[0].subject = Clean::new(label);
            status.unpushed[0].tags = vec![Clean::new("v1"), Clean::new(label)];
            status.unpushed[1].subject = Clean::new(&label.repeat(20));
            status.unpushed[1].tags = vec![Clean::new("v2")];
            let mut a = app(&[status]);
            for focus in ["g", "Enter"] {
                press(&mut a, focus);
                let b = screen(&a, 100, 24);
                let cells =
                    |y, from: u16, to| (from..to).map(|x| b[(x, y)].symbol()).collect::<String>();
                assert_eq!(cells(1, 25, 39), "   41   42  on", "{label:?}");
                assert!((0..21).all(|y| b[(52, y)].symbol() == "|"), "{label:?}");
                // A tag stays in view beside a subject that is cut, except where
                // the subject is drawn wider than its width says.
                let tag_shown = text(&b).contains(" (v2)");
                assert!(tag_shown || label.contains('\u{ff9e}'), "{label:?}");
            }
            for (w, h) in [(80, 24), (120, 30)] {
                screen(&a, w, h);
            }
        }
    }

    #[test]
    fn a_count_too_wide_for_its_column_is_shortened() {
        for (count, shown) in [
            (0, "0"),
            (9999, "9999"),
            (10_999, "10k"),
            (999_999, "999k"),
            (5_000_000, "999k"),
        ] {
            assert_eq!(short_count(count), shown);
        }
    }

    #[test]
    fn any_size_draws() {
        let mut fetching = App::new();
        fetching.update(Msg::Loaded(
            vec![sample("api", 3, 0), sample("web", 0, 0)],
            Empty::default(),
        ));
        let empty = Empty {
            config: format!("/{}", "c".repeat(3000)).into(),
            roots: vec![("/\u{65e5}".into(), 0); 200],
        };
        let widths = [0, 1, 2, 10, 51, 53, 79, 80, 99, 100, 120, 300];
        let heights = [0, 1, 2, 10, 23, 24, 30, 100];
        let apps = [
            App::new(),
            app(&[]),
            fetching,
            demo(),
            app(&crowded()),
            confirming_with(&crowded()),
            demo_run(false),
            demo_run(true),
            demo_commit(),
        ];
        for mut a in apps {
            for keys in ["g", "G", "Enter", "G", "?"] {
                press(&mut a, keys);
                for (w, h) in widths.iter().flat_map(|w| heights.map(|h| (*w, h))) {
                    resize(&mut a, w, h);
                    draw_in(&a, None, (w, h), COLOR);
                    draw_in(&a, Some(&empty), (w, h), PLAIN);
                }
            }
        }
    }

    /// `demo`, after `P` and with the question answerable.
    fn demo_question() -> App {
        let mut a = demo();
        let statuses: Vec<_> = a.rows.iter().map(|row| row.status.clone()).collect();
        let effects = press(&mut a, "P");
        planned(&mut a, &effects, &statuses);
        a.arm();
        a
    }

    /// `demo`, in the middle of a run or after it.
    fn demo_run(over: bool) -> App {
        let mut a = demo_question();
        press(&mut a, "y");
        let hook = "pre-push: 3 files have no license header. They are still pushed, \
                    but add one before the next release.";
        let lines = ["pre-push: checking 54 commits", "", hook];
        finish_with(&mut a, "api", Outcome::Pushed(54), 1, &lines);
        a.update(Msg::Batch(BatchEvent::Started("/r/billing".into())));
        if over {
            let refused = ["error: failed to push some refs to 'origin'"];
            finish_with(&mut a, "billing", Outcome::PushFailed, 12, &refused);
            finish_with(&mut a, "website", Outcome::Pushed(5), 0, &[]);
            a.update(Msg::BatchDone);
        }
        a
    }

    #[test]
    fn screens_of_a_push() {
        for (w, h) in [(120, 30), (100, 30), (80, 24)] {
            let snap = |name: &str, a: &mut App| {
                resize(a, w, h);
                insta::assert_snapshot!(format!("{name}_{w}x{h}"), text(&screen(a, w, h)));
            };
            snap("question", &mut demo_question());
            snap("running", &mut demo_run(false));
            snap("after_run", &mut demo_run(true));
            let mut a = demo_run(true);
            press(&mut a, "Enter");
            snap("output", &mut a);
        }
    }

    #[test]
    fn the_confirmation_scrolls_under_its_fixed_lines() {
        let big = sample("a", 40, 0);
        let mut a = confirming_with(&[big.clone(), sample_blocked("d", 1, Block::Diverged)]);
        let id = |n: usize| big.unpushed[n].id.as_str()[..7].to_owned();
        let subject = |n: usize| format!("{} commit {n} of a", id(n));
        let mut top = 0;
        for (keys, moves) in [("", false), ("PgDn", true), ("G", true)] {
            if !keys.is_empty() {
                press(&mut a, keys);
            }
            let seen = text(&screen(&a, 80, 24));
            let Overlay::Confirm { scroll, .. } = &a.overlay else {
                panic!()
            };
            assert_eq!(*scroll > top, moves, "{keys}");
            top = *scroll;
            for fixed in [
                "Push 40 commits from 1 repo?",
                "Skipping d: diverged",
                &format!("Line {} of 41", top + 1),
            ] {
                assert!(seen.contains(fixed), "{keys}: {fixed}\n{seen}");
            }
            // Line 1 is the repo's heading.
            assert_eq!(seen.contains(&subject(0)), top <= 1, "{keys}");
            assert_eq!(seen.contains(&subject(39)), keys == "G", "{keys}");
        }
        // Another size keeps the page full.
        resize(&mut a, 80, 60);
        assert!(text(&screen(&a, 80, 60)).contains("Line 1 of 41"));
    }

    #[test]
    fn the_question_says_when_y_counts() {
        let mut a = demo_question();
        let last = |a: &App| {
            let text = text(&screen(a, 80, 24));
            text.lines().last().unwrap().to_owned()
        };
        assert!(last(&a).ends_with("  y push | Esc cancel"));
        resize(&mut a, 79, 24);
        let small = text(&screen(&a, 79, 24));
        assert_eq!(small.trim_end(), TOO_SMALL);
        resize(&mut a, 80, 24);
        let last = last(&a);
        assert!(
            last.ends_with("  Esc cancel") && !last.contains("push"),
            "{last}"
        );
    }

    fn scroll_of(app: &App) -> usize {
        match &app.overlay {
            Overlay::Confirm { scroll, .. } => *scroll,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_question_leaves_nothing_out() {
        // Every line of the question, from the top to the end of its list.
        let whole = |statuses: &[RepoStatus]| {
            let mut a = confirming_with(statuses);
            resize(&mut a, 80, 24);
            let mut seen = Vec::new();
            loop {
                let screen = text(&screen(&a, 80, 24));
                assert!(screen.starts_with("Push "), "{screen}");
                assert!(screen.contains("Line ") && screen.contains("y push"));
                seen.extend(screen.lines().map(str::to_owned));
                let before = scroll_of(&a);
                press(&mut a, "j");
                if scroll_of(&a) == before {
                    return seen;
                }
            }
        };
        // Names as long as GitHub allows, and a long branch.
        let (owner, name) = ("o".repeat(39), "r".repeat(100));
        let mut far = sample("api", 2, 0);
        far.push = Ok(far.push.unwrap().sent_to(
            &format!("https://github.com/{owner}/{name}"),
            &"b".repeat(200),
        ));
        let long = "word ".repeat(100);
        far.unpushed[0].subject = Clean::new(&long);
        far.unpushed[1].subject = Clean::new(&"\u{65e5}".repeat(100));
        let seen = whole(&[far]);
        let joined = seen.concat();
        for part in [
            format!("{owner}/{name}"),
            "b".repeat(200),
            "2 commits".to_owned(),
        ] {
            assert!(joined.contains(&part), "{part}: {seen:#?}");
        }
        // A subject is cut, and says so.
        let cut = seen.iter().filter(|line| line.ends_with('~')).count();
        assert!(cut >= 2, "{seen:#?}");
        // More notes than fit at the top.
        let mut statuses = vec![sample("api", 3, 0)];
        for n in 0..20 {
            let away = sample(&format!("away{n}"), 1, 0);
            statuses.push(fetch_failed(away, &["fatal: no route"]));
        }
        statuses[0].unpushed[0].tags = (0..200).map(|n| Clean::new(&format!("v{n}"))).collect();
        for n in 0..30 {
            statuses.push(sample_blocked(&format!("web{n}"), 1, Block::NoUpstream));
        }
        let seen = whole(&statuses).join("\n");
        for n in 0..20 {
            assert!(
                seen.contains(&format!("Could not fetch away{n}, ")),
                "{seen}"
            );
        }
        for n in 0..30 {
            assert!(
                seen.contains(&format!("Skipping web{n}: no upstream")),
                "{seen}"
            );
        }
        assert!(
            seen.contains("v199") && seen.contains("commit 2 of api"),
            "{seen}"
        );
    }

    #[test]
    fn a_failed_fetch_is_in_sight_when_the_question_opens() {
        let no_route = "fatal: unable to access 'https://github.com/example/api/': Could not \
                        resolve host: github.com";
        let api = fetch_failed(sample("api", 40, 0), &[no_route]);
        let warning = format!("Could not fetch api, so this list may be out of date: {no_route}");
        for (w, h) in [(120, 30), (100, 30), (80, 24)] {
            let mut a = confirming_with(std::slice::from_ref(&api));
            resize(&mut a, w, h);
            let seen = text(&screen(&a, w, h));
            // Wrapped, and with nothing left out.
            let joined = seen.lines().collect::<Vec<_>>().join(" ");
            assert!(joined.contains(&warning), "{seen}");
            // It takes its room from the list, which still scrolls to its end.
            press(&mut a, "G");
            let end = text(&screen(&a, w, h));
            let joined = end.lines().collect::<Vec<_>>().join(" ");
            assert!(joined.contains(&warning), "{end}");
            assert!(end.contains("commit 39 of api"), "{end}");
        }
    }

    #[test]
    fn output_of_any_kind_stays_in_its_pane() {
        let mut lines = vec![
            "\x1b[31mred\x1b[0m\x1b[2J \u{202e}txt".to_owned(),
            "x".repeat(1_000_000),
            "\u{65e5}".repeat(200),
            "\u{301}".repeat(5000),
            String::new(),
        ];
        lines.extend((0..5000).map(|n| format!("line {n} {}", "word ".repeat(30))));
        let lines: Vec<_> = lines.iter().map(String::as_str).collect();
        let mut a = confirming_with(&[sample("api", 1, 0), sample("web", 1, 0)]);
        resize(&mut a, 100, 30);
        press(&mut a, "y");
        finish_with(&mut a, "api", Outcome::PushFailed, 1, &lines);
        for (w, h) in [(100, 30), (80, 24), (300, 100)] {
            resize(&mut a, w, h);
            press(&mut a, "Enter g");
            let first = screen(&a, w, h);
            let seen = text(&first);
            assert!(seen.contains("api: push failed"), "{seen}");
            assert!(seen.contains("  [31mred[0m[2J txt"), "{seen}");
            assert!(seen.contains("xxx~\n"), "{seen}"); // it says that it was cut
            if w >= TWO_PANES {
                let bar = TABLE_WIDTH + GAP_WIDTH;
                assert!(
                    (0..h - 3).all(|y| first[(bar, y)].symbol() == "|"),
                    "{seen}"
                );
            }
            // Every row can be reached.
            press(&mut a, "G");
            let seen = text(&screen(&a, w, h));
            assert!(
                seen.contains("line 4999") && seen.contains("web: waiting"),
                "{seen}"
            );
            press(&mut a, "Esc");
        }
    }

    #[test]
    fn the_hints_offer_what_works() {
        let hint = |a: &App| {
            let text = text(&screen(a, 80, 24));
            text.lines().last().unwrap().to_owned()
        };
        let mut a = demo();
        press(&mut a, "P");
        assert_eq!(hint(&a), HINT_PREPARING);
        let mut a = demo_run(false);
        for (keys, want) in [
            ("g", HINT_IN_RUN_WITH_OUTPUT),
            ("Enter", HINT_IN_RUN_IN_PANE),
            ("?", HINT_IN_HELP),
            ("Esc", HINT_IN_RUN_IN_PANE),
            ("Esc", HINT_IN_RUN_WITH_OUTPUT),
            ("Esc", HINT_IN_RUN),
            ("Enter", HINT_IN_RUN_IN_LIST),
            ("Enter", HINT_IN_RUN_IN_PANE), // one commit
        ] {
            press(&mut a, keys);
            assert_eq!(hint(&a), want, "{keys}");
        }
        let mut a = demo_run(true);
        for (keys, want) in [
            ("g", HINT_WITH_OUTPUT),
            ("Enter", HINT_IN_COMMITS),
            ("Esc", HINT_WITH_OUTPUT),
            ("Esc", NARROW_SELECTED),
            ("Esc", NARROW),
        ] {
            press(&mut a, keys);
            assert_eq!(hint(&a), want, "{keys}");
        }
    }

    /// The hints of the table in the smallest window.
    const NARROW: &str =
        "space select | a all | p pull | P push | enter commits | esc quit | ? help";
    const NARROW_SELECTED: &str =
        "space select | a all | p pull | P push | enter commits | esc clear | ? help";

    #[test]
    fn the_hint_names_the_github_key_from_the_width_where_it_fits() {
        for (keys, full, fits_at, narrow) in [
            (
                "g",
                "space select | a all | p pull | P push | enter commits | esc quit | o GitHub | ? help",
                85,
                NARROW,
            ),
            (
                "a",
                "space select | a all | p pull | P push | enter commits | esc clear | o GitHub | ? help",
                86,
                NARROW_SELECTED,
            ),
        ] {
            let mut a = app(&[sample("api", 1, 0)]);
            press(&mut a, keys);
            for (w, want) in [
                (MIN.0, narrow),
                (fits_at - 1, narrow),
                (fits_at, full),
                (120, full),
            ] {
                let text = text(&screen(&a, w, 24));
                assert_eq!(text.lines().last(), Some(want), "{w}");
            }
        }
    }

    #[test]
    fn the_hint_of_the_main_screen_says_what_esc_does() {
        let selected = || {
            let mut a = demo();
            press(&mut a, "a");
            a
        };
        let closed = || {
            let mut a = demo_run(false);
            press(&mut a, "Esc");
            a
        };
        let states: [(&str, &dyn Fn() -> App, &str); 6] = [
            (
                "nothing selected",
                &|| app(&[sample("api", 1, 0)]),
                "esc quit",
            ),
            ("no repos", &|| app(&[]), "esc quit"),
            ("selected", &selected, "esc clear"),
            ("output", &|| demo_run(true), "esc close"),
            ("run with output", &|| demo_run(false), "esc close"),
            ("run", &closed, ""),
        ];
        for (name, start, want) in states {
            // Without and with room for every key.
            for w in [MIN.0, 120] {
                let mut a = start();
                resize(&mut a, w, 24);
                let text = text(&screen(&a, w, 24));
                let hint = text.lines().last().unwrap();
                let end = if a.running() { "ctrl+c stop" } else { "? help" };
                assert!(hint.ends_with(end), "{name}, {w}: {hint}"); // not cut off
                let mut parts = hint.split(" | ");
                let esc = parts.find(|part| part.starts_with("esc"));
                assert_eq!(esc.unwrap_or_default(), want, "{name}, {w}");
                let state = |a: &App| (a.output_open, a.any_selected());
                let before = state(&a);
                let quits = press(&mut a, "Esc") == [Effect::Quit];
                let does = match (quits, before, state(&a)) {
                    (true, _, _) => "esc quit",
                    (_, (true, _), (false, _)) => "esc close",
                    (_, (_, true), (_, false)) => "esc clear",
                    _ => "",
                };
                assert_eq!(does, want, "{name}, {w}");
            }
        }
    }

    #[test]
    fn a_run_colors_what_did_not_work() {
        let a = demo_run(true);
        let b = screen(&a, 120, 30);
        assert_eq!(b[(STATE_AT, 2)].fg, Color::Red); // billing
        assert_eq!(b[(STATE_AT, 3)].fg, Color::Reset); // website
        // The table keeps the focus.
        assert!(highlighted(&b).starts_with(">"));
        assert!(!rows_with(&b, Modifier::BOLD).is_empty());
        assert!(columns_with(&b, Modifier::BOLD).all(|x| x < TABLE_WIDTH));
        let mut a = demo_run(true);
        press(&mut a, "Enter");
        let b = screen(&a, 120, 30);
        assert!(columns_with(&b, Modifier::BOLD).all(|x| x > TABLE_WIDTH));
        assert!(rows_with(&b, Modifier::BOLD) == [0]);
        let plain = |c: &ratatui::buffer::Cell| c.fg == Color::Reset && c.bg == Color::Reset;
        for a in [a, demo_question()] {
            assert!(screen_in(&a, 120, 30, PLAIN).content().iter().all(plain));
        }
    }
    /// `demo`, with the first commit open. Its message and its files are long.
    fn demo_commit() -> App {
        let mut a = demo();
        resize(&mut a, 80, 24);
        let effects = press(&mut a, "Enter Enter");
        let [Effect::ReadCommit { repo, id }] = &effects[..] else {
            panic!("{effects:?}")
        };
        let mut detail = detail(id, 30);
        detail.message = [
            "docs: add pinned reference files",
            "",
            "The files were read from the network each time, which failed whenever the network \
             was down, and nobody noticed that they had changed. Now they are kept here.",
            "",
            "Assisted-by: a tool",
        ]
        .map(Clean::new)
        .to_vec();
        detail.files[1] = ('R', Clean::new("docs/old.md -> docs/reference/new.md"));
        let deep = format!("{}/last.md", ["deep/folder"; 15].join("/"));
        detail.files[2] = ('A', Clean::new(&deep));
        let (repo, id) = (repo.path.clone(), id.clone());
        a.update(Msg::Detail {
            repo,
            id,
            detail: Ok(detail),
        });
        a
    }

    #[test]
    fn screens_of_a_commit() {
        for (w, h) in [(120, 30), (100, 30), (80, 24)] {
            let mut a = demo_commit();
            resize(&mut a, w, h);
            insta::assert_snapshot!(format!("commit_{w}x{h}"), text(&screen(&a, w, h)));
            press(&mut a, "G");
            insta::assert_snapshot!(format!("commit_end_{w}x{h}"), text(&screen(&a, w, h)));
        }
    }

    #[test]
    fn a_commit_that_is_not_there_yet_or_cannot_be_read() {
        let mut a = demo();
        let effects = press(&mut a, "Enter Enter");
        let [Effect::ReadCommit { repo, id }] = &effects[..] else {
            panic!("{effects:?}")
        };
        let title = format!("api  {}\n", id.as_str());
        for (w, h) in [(120, 30), (80, 24)] {
            resize(&mut a, w, h);
            let waiting = text(&screen(&a, w, h));
            assert!(waiting.starts_with(&title) && waiting.contains("\nReading this commit.\n"));
        }
        let (repo, id) = (repo.path.clone(), id.clone());
        let detail = Err(vec![Clean::new("fatal: bad object"), Clean::new("more")]);
        a.update(Msg::Detail { repo, id, detail });
        let failed = text(&screen(&a, 80, 24));
        assert!(failed.starts_with(&title));
        assert!(
            failed.contains("\nCould not read this commit.\nfatal: bad object\nmore\n"),
            "{failed}"
        );
        assert!(!failed.contains("Reading"));
    }

    #[test]
    fn nothing_of_a_commit_is_out_of_reach() {
        const LONG: usize = 200_000;
        let mut a = demo();
        let effects = press(&mut a, "Enter Enter");
        let [Effect::ReadCommit { repo, id }] = &effects[..] else {
            panic!("{effects:?}")
        };
        let mut long = detail(id, 5000);
        let words: Vec<_> = (0..2000).map(|n| format!("word{n}")).collect();
        long.author = Clean::new(&"n".repeat(300));
        long.message = vec![
            Clean::new(&"x".repeat(LONG)),
            Clean::new(&words.join(" ")),
            Clean::new(&"\u{65e5}".repeat(2000)),
            Clean::new(&"\u{301}".repeat(5000)),
        ];
        let (repo, id) = (repo.path.clone(), id.clone());
        a.update(Msg::Detail {
            repo,
            id,
            detail: Ok(long),
        });
        for (w, h) in [(80, 24), (100, 30), (300, 100)] {
            resize(&mut a, w, h);
            let lines: Vec<_> = a.detail_lines().iter().map(TextLine::as_str).collect();
            assert!(lines.iter().all(|line| width(line) <= w.into()));
            let whole = lines.concat();
            assert_eq!(whole.matches('x').count(), LONG);
            assert_eq!(whole.matches('\u{65e5}').count(), 2000);
            assert_eq!(whole.matches('\u{301}').count(), 5000);
            let all_words = lines.join(" ");
            assert!(words.iter().all(|word| all_words.contains(word)));
            press(&mut a, "G");
            let end = text(&screen(&a, w, h));
            assert!(end.contains("M src/4999.rs\n"), "{end}");
            let total = a.detail_lines().len();
            assert!(end.contains(&format!("-{total} of {total}\n")), "{end}");
        }
    }

    #[test]
    fn an_empty_commit_says_that_it_changed_no_file() {
        let mut a = app(&[sample("api", 1, 0)]);
        let effects = press(&mut a, "Enter Enter");
        let [Effect::ReadCommit { repo, id }] = &effects[..] else {
            panic!("{effects:?}")
        };
        let mut none = detail(id, 0);
        none.message.clear();
        let (repo, id) = (repo.path.clone(), id.clone());
        a.update(Msg::Detail {
            repo,
            id,
            detail: Ok(none),
        });
        let lines: Vec<_> = a.detail_lines().iter().map(TextLine::as_str).collect();
        assert_eq!(
            lines,
            [
                "Author: Example",
                "Date:   2026-12-28 10:00:00 +0100",
                "",
                "Files (0)"
            ]
        );
    }

    #[test]
    fn what_opens_over_a_commit_covers_it() {
        let mut a = demo_commit();
        resize(&mut a, 120, 30);
        let commit = text(&screen(&a, 120, 30));
        assert!(!commit.contains("Repo ") && !commit.contains(" | \n"));
        press(&mut a, "?");
        assert!(text(&screen(&a, 120, 30)).starts_with("Keys\n"));
        press(&mut a, "?");
        let statuses: Vec<_> = a.rows.iter().map(|row| row.status.clone()).collect();
        let effects = press(&mut a, "P");
        assert_eq!(
            text(&screen(&a, 120, 30)).lines().next(),
            commit.lines().next()
        );
        planned(&mut a, &effects, &statuses);
        assert!(text(&screen(&a, 120, 30)).starts_with("Push "));
        a.arm();
        press(&mut a, "y");
        let output = text(&screen(&a, 120, 30));
        assert!(
            output.contains("| Output\n") && output.contains("Repo "),
            "{output}"
        );
        resize(&mut a, 80, 24);
        assert!(text(&screen(&a, 80, 24)).starts_with("Output\n"));
        press(&mut a, "Esc");
        resize(&mut a, 120, 30);
        let again = text(&screen(&a, 120, 30));
        assert_eq!(again.lines().next(), commit.lines().next());
    }
}
