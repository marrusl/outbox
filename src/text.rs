//! Text from repos, hooks and git, made safe to print.

use unicode_width::UnicodeWidthStr;

/// What follows the scheme in an address. A login comes right after it.
const AFTER_SCHEME: &str = "://";
/// Stands for part of an address that may hold a password.
pub(crate) const HIDDEN: &str = "***";
/// Stands where `cut_end` or `cut_middle` left something out.
const CUT_MARK: &str = "~";

/// One line of text that is safe to print.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Clean(String);

impl Clean {
    /// Clean one line. Newlines and tabs become spaces.
    pub fn new(raw: &str) -> Self {
        let visible: String = raw
            .chars()
            .map(|c| if matches!(c, '\n' | '\t') { ' ' } else { c })
            .filter(|&c| !c.is_control() && !changes_direction(c))
            .collect();
        // Only now, so that a removed character cannot hide a login.
        Self(without_logins(&visible))
    }

    /// Split git or hook output into clean lines.
    pub fn lines(raw: &[u8]) -> Vec<Clean> {
        String::from_utf8_lossy(raw)
            .lines()
            .map(Self::new)
            .collect()
    }

    /// The cleaned text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Clean {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether this is a mark that reorders the text around it.
fn changes_direction(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// The line without the logins in its addresses: after `://`, everything up to
/// the last `@` that comes before the next `/` or space.
///
/// Some text before that `@` means the host after it cannot be trusted. A `?`
/// or `#` is either part of a password or the start of a query that holds an
/// `@`, and the two cannot be told apart. Git decodes `%` before it splits an
/// address, so it may connect to another host. Then everything up to the `/` or
/// space becomes `***`, which shows no password and no wrong host.
fn without_logins(line: &str) -> String {
    let mut kept = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find(AFTER_SCHEME) {
        let (before, after) = rest.split_at(at + AFTER_SCHEME.len());
        kept.push_str(before);
        let host_end = after.find(['/', ' ']).unwrap_or(after.len());
        // The last one, because a password may hold an `@` of its own.
        rest = match after[..host_end].rfind('@') {
            Some(login_end) if after[..login_end].contains(['?', '#', '%']) => {
                kept.push_str(HIDDEN);
                &after[host_end..]
            }
            Some(login_end) => &after[login_end + 1..],
            None => after,
        };
    }
    kept.push_str(rest);
    kept
}

/// Width in terminal columns.
pub fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Cut to `max` columns, ending in `~` if anything was lost.
pub fn cut_end(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    format!("{}{CUT_MARK}", start_within(text, max - width(CUT_MARK)))
}

/// Cut to `max` columns, with `~` in the middle if anything was lost.
pub fn cut_middle(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let room = max - width(CUT_MARK);
    let start = start_within(text, room.div_ceil(2));
    // Whatever the start could not use, the end gets.
    let end = end_within(text, room - width(start));
    format!("{start}{CUT_MARK}{end}")
}

/// Break into at most `rows` lines of `max` columns, at spaces where that
/// works. A word too long for a line of its own starts on the current one. The
/// last line ends in `~` if anything was lost.
pub fn wrap(text: &str, max: usize, rows: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut rest = text;
    while max > 0 && !rest.is_empty() && lines.len() < rows {
        let fitting = start_within(rest, max);
        if fitting.is_empty() || lines.len() + 1 == rows || width(rest) <= max {
            lines.push(cut_end(rest, max));
            break;
        }
        let end = line_end(rest, fitting.len(), max);
        lines.push(rest[..end].to_owned());
        rest = rest[end..].strip_prefix(' ').unwrap_or(&rest[end..]);
    }
    lines
}

/// Where to end a line when `fitting` bytes of `text` fit in it.
fn line_end(text: &str, fitting: usize, max: usize) -> usize {
    if text[fitting..].starts_with(' ') {
        return fitting;
    }
    let Some(space) = text[..fitting].rfind(' ') else {
        return fitting;
    };
    let word = text[space + 1..].split(' ').next().unwrap_or_default();
    let only_spaces = text[..space].trim().is_empty();
    if only_spaces || width(word) > max {
        fitting
    } else {
        space
    }
}

/// The start of `text`, as much of it as fits in `max` columns.
fn start_within(text: &str, max: usize) -> &str {
    let cuts = char_cuts(text);
    let chars = cuts.len() - 1;
    &text[..cuts[most_that_fit(chars, |taken| width(&text[..cuts[taken]]) <= max)]]
}

/// The end of `text`, as much of it as fits in `max` columns.
fn end_within(text: &str, max: usize) -> &str {
    let cuts = char_cuts(text);
    let chars = cuts.len() - 1;
    let taken = most_that_fit(chars, |taken| width(&text[cuts[chars - taken]..]) <= max);
    &text[cuts[chars - taken]..]
}

/// Every place `text` can be cut without splitting a character, both ends
/// included.
fn char_cuts(text: &str) -> Vec<usize> {
    let starts = text.char_indices().map(|(at, _)| at);
    starts.chain([text.len()]).collect()
}

/// A count of characters below `chars` that `fits` accepted, or none.
///
/// A binary search, so that a very long line stays quick. Each candidate is
/// measured whole: characters together can be wider or narrower than the sum of
/// their widths. So a longer cut than the one found may also fit, but the one
/// found was measured and does.
fn most_that_fit(chars: usize, fits: impl Fn(usize) -> bool) -> usize {
    let (mut fitting, mut too_many) = (0, chars);
    while fitting + 1 < too_many {
        let middle = fitting.midpoint(too_many);
        if fits(middle) {
            fitting = middle;
        } else {
            too_many = middle;
        }
    }
    fitting
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_what_could_fool_a_terminal() {
        for (raw, want) in [
            ("fix\x1b[31m red", "fix[31m red"),
            ("a\u{9b}31mb", "a31mb"),
            ("tab\there\nnext", "tab here next"),
            (
                "evil\u{202e}txt\u{2066}x\u{2069}\u{200f}\u{061c}",
                "eviltxtx",
            ),
            ("caf\u{e9} \u{65e5}\u{672c}", "caf\u{e9} \u{65e5}\u{672c}"),
            (
                "to https://me:tok3n@github.com/example/api",
                "to https://github.com/example/api",
            ),
            (
                "https://tok3n@host/x and ssh://git@host/y",
                "https://host/x and ssh://host/y",
            ),
            (
                "mail a@b.c about https://host/x@y",
                "mail a@b.c about https://host/x@y",
            ),
            // A login split by characters that are removed.
            ("https:/\x07/tok3n@host/x", "https://host/x"),
            ("https:\u{200e}//tok\x00en@host/x", "https://host/x"),
            ("https://me:tok\u{202e}3n\r@host", "https://host"),
            // An `@` inside the password.
            ("https://me:p@ss@host/x", "https://host/x"),
            // Any scheme, in any case, with or without a path.
            ("HTTPS://tok3n@host/x", "HTTPS://host/x"),
            (
                "'https://a@one' 'https://b@two' git+ssh://c@three",
                "'https://one' 'https://two' git+ssh://three",
            ),
            ("https://https://tok3n@host/x", "https://https://host/x"),
            ("ssh://a@one://b@two", "ssh://one://two"),
        ] {
            assert_eq!(Clean::new(raw).as_str(), want, "{raw:?}");
        }
    }

    #[test]
    fn hides_what_may_be_a_password() {
        let wrong: Vec<_> = [
            // A raw `?` or `#` in a password.
            ("https://me:p?ss@host/x", "https://***/x"),
            ("https://me:p#ss@host/x", "https://***/x"),
            ("to https://me:p?ss@host now", "to https://*** now"),
            // A query or a fragment with an `@`, which reads the same way.
            ("https://host?mail=a@b", "https://***"),
            ("https://host#a@b", "https://***"),
            // Git decodes `%` first, so the host after the `@` may not be its host.
            (
                "ssh://example.com%2F@github.com/example/api",
                "ssh://***/example/api",
            ),
            ("https://me:p%40ss@host/x", "https://***/x"),
            // No `@`, so no login.
            ("https://host?page=2", "https://host?page=2"),
            ("https://host#top", "https://host#top"),
            // A slash first puts the `@` in the path.
            ("https://host/x?mail=a@b", "https://host/x?mail=a@b"),
        ]
        .into_iter()
        .map(|(raw, want)| (raw, Clean::new(raw).0, want))
        .filter(|(_, got, want)| got != want)
        .collect();
        assert!(wrong.is_empty(), "(raw, got, want): {wrong:#?}");
    }

    #[test]
    fn splits_output_into_lines() {
        let got = Clean::lines(b"one\r\n\ntwo \xff\n");
        let got: Vec<_> = got.iter().map(Clean::as_str).collect();
        assert_eq!(got, ["one", "", "two \u{fffd}"]);
    }

    #[test]
    fn cuts_by_columns_not_characters() {
        assert_eq!(cut_end("subject line", 8), "subject~");
        assert_eq!(cut_end("short", 8), "short");
        assert_eq!(cut_middle("bootstrap-website", 9), "boot~site");
        assert_eq!(cut_end("\u{65e5}\u{672c}\u{8a9e}", 4), "\u{65e5}~");
        assert!(width(&cut_middle("\u{65e5}\u{672c}\u{8a9e}\u{65e5}\u{672c}", 6)) <= 6);
    }

    #[test]
    fn wraps_at_spaces() {
        for (text, max, rows, want) in [
            ("", 5, 3, &[][..]),
            ("one two", 7, 3, &["one two"]),
            ("one two three", 7, 3, &["one two", "three"]),
            ("one two three", 6, 3, &["one", "two", "three"]),
            ("one two three", 7, 1, &["one tw~"]),
            ("one two three four", 7, 2, &["one two", "three ~"]),
            // Too long for any line, so nothing is gained by a new one.
            ("at abcdefghij k", 6, 9, &["at abc", "defghi", "j k"]),
            ("  indented text", 10, 9, &["  indented", "text"]),
            ("     longer", 7, 9, &["     lo", "nger"]),
            (
                "\u{65e5}\u{672c}\u{8a9e}",
                5,
                9,
                &["\u{65e5}\u{672c}", "\u{8a9e}"],
            ),
            // No room for even one character, or none at all.
            ("\u{65e5}\u{672c}", 1, 9, &["~"]),
            ("abc", 0, 9, &[]),
            ("abc", 9, 0, &[]),
        ] {
            assert_eq!(wrap(text, max, rows), want, "{text:?} {max} {rows}");
        }
    }

    #[test]
    fn cuts_to_very_narrow_columns() {
        for (text, max, end, middle) in [
            ("", 0, "", ""),
            ("a", 0, "", ""),
            ("a", 1, "a", "a"),
            ("abc", 0, "", ""),
            ("abc", 1, "~", "~"),
            ("abc", 2, "a~", "a~"),
            ("abcd", 3, "ab~", "a~d"),
            ("\u{65e5}\u{672c}", 1, "~", "~"),
            ("\u{65e5}\u{672c}", 2, "~", "~"),
        ] {
            assert_eq!(cut_end(text, max), end, "end {text:?} {max}");
            assert_eq!(cut_middle(text, max), middle, "middle {text:?} {max}");
        }
    }

    #[test]
    fn a_cut_never_takes_more_columns_than_allowed() {
        // Characters whose width together differs from the sum of their widths:
        // joined emoji, an emoji selector, a flag, an accent and a ligature.
        let text = "a\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}b\u{2764}\u{fe0f}\
                    \u{1f1ef}\u{1f1f5}e\u{301}\u{644}\u{627}\u{65e5}z";
        for max in 0..=width(text) + 1 {
            for got in [cut_end(text, max), cut_middle(text, max)] {
                assert!(width(&got) <= max, "{max}: {got:?}");
                assert_eq!(got == text, max >= width(text), "{max}: {got:?}");
            }
        }
    }

    #[test]
    fn cuts_a_very_long_line_quickly() {
        // Zero width, so the whole run fits beside what is kept.
        let marks = "\u{301}".repeat(100_000);
        let text = format!("a{marks}{}", "b".repeat(100));
        assert_eq!(cut_end(&text, 3), format!("a{marks}b~"));
        assert_eq!(width(&cut_middle(&text, 40)), 40);
    }
}
