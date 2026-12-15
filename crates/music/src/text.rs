//! Text folded for comparison: the fast fold search ranks with, and the stronger comparison key
//! importing and matching compare names by. Neither is ever shown or sent as a query.

use std::borrow::Cow;

use unicode_normalization::UnicodeNormalization as _;
use unicode_normalization::char::{decompose_canonical, is_combining_mark};

/// Text with the case, accents, compatibility forms and punctuation differences of its spelling
/// taken off, as space-separated words, so two spellings of one name compare equal: `R.E.M.`,
/// `rem`; `Beyoncé`, `beyonce`; `Simon & Garfunkel`, `simon and garfunkel`; `Don’t`, `dont`.
/// Marks that tell letters apart outside the Latin script, such as the breve of `й`, are kept.
pub fn key(text: &str) -> String {
    let composed: String = text.nfkc().collect();
    let mut folded = String::new();
    fold_into(&composed, &mut folded);
    let folded = folded.replace('ß', "ss");
    let mut words = Vec::new();
    for chunk in folded.split_whitespace() {
        match initials(chunk) {
            Some(joined) => words.push(joined),
            None => words.extend(spelled(chunk)),
        }
    }
    words.join(" ")
}

/// Trims `value`, lowercases it, normalizes common Unicode apostrophes and dashes, and strips
/// combining diacritical marks after canonical decomposition into `into`, copying ASCII runs
/// in bulk.
pub fn fold_into(value: &str, into: &mut String) {
    let value = value.trim();
    into.clear();
    if value.is_ascii() {
        into.push_str(value);
        into.make_ascii_lowercase();
        return;
    }
    let lowered: Cow<'_, str> = match value.contains('Σ') {
        true => Cow::Owned(value.to_lowercase()),
        false => Cow::Borrowed(value),
    };
    let bytes = lowered.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at].is_ascii() {
            let start = at;
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii() {
                at += 1;
            }
            let out_start = into.len();
            into.push_str(&lowered[start..at]);
            into[out_start..].make_ascii_lowercase();
            continue;
        }
        let Some(ch) = lowered[at..].chars().next() else {
            break;
        };
        fold_non_ascii(ch, |part| {
            // Drop accents on Latin bases but keep marks that distinguish letters like й and и.
            if !is_diacritic(part) || into.ends_with(|base: char| !base.is_ascii_alphabetic()) {
                into.push(part);
            }
        });
        at += ch.len_utf8();
    }
}

/// Emits the lowercase canonical parts of one character for both folding and fast rejection.
pub fn fold_non_ascii(ch: char, mut emit: impl FnMut(char)) {
    if let Some(ascii) = normalize_punctuation(ch) {
        emit(ascii);
        return;
    }
    for lower in ch.to_lowercase() {
        if lower.is_ascii() {
            emit(lower);
        } else {
            decompose_canonical(lower, &mut emit);
        }
    }
}

/// Maps common Unicode apostrophes and dashes to their ASCII equivalents.
fn normalize_punctuation(ch: char) -> Option<char> {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{02B9}' | '\u{2032}' | '\u{FF07}' => Some('\''),
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' | '\u{FE63}' | '\u{FF0D}' => Some('-'),
        _ => None,
    }
}

/// Combining accents eligible for removal after a Latin base.
fn is_diacritic(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// The letters of a run of initials such as `r.e.m.` or `u.s.a`, joined into one word.
fn initials(chunk: &str) -> Option<String> {
    let parts: Vec<&str> = chunk.trim_end_matches('.').split('.').collect();
    let single = |part: &&str| {
        let mut chars = part.chars();
        chars.next().is_some_and(char::is_alphanumeric) && chars.next().is_none()
    };
    (parts.len() > 1 && parts.iter().all(single)).then(|| parts.concat())
}

/// The words of one whitespace-free chunk of folded text, with `&` and `+` read as `and`,
/// apostrophes dropped, a `$` beside a letter read as `s`, and every other symbol ending a word.
fn spelled(chunk: &str) -> Vec<String> {
    let chars: Vec<char> = chunk.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    let end = |word: &mut String, words: &mut Vec<String>| {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
    };
    for (at, &c) in chars.iter().enumerate() {
        let letter_beside = |offset: isize| {
            at.checked_add_signed(offset)
                .and_then(|index| chars.get(index))
                .is_some_and(|c| c.is_alphabetic())
        };
        match c {
            _ if c.is_alphanumeric() || is_combining_mark(c) => word.push(c),
            '\'' | '`' | '\u{00B4}' => {}
            '$' if letter_beside(-1) || letter_beside(1) => word.push('s'),
            '&' | '+' => {
                end(&mut word, &mut words);
                words.push("and".to_owned());
            }
            _ => end(&mut word, &mut words),
        }
    }
    end(&mut word, &mut words);
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_name_share_a_key() {
        assert_eq!(key("Beyoncé"), "beyonce");
        assert_eq!(key("R.E.M."), key("REM"));
        assert_eq!(key("Simon & Garfunkel"), "simon and garfunkel");
        assert_eq!(key("Simon + Garfunkel"), "simon and garfunkel");
        assert_eq!(key("Don’t Stop Me Now"), "dont stop me now");
        assert_eq!(key("Ke$ha"), "kesha");
        assert_eq!(key("A$AP Rocky"), "asap rocky");
        assert_eq!(key("ＡＢＢＡ"), "abba");
        assert_eq!(key("Die Straße"), "die strasse");
        assert_eq!(key("  Hello,   World!  "), "hello world");
    }

    #[test]
    fn marks_that_tell_letters_apart_are_kept() {
        assert_ne!(key("Мой"), key("Мои"));
        assert_eq!(key("Мой"), key("МОЙ"));
        assert_eq!(key("宇多田ヒカル"), "宇多田ヒカル");
    }

    #[test]
    fn a_lone_dollar_or_dot_is_no_letter() {
        assert_eq!(key("$ 5"), "5");
        assert_eq!(key("Mr. Brightside"), "mr brightside");
        assert_eq!(key("U.S.A"), "usa");
    }
}
