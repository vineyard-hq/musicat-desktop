//! What every reader shares once it has rows in hand: how much of a list they make, and how a
//! source's own fields are kept for review.

use std::fmt::Display;

use music::import::{Completeness, Shortfall};

/// The most recordings one list is read to. A longer list stops there and says so.
pub(crate) const MAX_SONGS: usize = 20_000;

/// How much of a list `read` rows make when the source says it holds `expected`. A list whose
/// length nothing states is `Unknown`, and a short one is `Partial` for the reason `short`.
pub(crate) fn completeness(read: usize, expected: Option<u32>, short: Shortfall) -> Completeness {
    let read = u32::try_from(read).unwrap_or(u32::MAX);
    match expected {
        None => Completeness::Unknown,
        Some(expected) if read >= expected => Completeness::Whole,
        Some(expected) => Completeness::Partial {
            read,
            expected: Some(expected),
            why: short,
        },
    }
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
            completeness(100, Some(150), Shortfall::SourceLimit),
            Completeness::Partial {
                read: 100,
                expected: Some(150),
                why: Shortfall::SourceLimit
            }
        );
        assert_eq!(
            completeness(151, Some(150), Shortfall::Changed),
            Completeness::Whole
        );
        assert_eq!(
            completeness(3, None, Shortfall::Changed),
            Completeness::Unknown
        );
    }

    #[test]
    fn a_year_is_read_from_the_start_of_a_date() {
        assert_eq!(year("1969-09-26"), Some(1969));
        assert_eq!(year("2001"), Some(2001));
        assert_eq!(year("0000-00-00"), None);
        assert_eq!(year("Sep 1969"), None);
    }
}
