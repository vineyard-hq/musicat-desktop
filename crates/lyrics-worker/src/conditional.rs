//! `If-None-Match` as RFC 9110 §13.1.2 defines it: a wildcard or a list of entity tags, compared
//! weakly, spread over any number of field lines.

use axum::http::HeaderMap;
use axum::http::header::IF_NONE_MATCH;

/// Whether the request's `If-None-Match` matches the current strong `etag`, so the answer is
/// `304 Not Modified`. A request without the field, or with any field line that is not a valid
/// wildcard or entity-tag list, never matches and gets the full representation.
pub fn unchanged(headers: &HeaderMap, etag: &str) -> bool {
    let mut lines = headers.get_all(IF_NONE_MATCH).iter();
    if let Some(value) = lines.next()
        && value.as_bytes().trim_ascii() == b"*"
    {
        return lines.next().is_none();
    }

    let mut matched = false;
    for value in headers.get_all(IF_NONE_MATCH) {
        let line = value.as_bytes();
        let mut at = skip_space(line, 0);
        while at < line.len() {
            if line[at] == b',' {
                at = skip_space(line, at + 1);
                continue;
            }
            if line[at..].starts_with(b"W/") {
                at += 2;
            }
            let Some(end) = tag_end(line, at) else {
                return false;
            };
            // Even after a match, a malformed tail invalidates the entire condition.
            matched |= &line[at..end] == etag.as_bytes();
            at = skip_space(line, end);
            if at < line.len() && line[at] != b',' {
                return false;
            }
        }
    }
    matched
}

/// The end of the quoted opaque tag starting at `at`: a double quote, any `etagc`, a closing
/// double quote. A comma is an ordinary tag character inside the quotes.
fn tag_end(line: &[u8], at: usize) -> Option<usize> {
    if line.get(at) != Some(&b'"') {
        return None;
    }
    let mut end = at + 1;
    loop {
        match *line.get(end)? {
            b'"' => return Some(end + 1),
            0x21 | 0x23..=0x7e | 0x80..=0xff => end += 1,
            _ => return None,
        }
    }
}

fn skip_space(line: &[u8], mut at: usize) -> usize {
    while matches!(line.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    const TAG: &str = "\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"";

    fn check(lines: &[&[u8]]) -> bool {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append(IF_NONE_MATCH, HeaderValue::from_bytes(line).unwrap());
        }
        unchanged(&headers, TAG)
    }

    fn with(line: &str) -> Vec<u8> {
        line.replace("TAG", TAG).into_bytes()
    }

    #[test]
    fn a_matching_tag_strong_or_weak_in_any_list_position_is_unchanged() {
        for line in [
            "TAG",
            "W/TAG",
            "\"other\", TAG",
            "W/\"other\" ,W/TAG",
            "TAG, \"other\"",
            " , ,TAG,, ",
            "\"a,b\", TAG",
            "\t\"x\"\t,\tTAG\t",
        ] {
            assert!(check(&[&with(line)]), "{line}");
        }
        assert!(check(&[b"\"other\"", &with("TAG")]));
        assert!(check(&[b"", &with("W/TAG")]));
        assert!(check(&[b"*"]));
        assert!(check(&[b" * "]));
        assert!(!check(&[b"*,"]));
    }

    #[test]
    fn nothing_else_is_ever_a_match() {
        let inner = &TAG[1..TAG.len() - 1];
        let bare = inner.to_owned();
        let upper = TAG.to_uppercase();
        let shorter = format!("\"{}\"", &inner[1..]);
        let wrapped = format!("\"x,{inner}\"");
        let lower_weak = format!("w/{TAG}");
        let comma_split = format!("\"{},{}\"", &inner[..10], &inner[10..]);
        for line in [
            bare.as_str(),
            upper.as_str(),
            shorter.as_str(),
            wrapped.as_str(),
            lower_weak.as_str(),
            comma_split.as_str(),
            "\"other\"",
            "W/\"other\"",
            "",
            ",",
        ] {
            assert!(!check(&[line.as_bytes()]), "{line}");
        }
        assert!(!check(&[]));
    }

    #[test]
    fn a_malformed_field_line_spoils_the_whole_condition() {
        for line in [
            "TAG \"other\"",
            "TAG;",
            "TAG, other",
            "TAG, \"open",
            "\"open, TAG",
            "W/ TAG",
            "W/W/TAG",
            "TAG\"x\"",
            "*, TAG",
            "TAG, *",
            "**",
            "* *",
            "\"a\"b\", TAG",
            "\"a\\\"b\", TAG",
        ] {
            assert!(!check(&[&with(line)]), "{line}");
        }
        assert!(!check(&[&with("TAG"), b"\"bad"]));
        assert!(!check(&[b"*", &with("TAG")]));
        assert!(!check(&[b"*", b"*"]));
        // An obs-text byte is an ordinary tag character and only matches itself.
        assert!(check(&[b"\"caf\xe9\"", &with("TAG")]));
        assert!(!check(&[b"\"caf\xe9\""]));
    }
}
