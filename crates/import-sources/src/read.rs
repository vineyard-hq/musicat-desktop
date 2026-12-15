//! What every reader shares once it has rows in hand: how much of a list they make, and how a
//! source's own fields are kept for review.

use std::fmt::Display;

use music::import::{Completeness, Shortfall, plan};

/// The most recordings one list is read to. A longer list stops there and says so.
pub(crate) const MAX_SONGS: usize = 20_000;

/// The most pages a list served `rows` rows a page is read through: twice what
/// [`MAX_SONGS`] takes, so a service handing out far smaller pages than it should stops the
/// read rather than running it to thousands of requests.
pub(crate) const fn max_pages(rows: usize) -> usize {
    2 * MAX_SONGS.div_ceil(rows)
}

/// How much of a list `read` rows make when the source says it holds `expected`. A read that
/// `stopped` early is `Partial` for that reason whatever the source stated. One that ran to the
/// list's end is `Partial` for the reason `gap` when the source stated more, and `Unknown` when
/// nothing states the length.
pub(crate) fn completeness(
    read: usize,
    expected: Option<u32>,
    stopped: Option<Shortfall>,
    gap: Shortfall,
) -> Completeness {
    let read = u32::try_from(read).unwrap_or(u32::MAX);
    let stopped = match (expected, stopped) {
        (Some(expected), None) if read < expected => Some(gap),
        (_, stopped) => stopped,
    };
    plan::completeness(expected, read, stopped)
}

/// Whether a read that ended with `read` rows at [`MAX_SONGS`] left part of the list behind,
/// given the length the source stated: a list stated to fit was read to its end.
pub(crate) fn cut(read: usize, expected: Option<u32>) -> Option<Shortfall> {
    let fits = expected.is_some_and(|expected| read >= expected as usize);
    (read >= MAX_SONGS && !fits).then_some(Shortfall::SourceLimit)
}

/// Every field a source gave for one recording, by the source's own name and in its order.
#[derive(Default)]
pub(crate) struct Raw(Vec<(String, String)>);

impl Raw {
    pub fn put(&mut self, key: &str, value: impl Display) {
        self.0.push((key.to_owned(), value.to_string()));
    }

    /// Keeps `value` when the source gave one.
    pub fn maybe(&mut self, key: &str, value: Option<impl Display>) {
        if let Some(value) = value {
            self.put(key, value);
        }
    }

    pub fn done(self) -> Vec<(String, String)> {
        self.0
    }
}

/// The year a date written as `YYYY`, `YYYY-MM-DD` or longer starts with.
pub(crate) fn year(date: &str) -> Option<i32> {
    let digits = date.trim().get(..4)?;
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()
        .filter(|year| *year > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_read_is_partial_and_an_unstated_length_is_unknown() {
        assert_eq!(
            completeness(100, Some(150), None, Shortfall::SourceLimit),
            Completeness::Partial {
                read: 100,
                expected: Some(150),
                why: Shortfall::SourceLimit
            }
        );
        assert_eq!(
            completeness(151, Some(150), None, Shortfall::Changed),
            Completeness::Whole
        );
        assert_eq!(
            completeness(3, None, None, Shortfall::Changed),
            Completeness::Unknown
        );
    }

    #[test]
    fn a_read_that_stopped_early_is_partial_whatever_the_source_stated() {
        let stopped = Some(Shortfall::Changed);
        assert_eq!(
            completeness(150, Some(150), stopped, Shortfall::SourceLimit),
            Completeness::Partial {
                read: 150,
                expected: None,
                why: Shortfall::Changed
            }
        );
        assert_eq!(
            completeness(MAX_SONGS, None, cut(MAX_SONGS, None), Shortfall::PageFailed),
            Completeness::Partial {
                read: MAX_SONGS as u32,
                expected: None,
                why: Shortfall::SourceLimit
            }
        );
        let stated = Some(MAX_SONGS as u32);
        assert_eq!(cut(MAX_SONGS, stated), None);
        assert_eq!(cut(MAX_SONGS - 1, None), None);
    }

    #[test]
    fn a_year_is_read_from_the_start_of_a_date() {
        assert_eq!(year("1969-09-26"), Some(1969));
        assert_eq!(year("2001"), Some(2001));
        assert_eq!(year("0000-00-00"), None);
        assert_eq!(year("Sep 1969"), None);
    }
}
