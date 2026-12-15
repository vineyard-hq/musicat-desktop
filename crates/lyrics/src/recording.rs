//! Whether a hit's title and album name the same recording as the track asked about, read with
//! the version vocabulary of [`music::version`]. A label that only changes mastering or packaging,
//! such as a remaster, and the music video tag YouTube adds to almost every upload say nothing
//! about the recording, so neither counts.

use music::LyricsQuery;
use music::version::{self, Version};

/// Short and native names of a language, each with the English name it stands for, so
/// `JP Ver.` and `日本語ver` name the same version as `Japanese Version`.
const LANGUAGE_NAMES: &[(&str, &str)] = &[
    ("eng", "english"),
    ("en", "english"),
    ("jp", "japanese"),
    ("jpn", "japanese"),
    ("日本語", "japanese"),
    ("kor", "korean"),
    ("kr", "korean"),
    ("韓国語", "korean"),
    ("한국어", "korean"),
    ("cn", "chinese"),
    ("中文", "chinese"),
    ("español", "spanish"),
    ("espanol", "spanish"),
];

/// Words after an English "live" that say an album is a recording of a show, as in
/// `Live at Wembley` or `Live in London`, rather than the verb of a name such as `Live Forever`.
const SHOW_WORDS: &[&str] = &[
    "at",
    "in",
    "from",
    "on",
    "aus",
    "au",
    "à",
    "album",
    "recordings",
    "tour",
    "concert",
    "set",
    "session",
    "sessions",
];

/// Words before a closing English "live" that make it part of a name, as in `Long Live` or
/// `Love Live!`, rather than the mark of a live record.
const NAME_WORDS: &[&str] = &["long", "love"];

/// One version a title or album names. A language version carries the language it is sung in,
/// so a Japanese version and a Korean version are told apart.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Named {
    version: Version,
    language: Option<String>,
}

/// Whether a hit names a version the queried track does not, such as a live take for a studio
/// track or a sped-up upload, so its timing belongs to another recording. A hit that names no
/// version is never apart, since sources often drop the label.
pub(crate) fn apart(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    let asked = asked(query);
    named(title, album)
        .into_iter()
        .any(|version| !asked.contains(&version))
}

/// Whether a hit names exactly the versions the queried track does, so it is known to be the
/// same recording rather than merely not another one.
pub(crate) fn confirmed(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    named(title, album) == asked(query)
}

fn asked(query: &LyricsQuery) -> Vec<Named> {
    named(&query.title, query.album.as_deref())
}

/// The versions a title and album name that make a different recording, in a fixed order.
fn named(title: &str, album: Option<&str>) -> Vec<Named> {
    let album = album.unwrap_or_default();
    let mut versions = version::versions(title, album);
    // an album marks every song on it live only when it clearly is a live record, so a studio
    // song on an album called "Live Forever" stays the studio recording
    if versions.contains(&Version::Live)
        && !version::versions(title, "").contains(&Version::Live)
        && !live_record(album)
    {
        versions.retain(|version| *version != Version::Live);
    }
    let has_language = versions.contains(&Version::Language);
    let mut found: Vec<Named> = versions
        .into_iter()
        .filter(|version| {
            !version.keeps_recording()
                && *version != Version::Video
                && *version != Version::Language
        })
        .map(|version| Named {
            version,
            language: None,
        })
        .collect();
    if has_language {
        // Only a title names a language version, one qualifier at a time.
        for qualifier in version::qualifiers(title) {
            if !version::named_by(&qualifier).contains(&Version::Language) {
                continue;
            }
            for word in version::languages(&qualifier) {
                let language = LANGUAGE_NAMES
                    .iter()
                    .find(|(name, _)| *name == word)
                    .map_or(word, |(_, english)| (*english).to_owned());
                let named = Named {
                    version: Version::Language,
                    language: Some(language),
                };
                if !found.contains(&named) {
                    found.push(named);
                }
            }
        }
    }
    found.sort();
    found
}

/// Whether an album name clearly says it is a live record: a qualifier such as `(Live)`, a word
/// for a live recording other than the English "live", or "live" before a place, a year or the
/// show itself, or closing the name. A name that only uses the verb, such as `Live Forever` or
/// `Live Your Life`, says nothing about the recording.
fn live_record(album: &str) -> bool {
    if version::qualifiers(album)
        .iter()
        .any(|qualifier| version::named_by(qualifier).contains(&Version::Live))
    {
        return true;
    }
    let lowered = album.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let clear = words.iter().enumerate().any(|(index, &word)| {
        if word != "live" {
            return false;
        }
        match words.get(index + 1) {
            Some(next) => {
                SHOW_WORDS.contains(next) || next.starts_with(|c: char| c.is_ascii_digit())
            }
            None => index
                .checked_sub(1)
                .is_none_or(|before| !NAME_WORDS.contains(&words[before])),
        }
    });
    let others: Vec<&str> = words.into_iter().filter(|word| *word != "live").collect();
    clear || version::named_by(&others.join(" ")).contains(&Version::Live)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(title: &str) -> LyricsQuery {
        LyricsQuery {
            title: title.to_owned(),
            artist: "Artist".to_owned(),
            ..LyricsQuery::default()
        }
    }

    #[test]
    fn other_qualifiers_and_decomposed_accents_do_not_change_the_language() {
        assert!(confirmed(
            &query("Song (English Ver. - Clean)"),
            "Song (English Ver.)",
            None
        ));
        assert!(confirmed(
            &query("Song (Japanese Ver. - Live)"),
            "Song (Japanese Ver.) (Live)",
            None
        ));
        assert!(confirmed(
            &query("Song (Espan\u{303}ol Versio\u{301}n)"),
            "Song (Spanish Version)",
            None
        ));
    }

    #[test]
    fn language_versions_are_told_apart() {
        let japanese = query("Song (Japanese Ver.)");
        assert!(apart(&japanese, "Song (Korean Version)", None));
        assert!(!confirmed(&japanese, "Song (Korean Version)", None));
        assert!(!apart(&japanese, "Song (日本語ver)", None));
        assert!(confirmed(&japanese, "Song (JP Version)", None));
        assert!(confirmed(&japanese, "Song (Japanese Ver.)", None));
        assert!(apart(&query("Song"), "Song (Japanese Ver.)", None));
    }

    #[test]
    fn a_name_that_only_uses_the_verb_is_no_live_album() {
        let studio = query("Song");
        for album in ["Live Forever", "Live Your Life", "Long Live", "Love Live!"] {
            assert!(!apart(&studio, "Song", Some(album)), "{album}");
            assert!(confirmed(&studio, "Song", Some(album)), "{album}");
        }
        assert!(apart(&studio, "Song (Live)", Some("Live Forever")));
    }

    #[test]
    fn a_live_album_still_marks_its_songs() {
        let studio = query("Song");
        for album in [
            "Live at Wembley",
            "Live in London",
            "Live 1975-85",
            "Greatest Hits (Live)",
            "Live Forever - Live at Knebworth",
            "MTV Unplugged",
            "En Vivo Desde Mexico",
            "Coldplay Live",
            "Live",
        ] {
            assert!(apart(&studio, "Song", Some(album)), "{album}");
        }
        let mut live = query("Song");
        live.album = Some("Live in London".to_owned());
        assert!(confirmed(&live, "Song", Some("Live in London")));
        assert!(confirmed(&live, "Song (Live)", None));
        assert!(!confirmed(&live, "Song", Some("Live Forever")));
    }
}
