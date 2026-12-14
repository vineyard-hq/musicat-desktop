//! Comparing text written in two scripts, such as a Japanese name and its romanisation. Only the
//! comparison is romanised: a query keeps the text as the source wrote it.

use lyrics::romanize;

/// Whether one text has letters outside the Latin script and the other has none, so the two can
/// be compared only through a romanisation.
pub(crate) fn crosses(one: &str, other: &str) -> bool {
    romanize::has_non_latin(one) != romanize::has_non_latin(other)
}

/// Whether `text` has letters outside the Latin script.
pub(crate) fn non_latin(text: &str) -> bool {
    romanize::has_non_latin(text)
}

/// `text` written in the Latin script: its romanisation, or the text itself when it is Latin
/// already.
pub(crate) fn latin(text: &str) -> String {
    romanize::short(text).unwrap_or_else(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_text_in_another_script_is_romanised() {
        assert!(crosses("Кино", "Kino"));
        assert!(!crosses("Кино", "Сплин"));
        assert!(!crosses("Beyoncé", "Beyonce"));
        assert_eq!(latin("Кино"), "Kino");
        assert_eq!(latin("Kino"), "Kino");
    }
}
