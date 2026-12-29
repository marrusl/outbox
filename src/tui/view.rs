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

use crate::cli::{NAME_HEADING, no_repos};
use crate::status::{self, Block, Commit, RepoStatus};
use crate::text::{Clean, cut_end, cut_middle, width, wrap};
use crate::tui::app::{App, Row, Screen};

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

const HINT: &str = "space select | a all | p pull | P push | enter commits | o GitHub | ? help";
const HINT_IN_COMMITS: &str =
    "space select | a all | p pull | P push | esc back | o GitHub | ? help";
const HINT_IN_HELP: &str = "esc back";

/// Every key and what it does.
const KEYS: [(&str, &str); 15] = [
    ("Up, Down, j, k", "Move by line"),
    ("PgUp, PgDn", "Move by page"),
    ("g, G", "Go to the top or bottom"),
    ("Space", "Select or clear the highlighted repo"),
    ("a", "Select every repo; again to clear all"),
    ("p", "Pull the selected repos, or the highlighted one"),
    ("P", "Push, same rule, after confirmation"),
    ("Enter", "Show the highlighted repo's commits"),
    (
        "Esc",
        "Go back one step, or clear the selection. Never quits",
    ),
    ("Tab", "Switch panes when two are shown"),
    (
        "o",
        "Open on GitHub: the commit if it is there, or the repo",
    ),
    ("r", "Find repos again, fetch, refresh and re-sort"),
    ("?", "Show or close this list"),
    ("q", "Go back one level; quit from the table"),
    ("Ctrl+C", "Quit"),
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
#[derive(Clone, Debug, Default)]
pub struct Empty {
    /// The config file.
    pub config: PathBuf,
    /// The folders searched, each with its depth.
    pub roots: Vec<(PathBuf, u8)>,
}

/// Draw the whole screen. `empty` is shown in place of the table while there
/// are no repos.
pub fn draw(frame: &mut Frame, app: &App, empty: Option<&Empty>, theme: Theme) {
    let area = frame.area();
    let buffer = frame.buffer_mut();
    if area.width < MIN.0 || area.height < MIN.1 {
        show(
            buffer,
            area,
            plain(&wrap(TOO_SMALL, area.width.into(), area.height.into())),
        );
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
        show(buffer, right, details(app, right, theme));
    } else {
        match app.screen {
            Screen::Repos => draw_table(buffer, body, app, theme),
            Screen::Commits => show(buffer, body, details(app, body, theme)),
        }
    }

    let mut lines = wrap(&app.status_line(), status.width.into(), STATUS_ROWS.into());
    if lines.len() < STATUS_ROWS.into() {
        lines.insert(0, String::new());
    }
    show(buffer, status, plain(&lines));
    let keys = match app.screen {
        _ if app.help => HINT_IN_HELP,
        Screen::Repos => HINT,
        Screen::Commits => HINT_IN_COMMITS,
    };
    show(buffer, hint, [Line::from(keys)]);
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
    let state = cut_end(status.state().as_str(), (line.width - STATE_AT).into());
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
        buffer.set_style(state, state_style(status, theme));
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
    use crate::git::CommitId;
    use crate::remote::RemoteAddr;
    use crate::status::{Operation, sample, sample_blocked};
    use crate::tui::app::Msg;
    use crate::tui::app::tests::{app, press};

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
        app.set_layout(w >= TWO_PANES, page(h));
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
        assert_eq!(bottom(&a), ["", normal, HINT]);
        // Too long for the rest of the first row, but not for a row.
        let address = format!("https://github.com/example/{}", "r".repeat(50));
        let page = RemoteAddr::parse(&address).page(None).unwrap();
        a.update(Msg::NotOpened(page));
        assert_eq!(bottom(&a), ["No browser here. Open", &address, HINT]);
        // Too long for one row, so it uses the first one too. Nothing is lost.
        let id = sample("api", 1, 0).unpushed[0].id.clone();
        let page = RemoteAddr::parse("https://github.com/example/bootstrap-website");
        let page = page.page(Some(&id)).unwrap();
        let line = format!("No browser here. Open {}", page.as_str());
        a.update(Msg::NotOpened(page));
        let rows = bottom(&a);
        assert_eq!(
            (format!("{}{}", rows[0], rows[1]), rows[2].as_str()),
            (line, HINT)
        );
    }

    #[test]
    fn the_hint_does_not_offer_enter_where_it_does_nothing() {
        let mut a = demo();
        for (keys, offered) in [("g", HINT), ("Enter", HINT_IN_COMMITS), ("?", HINT_IN_HELP)] {
            press(&mut a, keys);
            let text = text(&screen(&a, 80, 24));
            assert_eq!(text.lines().last(), Some(offered));
        }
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
        for mut a in [App::new(), app(&[]), fetching, demo(), app(&crowded())] {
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
}
