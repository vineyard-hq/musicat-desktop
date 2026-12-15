//! Whether a hit's title and album name the same recording as the track asked about, read with
//! the version vocabulary of [`music::version`]. A label that only changes mastering or packaging,
//! such as a remaster, and the music video tag YouTube adds to almost every upload say nothing
//! about the recording, so neither counts.

use music::LyricsQuery;
use music::version::{self, Version};
use unicode_normalization::UnicodeNormalization as _;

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

/// Two live performances or remixes can be almost exactly the same length. Keep
/// unfamiliar qualifiers too, since a catalogue may label a tribute or backing
/// track only there, even when it credits the original artist.
pub(crate) fn same_take(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    take_labels(&query.title, query.album.as_deref()) == take_labels(title, album)
}

/// Drop generic labels already supplied by the album and compare qualifiers in any order.
/// Keep the concert or session album even when a mix name includes "live". A title
/// can identify the mix without identifying the performance it came from.
fn take_labels(title: &str, album: Option<&str>) -> Vec<String> {
    let mut labels = version::qualifiers(title)
        .into_iter()
        .filter(|label| {
            let versions = version::named_by(label);
            if versions.is_empty() {
                return !matches!(label.as_str(), "explicit" | "album" | "original")
                    && !label.starts_with("feat. ")
                    && !label.starts_with("ft. ");
            }
            versions.iter().any(|version| {
                matches!(
                    version,
                    Version::Live | Version::Session | Version::Remix | Version::Clean
                )
            })
        })
        .map(|label| music::text::key(&label))
        .collect::<Vec<_>>();
    let performed = album.map_or_else(Vec::new, |album| {
        named("", Some(album))
            .into_iter()
            .map(|part| part.version)
            .filter(|version| matches!(version, Version::Live | Version::Session | Version::Remix))
            .collect::<Vec<_>>()
    });
    labels.retain(|key| match key.as_str() {
        "live" => !performed.contains(&Version::Live),
        "session" => !performed.contains(&Version::Session),
        "remix" => !performed.contains(&Version::Remix),
        _ => true,
    });
    if let Some(album) = album
        && (performed.contains(&Version::Live)
            || performed.contains(&Version::Session)
            || (performed.contains(&Version::Remix)
                && !labels
                    .iter()
                    .any(|label| version::named_by(label).contains(&Version::Remix))))
    {
        let release = music::text::key(&version::plain(album));
        if !labels
            .iter()
            .any(|label| names_performance(label, &release))
        {
            labels.push(release);
        }
        for part in version::qualifiers(album) {
            if version::named_by(&part)
                .iter()
                .any(|v| matches!(v, Version::Live | Version::Session | Version::Remix))
            {
                labels.push(music::text::key(&part));
            }
        }
    }
    labels.sort();
    labels.dedup();
    labels
}

/// A compilation may repeat a performance name in the song title with extra detail,
/// e.g. "BBC Session 1995" on "BBC Sessions". Require the full album name as words
/// in one performance label. A mix name cannot establish the concert.
fn names_performance(label: &str, release: &str) -> bool {
    let kinds = version::named_by(label);
    if !release.contains(' ')
        || kinds.contains(&Version::Remix)
        || !(kinds.contains(&Version::Live) || kinds.contains(&Version::Session))
    {
        return false;
    }
    let release = match release.ends_with(" sessions") {
        true => release.trim_end_matches('s'),
        false => release,
    };
    label
        .strip_prefix(release)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// The versions a title and album name that make a different recording, in a fixed order.
fn named(title: &str, album: Option<&str>) -> Vec<Named> {
    let album = album.unwrap_or_default();
    let mut versions = version::versions(title, album);
    // Single releases can name the remix only in the album's qualifier.
    if !versions.contains(&Version::Remix)
        && version::qualifiers(album).iter().any(|part| {
            part.split(|c: char| !c.is_alphanumeric())
                .any(|word| matches!(word, "remix" | "rmx"))
        })
    {
        versions.push(Version::Remix);
    }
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
    let lowered = version::plain(album)
        .nfc()
        .collect::<String>()
        .to_lowercase();
    if lowered
        .strip_prefix("live")
        .is_some_and(|tail| tail.trim_start().starts_with([':', '：']))
    {
        return true;
    }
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
    fn a_shared_guest_or_another_concert_is_not_the_same_take() {
        let mut song = query("Song");
        song.artist = "Lead, Guest".to_owned();
        assert!(!crate::same_recording(
            &song,
            "Song",
            "Cover&Guest",
            None,
            None
        ));
        assert!(crate::same_recording(
            &song,
            "Song",
            "Lead&Guest",
            None,
            None
        ));
        let same_take = |left, right| super::same_take(&query(left), right, None);
        assert!(!same_take("Song (Live in Paris)", "Song (Live in London)"));
        assert!(!same_take("Song (A Remix)", "Song (B Remix)"));
        assert!(!same_take("Song (Recorded at the studio)", "Song"));
        assert!(!same_take("Song", "Song (Single Version)"));
        assert!(!same_take("Song", "Song (Clean)"));
        assert!(!same_take("Song", "Song (KTV版伴奏)"));
        assert!(!same_take(
            "Song",
            "Song (Tribute version originally performed by Artist)"
        ));
        assert!(same_take("Song", "Song (Explicit)"));
        assert!(same_take("Song (Live) (Clean)", "Song (Clean) (Live)"));
        assert!(!same_take("Song (Live) (Clean)", "Song (Live)"));
    }

    #[test]
    fn a_bare_live_label_agrees_with_its_concert_album() {
        let on = |title: &str, album: &str| {
            let mut song = query(title);
            song.album = Some(album.to_owned());
            song
        };
        let take = |query: &LyricsQuery, title, album| super::same_take(query, title, Some(album));
        let live = on("Song (Live)", "Live in Paris");
        assert!(take(&live, "Song", "Live in Paris"));
        assert!(take(
            &on("Song", "Live in Paris"),
            "Song (Live)",
            "Live in Paris"
        ));
        assert!(!take(&live, "Song", "Live in London"));
        assert!(!take(&live, "Song (Live)", "Live in London"));
        let clean = on("Song (Live) (Clean)", "Live in Paris");
        assert!(take(&clean, "Song (Clean) (Live)", "Live in Paris"));
        assert!(take(&clean, "Song (Clean)", "Live in Paris"));
        assert!(!take(&clean, "Song", "Live in Paris"));
        let remix = on("Song (Remix)", "Song (Club Remix)");
        assert!(take(&remix, "Song", "Song (Club Remix)"));
        assert!(!take(&remix, "Song", "Song (Dub Remix)"));
        assert!(!take(&live, "Song (Paris Remix)", "Live in Paris"));
        let club = on("Song (Live) (Club Remix)", "Live in Paris");
        let same_mix =
            |title, album| crate::same_recording(&club, title, "Artist", Some(album), None);
        assert!(same_mix("Song (Club Remix)", "Live in Paris"));
        assert!(!same_mix("Song (Dub Remix)", "Live in Paris"));
        assert!(!same_mix("Song (Club Remix)", "Live in London"));
        let concert = on("Song (Live) (Live Club Remix)", "Live in Paris");
        let same_concert = |album| {
            crate::same_recording(
                &concert,
                "Song (Live Club Remix)",
                "Artist",
                Some(album),
                None,
            )
        };
        assert!(same_concert("Live in Paris (Deluxe Edition)"));
        assert!(!same_concert("Live in London"));
        let duration = std::time::Duration::from_secs(210);
        let mut timed = live;
        timed.duration = duration;
        assert!(crate::same_recording(
            &timed,
            "Song",
            "Artist",
            Some("Live in Paris"),
            Some(duration)
        ));
    }

    #[test]
    fn a_named_performance_can_reappear_on_a_compilation() {
        for (title, original, other) in [
            (
                "Song (Live at Wembley 1986)",
                "Live at Wembley",
                "Live at Paris",
            ),
            ("Song (BBC Session 1995)", "BBC Sessions", "Radio Sessions"),
        ] {
            let matches = |from: &str, to| {
                let mut song = query(title);
                song.album = Some(from.to_owned());
                crate::same_recording(&song, title, "Artist", Some(to), None)
            };
            assert!(matches(original, "Greatest Hits"), "{title}");
            assert!(matches("Greatest Hits", original), "{title}");
            assert!(!matches(original, other), "{title}");
        }
    }

    #[test]
    fn matching_song_titles_do_not_hide_different_concert_albums() {
        let mut song = query("Song");
        song.album = Some("Live in Paris".to_owned());
        song.duration = std::time::Duration::from_secs(210);
        let matches = |album| {
            crate::same_recording(&song, "Song", "Artist", Some(album), Some(song.duration))
        };
        assert!(!matches("Live in London"));
        assert!(matches("Live in Paris (Deluxe Edition)"));
    }

    #[test]
    fn a_studio_take_cannot_confirm_a_session_or_an_album_remix() {
        let mut session = query("Song (Recorded at the studio)");
        session.album = Some("Deezer Sessions".to_owned());
        assert!(!crate::same_recording(
            &session,
            "Song",
            "Artist",
            None,
            Some(std::time::Duration::from_secs(239))
        ));
        assert!(apart(&query("Song"), "Song", Some("Song (Club Remix)")));
        for album in [
            "Album (2019 Mix)",
            "Album (VIP Edition)",
            "Album - The Bootleg Series",
        ] {
            assert!(confirmed(&query("Song"), "Song", Some(album)), "{album}");
        }
        assert!(confirmed(
            &query("Song (Club Remix)"),
            "Song",
            Some("Song (Club Remix)")
        ));
    }

    #[test]
    fn a_live_album_still_marks_its_songs() {
        let studio = query("Song");
        for album in [
            "Live at Wembley",
            "Live: Wembley",
            "Live a\u{300} Paris",
            "Live：Wembley",
            "Coldplay Live (Deluxe Edition)",
            "Live (Remastered)",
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
