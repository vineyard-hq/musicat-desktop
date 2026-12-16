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

/// A named performance can be a fallback for a less specific listing of the same kind.
/// An extra song part or unfamiliar version always needs an explicit match.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Detail {
    Performance(Version, String),
    Arrangement(Vec<String>),
    Variant(String),
}

impl Detail {
    fn conflicts(&self, wanted: &[Self]) -> bool {
        let Self::Performance(kind, name) = self else {
            return !wanted.contains(self);
        };
        let mut named = false;
        for other in wanted {
            if let Self::Performance(version, label) = other
                && version == kind
            {
                named = true;
                let prefix = |a: &str, b: &str| {
                    a.strip_prefix(b)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
                };
                if prefix(name, label) || prefix(label, name) {
                    return false;
                }
            }
        }
        named
    }
}

/// Whether a hit names a version the queried track does not, such as a live take for a studio
/// track or a sped-up upload, so its timing belongs to another recording. A hit is apart too when
/// it names another concert, session or mix than the track, or a version the vocabulary does not
/// know, such as `(Mochapella Version)`. A hit that names no version is never apart, since sources
/// often drop the label.
pub(crate) fn apart(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    let asked = asked(query);
    let found = named(title, album);
    if found.iter().any(|version| !asked.contains(version)) {
        return true;
    }
    let wanted = distinctions(&query.title, query.album.as_deref(), &asked);
    let offered = distinctions(title, album, &found);
    offered.iter().any(|label| label.conflicts(&wanted))
}

/// A source can omit the name of a performance and still supply a fallback, but only the
/// named performance can establish a match for immediate display.
pub(crate) fn confirmed(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    let asked = asked(query);
    named(title, album) == asked
        && distinctions(title, album, &asked)
            == distinctions(&query.title, query.album.as_deref(), &asked)
}

fn asked(query: &LyricsQuery) -> Vec<Named> {
    named(&query.title, query.album.as_deref())
}

/// A source answering this exact request may decorate the title with credits
/// or release information. Retain unfamiliar labels, including backing tracks
/// and tributes, which the version vocabulary may not recognize.
pub(crate) fn same_performance(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    fn labels(title: &str, album: Option<&str>) -> impl Iterator<Item = String> + use<> {
        take_labels(title, album).into_iter().filter(|label| {
            // “With” can introduce an arrangement as well as a guest credit.
            if let Some(detail) = label.strip_prefix("with ") {
                return version::named_by(detail)
                    .iter()
                    .any(|kind| !kind.keeps_recording());
            }
            let release = label
                .strip_suffix(" version")
                .or_else(|| label.strip_suffix(" ver"));
            // Confirmed already compared recognized versions and venues in
            // canonical form, so “Club Mix” can agree with “Club Remix”.
            version::named_by(label).is_empty()
                && !release.is_some_and(release_version)
                && !matches!(label.as_str(), "bonus track" | "official audio")
                && !matches!(
                    label.split_whitespace().next(),
                    Some("feat" | "featuring" | "ft" | "prod" | "from")
                )
        })
    }
    confirmed(query, title, album)
        && labels(&query.title, query.album.as_deref()).eq(labels(title, album))
}

/// These version labels describe a release of the same recording.
fn release_version(name: &str) -> bool {
    matches!(
        name,
        "original"
            | "single"
            | "explicit"
            | "studio"
            | "album"
            | "mono"
            | "stereo"
            | "lp"
            | "main"
            | "standard"
            | "dirty"
    )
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
        .map(|label| take_key(&label))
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
        let release = take_key(&version::plain(album));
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
                labels.push(take_key(&part));
            }
        }
    }
    labels.sort();
    labels.dedup();
    labels
}

/// Discard a separate mastering suffix before folding away punctuation. A year in
/// the performance name itself still identifies the recording.
fn take_key(label: &str) -> String {
    let name = label
        .rsplit_once([',', '-', '–', '—'])
        .filter(|(_, suffix)| {
            let suffix = suffix.trim().to_lowercase();
            version::named_by(&suffix) == [Version::Remaster]
                && suffix.split_whitespace().all(|word| {
                    matches!(word, "remaster" | "remastered")
                        || (word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit()))
                })
        })
        .map_or(label, |(name, _)| name);
    let key = music::text::key(name);
    if let Some(number) = key.strip_prefix("alternate take ")
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return format!("take {number}");
    }
    key
}

/// Takes can be identified on the single release instead of the track itself.
fn names_take(label: &str) -> bool {
    label
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word == "take")
        && version::named_by(label).contains(&Version::Alternate)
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

/// Keep the names of performances and mixes, even when moved between title and album.
/// Other unfamiliar qualifiers matter here only when they explicitly name a version or part.
fn distinctions(title: &str, album: Option<&str>, versions: &[Named]) -> Vec<Detail> {
    let mut labels = Vec::new();
    if versions.iter().any(|part| {
        matches!(
            part.version,
            Version::Live | Version::Session | Version::Remix
        )
    }) {
        for label in take_labels(title, album) {
            let kinds = version::named_by(&label);
            let Some(kind) = [Version::Remix, Version::Session, Version::Live]
                .into_iter()
                .find(|kind| kinds.contains(kind))
            else {
                continue;
            };
            // A language and a venue may share one qualifier. Only the former
            // is already accounted for by the language version.
            let languages = version::languages(&label);
            let name = label
                .split_whitespace()
                .filter(|word| {
                    languages.is_empty()
                        || (!languages.iter().any(|language| language == word)
                            && version::languages(word).is_empty())
                })
                .filter(|word| {
                    !matches!(
                        *word,
                        "official"
                            | "music"
                            | "video"
                            | "audio"
                            | "performance"
                            | "ver"
                            | "version"
                            | "remaster"
                            | "remastered"
                    )
                })
                .map(|word| match word {
                    "mix" | "rmx" => "remix",
                    "sessions" => "session",
                    _ => word,
                })
                .collect::<Vec<_>>()
                .join(" ");
            if !matches!(name.as_str(), "live" | "remix" | "session") {
                labels.push(Detail::Performance(kind, name));
            }
        }
    }
    for part in version::qualifiers(album.unwrap_or_default()) {
        if names_take(&part) {
            labels.push(Detail::Variant(take_key(&part)));
        }
    }
    let mut arrangement = Vec::new();
    for label in version::qualifiers(title) {
        if names_take(&label) {
            labels.push(Detail::Variant(take_key(&label)));
            continue;
        }
        let kinds = version::named_by(&label);
        // The version kind alone cannot distinguish two arrangements or two
        // re-recordings. Ignore release wording and years attached to remasters.
        if kinds.contains(&Version::Arranged) {
            for word in label.split(|c: char| !c.is_alphanumeric()) {
                if version::named_by(word).contains(&Version::Arranged) {
                    let name = match word {
                        "orchestral" => "orchestra",
                        other => other,
                    };
                    arrangement.push(name.to_owned());
                }
            }
        }
        if kinds.contains(&Version::Rerecorded) {
            let key = music::text::key(&label);
            let mut words = key.split_whitespace();
            while let Some(word) = words.next() {
                if word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit()) {
                    let mut after = words.clone();
                    if matches!(
                        (after.next(), after.next()),
                        (Some("version" | "rerecorded" | "rerecording"), _)
                            | (Some("re"), Some("recorded" | "recording"))
                    ) {
                        labels.push(Detail::Performance(Version::Rerecorded, word.to_owned()));
                    }
                }
            }
        }
        if !kinds.is_empty() {
            continue;
        }
        let key = music::text::key(&label);
        if let Some(name) = key
            .strip_suffix(" version")
            .or_else(|| key.strip_suffix(" ver"))
        {
            if !release_version(name) {
                labels.push(Detail::Variant(name.to_owned()));
            }
        } else if key.starts_with("recorded at ") || key.starts_with("recorded in ") {
            labels.push(Detail::Variant(key));
        } else if key.starts_with("part ") || key.starts_with("pt ") {
            labels.push(Detail::Variant(key.replacen("pt ", "part ", 1)));
        }
    }
    if !arrangement.is_empty() {
        arrangement.sort();
        arrangement.dedup();
        labels.push(Detail::Arrangement(arrangement));
    }
    labels.sort();
    labels.dedup();
    labels
}

/// The versions a title and album name that make a different recording, in a fixed order.
fn named(title: &str, album: Option<&str>) -> Vec<Named> {
    let album = album.unwrap_or_default();
    let mut versions = version::versions(title, album);
    let parts = version::qualifiers(album);
    if !versions.contains(&Version::Alternate) && parts.iter().any(|part| names_take(part)) {
        versions.push(Version::Alternate);
    }
    // Single releases can name the remix only in the album's qualifier.
    if !versions.contains(&Version::Remix)
        && parts.iter().any(|part| {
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
        assert!(!apart(&live, "Song (Live)", None));
        assert!(!confirmed(&live, "Song (Live)", None));
        assert!(!confirmed(&live, "Song", Some("Live Forever")));
    }

    #[test]
    fn arrangements_and_dated_recordings_are_distinct() {
        let piano = query("Song (Piano Version)");
        assert!(apart(&piano, "Song (Orchestral Version)", None));
        let duet = query("Song (Piano Duet Version)");
        assert!(apart(&duet, &piano.title, None));
        assert!(apart(&piano, &duet.title, None));
        assert!(confirmed(&duet, "Song (Duet) (Piano)", None));
        assert!(!apart(&duet, "Song", None));
        assert!(confirmed(&piano, "Song - Piano", None));
        assert!(confirmed(
            &query("Song (Orchestra)"),
            "Song (Orchestral)",
            None
        ));
        let new = query("Song (2024 Version)");
        assert!(apart(&new, "Song (2020 Version)", None));
        assert!(crate::same_recording(
            &new,
            "Song (2024 Re-recorded Version)",
            "Artist",
            None,
            None
        ));
        assert!(apart(&new, "Song (2020 Rerecording)", None));
        assert!(!confirmed(&new, "Song (Re-recorded, 2024 Remaster)", None));
        assert!(confirmed(&new, "Song (2024 Version) (2025 Remaster)", None));
        assert!(!apart(&new, "Song (Re-recorded)", None));
        assert!(!confirmed(&new, "Song (Re-recorded)", None));
    }

    #[test]
    fn numbered_takes_are_distinct() {
        let first = query("Song (Take 1)");
        assert!(apart(&first, "Song (Take 2)", None));
        assert!(apart(&first, "Song (Alternate Take 2)", None));
        assert!(confirmed(&first, "Song (Alternate Take 1)", None));
        assert!(confirmed(&first, "Song", Some("Song (Alternate Take 1)")));
        assert!(confirmed(&first, "Song (Take 1)", None));
        let mut album = query("Song");
        album.album = Some(first.title.clone());
        assert!(apart(&album, "Song", Some("Song (Take 2)")));
        assert!(confirmed(&album, &first.title, None));
    }

    #[test]
    fn a_mastering_year_does_not_replace_a_concert_year() {
        let paris = query("Song (Live in Paris 1998)");
        assert!(confirmed(
            &paris,
            "Song (Live in Paris 1998, 2024 Remaster)",
            None
        ));
        assert!(confirmed(
            &paris,
            "Song (Live in Paris 1998 - 2011 Remaster)",
            None
        ));
        assert!(apart(
            &paris,
            "Song (Live in Paris 1999 - 2011 Remaster)",
            None
        ));
    }

    #[test]
    fn named_performances_and_mixes_must_agree() {
        let paris = query("Song (Live in Paris - Japanese Ver.)");
        let london = "Song (Live in London - Japanese Ver.)";
        assert!(apart(&paris, london, None));
        assert!(!confirmed(&paris, london, None));
        assert!(confirmed(&paris, "Song (Live in Paris) (JP Ver.)", None));
        for (wanted, found) in [
            ("Live in Paris", "Live in London"),
            ("Club Remix", "Dub Remix"),
            ("A Remix", "B Remix"),
            ("Part One", "Part Two"),
            ("Recorded at Studio A", "Recorded at Studio B"),
        ] {
            let song = query(&format!("Song ({wanted})"));
            assert!(apart(&song, &format!("Song ({found})"), None), "{wanted}");
        }
        let live = query("Song (Live)");
        assert!(!apart(&live, "Song (Live in Paris)", None));
        assert!(!confirmed(&live, "Song (Live in Paris)", None));
        assert!(confirmed(&live, "Song (Live Version)", None));
        assert!(confirmed(&live, "Song (Live - Remastered)", None));
        let paris = query("Song (Live in Paris)");
        assert!(apart(&paris, "Song", Some("Live in London")));
        assert!(confirmed(
            &paris,
            "Song [Live in Paris] (Official Live Video)",
            None
        ));
        let club = query("Song (Club Remix)");
        assert!(!apart(&club, "Song (Remix)", None));
        assert!(confirmed(&club, "Song (Club Mix)", None));
        assert!(apart(&club, "Song", Some("Song (Dub Remix)")));
    }

    #[test]
    fn an_unfamiliar_named_version_is_another_recording() {
        let plain = query("Song");
        for title in [
            "Song (Mochapella Version)",
            "Song - Film Ver.",
            "Song (Short Version)",
        ] {
            assert!(apart(&plain, title, Some("Song EP")), "{title}");
            assert!(!confirmed(&plain, title, Some("Song EP")), "{title}");
        }
        let named = query("Song (Mochapella Version)");
        assert!(!apart(&named, "Song", None));
        assert!(!confirmed(&named, "Song", None));
        assert!(confirmed(&named, "Song (Mochapella Ver.)", None));
        assert!(apart(&named, "Song (Film Version)", None));
        for title in [
            "Song (Album Version)",
            "Song (Original Version)",
            "Song (LP Version)",
            "Song (Explicit Version)",
            "Song (Single Version)",
            "Song - 2011 Remaster",
            "Song (feat. Guest)",
            "Song (Official Music Video)",
            "Song (Explicit)",
        ] {
            assert!(!apart(&plain, title, Some("Now Hits 2024")), "{title}");
            assert!(confirmed(&plain, title, Some("Now Hits 2024")), "{title}");
        }
    }
}
