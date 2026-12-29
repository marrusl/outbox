//! When an open view looks at the repos again, and how old its counts may get.

use std::time::Duration;

/// From the end of one local pass to the start of the next.
pub const RECHECK: Duration = Duration::from_secs(10);
/// How long the keys must rest before the table re-sorts itself.
pub const RESORT: Duration = Duration::from_secs(30);
/// Pull counts this old are pointed out.
pub const OLD: Duration = Duration::from_secs(10 * 60);

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
/// From this many hours on, minutes no longer matter.
const HOURS_FROM: u64 = 2;

/// "25 min", or from two hours "3 h".
pub fn age(old: Duration) -> String {
    let seconds = old.as_secs();
    if seconds < HOURS_FROM * HOUR {
        format!("{} min", seconds / MINUTE)
    } else {
        format!("{} h", seconds / HOUR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_age_is_in_minutes_and_then_in_hours() {
        for (seconds, text) in [
            (600, "10 min"),
            (659, "10 min"),
            (7199, "119 min"),
            (7200, "2 h"),
            (14_399, "3 h"),
        ] {
            assert_eq!(age(Duration::from_secs(seconds)), text);
        }
    }
}
