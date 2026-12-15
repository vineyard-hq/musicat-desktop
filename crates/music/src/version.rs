//! Which recording of a song a track is, as far as its title and album say. Services name a
//! version in a qualifier after the song's name, such as `Coffee (Live in London)`,
//! `Cowboys and Angels - Remastered` or `Sorry (Alternate Edit)`, and two tracks with the same
//! name and different versions are different recordings.

use unicode_normalization::UnicodeNormalization as _;

/// One way a recording differs from the song's plain studio take. A track can be several at
/// once, such as a live acoustic set.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Version {
    Live,
    Session,
    Acoustic,
    /// A cut or censored edit, such as a radio edit.
    Edit,
    /// A recording made apart from the released one, such as an alternate take.
    Alternate,
    Clean,
    Remaster,
    Remix,
    Demo,
    Instrumental,
    /// A cut of the recording made for a music video, which can carry an intro of its own.
    Video,
    /// The album's cut, named as such beside a single or radio cut.
    Album,
    /// A newer recording the artist made of their own song, such as a "2024 Version".
    Rerecorded,
    /// Another act's recording of the song.
    Cover,
    /// A backing track made to sing along to.
    Karaoke,
    /// The recording played faster, usually pitched up with it.
    SpedUp,
    /// The recording played slower, with or without reverb added.
    Slowed,
    /// The recording sped up and pitched up in the nightcore style.
    Nightcore,
    /// A longer cut, such as an extended or club mix.
    Extended,
    /// The voices alone, without the backing.
    Acappella,
    /// The song sung in another language, such as a "Japanese Ver.".
    Language,
    /// Another arrangement or line-up of the song, such as a piano, orchestral, stripped or duet
    /// version.
    Arranged,
    /// A shorter return to the song later on a record.
    Reprise,
    /// The recording with an effect laid over it, such as 8D audio, added reverb or boosted bass.
    Altered,
}

impl Version {
    /// Whether a track of this kind is still the same recording as the plain one, so a match
    /// may treat the two as one. A remaster or the album's cut changes only the mastering or the
    /// label. A clean edit is told apart by the explicit flag rather than as a version. Every
    /// other kind is a different recording.
    pub fn keeps_recording(self) -> bool {
        match self {
            Self::Remaster | Self::Album | Self::Clean => true,
            Self::Live
            | Self::Session
            | Self::Acoustic
            | Self::Edit
            | Self::Alternate
            | Self::Remix
            | Self::Demo
            | Self::Instrumental
            | Self::Video
            | Self::Rerecorded
            | Self::Cover
            | Self::Karaoke
            | Self::SpedUp
            | Self::Slowed
            | Self::Nightcore
            | Self::Extended
            | Self::Acappella
            | Self::Language
            | Self::Arranged
            | Self::Reprise
            | Self::Altered => false,
        }
    }
}

/// The qualifiers of a title: what follows a ` - ` and what sits in brackets, lowercased.
pub fn qualifiers(title: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    for c in title.chars() {
        match c {
            '(' | '[' => {
                if depth == 0 {
                    current.clear();
                }
                depth += 1;
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    found.push(current.trim().to_lowercase());
                    current.clear();
                }
            }
            _ if depth > 0 => current.push(c),
            _ => {}
        }
    }
    let outside: String = {
        let mut depth = 0usize;
        title
            .chars()
            .filter(|c| match c {
                '(' | '[' => {
                    depth += 1;
                    false
                }
                ')' | ']' => {
                    depth = depth.saturating_sub(1);
                    false
                }
                _ => depth == 0,
            })
            .collect()
    };
    found.extend(
        outside
            .split(" - ")
            .skip(1)
            .map(|part| part.trim().to_lowercase()),
    );
    found
}

/// Languages a "<language> Ver." qualifier names, in English and in short forms.
const LANGUAGES: &[&str] = &[
    "english",
    "eng",
    "en",
    "japanese",
    "jp",
    "jpn",
    "korean",
    "kor",
    "kr",
    "chinese",
    "mandarin",
    "cantonese",
    "cn",
    "spanish",
    "español",
    "espanol",
    "french",
    "german",
    "italian",
    "portuguese",
    "russian",
    "thai",
    "vietnamese",
    "tagalog",
    "hindi",
    "turkish",
    "日本語",
    "韓国語",
    "中文",
    "한국어",
];

/// Words that say a qualifier names a version, after the language it is sung in.
const VERSION_WORDS: &[&str] = &["ver", "version", "versión", "versao", "versão"];

/// Words for a live recording in the languages titles and albums most often use beside
/// "live", one word long.
const LIVE: &[&str] = &[
    "live",
    "unplugged",
    "ライブ",
    "ライヴ",
    "라이브",
    "现场",
    "現場",
];

/// Word pairs for a live recording, such as "en vivo" or "ao vivo".
const LIVE_PAIRS: &[[&str; 2]] = &[
    ["en", "vivo"],
    ["ao", "vivo"],
    ["al", "vivo"],
    ["dal", "vivo"],
    ["en", "directo"],
    ["en", "concierto"],
];

/// Words for an acoustic recording, in English and other languages.
const ACOUSTIC: &[&str] = &[
    "acoustic",
    "unplugged",
    "acústica",
    "acustica",
    "acústico",
    "acustico",
    "acoustique",
    "akustik",
    "akustisch",
    "어쿠스틱",
    "アコースティック",
];

/// Short and translated words for an instrumental, read only in a track's title.
const INSTRUMENTAL: &[&str] = &[
    "inst",
    "instr",
    "instrumentals",
    "offvocal",
    "インスト",
    "伴奏",
    "반주",
];

/// Words for another mix of the recording, beside "remix".
const REWORKED: &[&str] = &[
    "remezcla", "remixed", "rework", "reworked", "bootleg", "vip", "dub", "flip", "mashup",
];

/// Words for the voices alone.
const A_CAPPELLA: &[&str] = &["acapella", "acappella", "acapela"];

/// Words for another arrangement or line-up of the song.
const ARRANGED: &[&str] = &[
    "piano",
    "orchestral",
    "orchestra",
    "symphonic",
    "strings",
    "stripped",
    "duet",
    "choir",
];

/// Where a qualifier was read: a track's title, or the name of the album it is on. An album name
/// is read with the vocabulary releases were always told apart by, plus live and acoustic records
/// in other languages, so an album such as "Cover Me" or "Club Mix" names no version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Title,
    Album,
}

/// Return only the languages followed by a version marker, even in a compound
/// qualifier such as "Japanese Ver. - Live". The caller passes a lowercased qualifier.
pub fn languages(qualifier: &str) -> Vec<String> {
    let composed: String = qualifier.nfc().collect();
    let words: Vec<_> = composed
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    language_words(&words).map(str::to_owned).collect()
}

/// A marker may follow a separate word or be attached, as in "日本語ver".
fn language_words<'a>(words: &'a [&'a str]) -> impl Iterator<Item = &'a str> {
    words.iter().enumerate().filter_map(|(index, &word)| {
        if words
            .get(index + 1)
            .is_some_and(|next| VERSION_WORDS.contains(next))
            && LANGUAGES.contains(&word)
        {
            return Some(word);
        }
        VERSION_WORDS.iter().find_map(|suffix| {
            word.strip_suffix(suffix)
                .filter(|rest| LANGUAGES.contains(rest))
        })
    })
}

/// The versions one lowercased qualifier of [`qualifiers`] names, in a fixed order, so a caller
/// can tell which qualifier named which version. A credit such as `feat. …` names none.
pub fn named_by(qualifier: &str) -> Vec<Version> {
    let mut found = Vec::new();
    named(qualifier, Scope::Title, &mut found);
    found.sort();
    found
}

/// The versions one qualifier names, such as `live in london` or `alternate edit`. A credit
/// such as `feat. …` names people, not a version.
fn named(qualifier: &str, scope: Scope, into: &mut Vec<Version>) {
    if ["feat", "ft", "with", "prod"]
        .iter()
        .any(|credit| qualifier.split([' ', '.']).next() == Some(*credit))
    {
        return;
    }
    // composed, so a decomposed accent does not split a word such as `acústica`
    let qualifier: String = qualifier.nfc().collect();
    let words: Vec<&str> = qualifier
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let has = |wanted: &str| words.contains(&wanted);
    let any = |wanted: &[&str]| wanted.iter().any(|word| words.contains(word));
    let pair = |first: &str, second: &str| {
        words
            .windows(2)
            .any(|window| window[0] == first && window[1] == second)
    };
    let mut add = |version| {
        if !into.contains(&version) {
            into.push(version);
        }
    };
    if any(LIVE) || LIVE_PAIRS.iter().any(|[first, second]| pair(first, second)) {
        add(Version::Live);
    }
    if has("session") || has("sessions") {
        add(Version::Session);
    }
    if any(ACOUSTIC) {
        add(Version::Acoustic);
    }
    if has("alternate") || has("alt") || has("take") {
        add(Version::Alternate);
    }
    if has("edit") {
        add(Version::Edit);
    }
    if has("clean") || has("censored") {
        add(Version::Clean);
    }
    if has("remaster") || has("remastered") {
        add(Version::Remaster);
    }
    if has("remix") || has("rmx") {
        add(Version::Remix);
    }
    if has("demo") {
        add(Version::Demo);
    }
    if has("instrumental") {
        add(Version::Instrumental);
    }
    if has("video") {
        add(Version::Video);
    }
    if has("album") && has("version") {
        add(Version::Album);
    }
    // "2024 Version", "Taylor's Version": the artist recorded the song again
    let rerecorded = words.windows(2).any(|pair| {
        pair[1] == "version"
            && (pair[0] == "s" || pair[0].len() == 4 && pair[0].chars().all(|c| c.is_ascii_digit()))
    });
    let recorded_again = has("rerecorded")
        || has("rerecording")
        || pair("re", "recorded")
        || pair("re", "recording");
    if rerecorded || recorded_again {
        add(Version::Rerecorded);
    }
    if scope == Scope::Album {
        return;
    }
    if any(INSTRUMENTAL) || pair("off", "vocal") {
        add(Version::Instrumental);
    }
    if pair("radio", "version") {
        add(Version::Edit);
    }
    if has("cover") {
        add(Version::Cover);
    }
    if has("karaoke") {
        add(Version::Karaoke);
    }
    if has("spedup") || pair("sped", "up") || pair("speed", "up") {
        add(Version::SpedUp);
    }
    // chopped and screwed, and daycore, are slowed too
    let slowed = has("slowed") || has("screwed") || has("chopped") || has("daycore");
    if slowed {
        add(Version::Slowed);
    }
    if has("nightcore") {
        add(Version::Nightcore);
    }
    // "Extended Mix" is a longer cut, "Extended Play" an EP
    let extended = has("extended") && !has("play");
    if extended {
        add(Version::Extended);
    }
    // "Club Mix", "2019 Mix": another mix, but a mono, stereo or original mix is the recording
    let plain_mix = has("mono") || has("stereo") || has("original");
    let mix = (has("mix") || has("mixed")) && !extended && !plain_mix;
    if mix || any(REWORKED) || pair("mash", "up") {
        add(Version::Remix);
    }
    let a_cappella = any(A_CAPPELLA)
        || pair("a", "cappella")
        || pair("a", "capella")
        || pair("vocals", "only")
        || pair("vocal", "only");
    if a_cappella {
        add(Version::Acappella);
    }
    if language_words(&words).next().is_some() {
        add(Version::Language);
    }
    if any(ARRANGED) {
        add(Version::Arranged);
    }
    if has("reprise") {
        add(Version::Reprise);
    }
    let effect = has("8d")
        || has("reverb") && !slowed
        || pair("bass", "boosted")
        || has("bassboosted")
        || has("lofi")
        || pair("lo", "fi")
        || has("pitched");
    if effect {
        add(Version::Altered);
    }
}

/// Whether an album name suggests a different recording. Use this conservative check when
/// comparing releases without recording ids, since a label may apply to only some tracks. An
/// album is read with the album vocabulary, so a name such as "Cover Me" or "Extended" names no
/// version.
pub fn versioned_release(album: &str) -> bool {
    let mut versions = Vec::new();
    named(&album.to_lowercase(), Scope::Album, &mut versions);
    !versions.is_empty()
}

/// The song's name with its qualifiers taken off, such as `Coffee` for `Coffee (Live in
/// London)`, so a search for it finds every version.
pub fn plain(title: &str) -> String {
    let mut depth = 0usize;
    let outside: String = title
        .chars()
        .filter(|c| match c {
            '(' | '[' => {
                depth += 1;
                false
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        })
        .collect();
    let name = outside.split(" - ").next().unwrap_or_default();
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The versions a track's `title` names in its qualifiers, with what its `album` adds when the
/// album is a live or session record of its own, in a fixed order.
pub fn versions(title: &str, album: &str) -> Vec<Version> {
    let mut found = Vec::new();
    for qualifier in qualifiers(title) {
        named(&qualifier, Scope::Title, &mut found);
    }
    // an album such as "Live in London" or "Loveworm (Bedroom Sessions)" says so for every song
    // on it, even one whose title names no version
    for qualifier in qualifiers(album)
        .into_iter()
        .chain(std::iter::once(album.to_lowercase()))
    {
        let mut from_album = Vec::new();
        named(&qualifier, Scope::Album, &mut from_album);
        for version in from_album {
            if matches!(
                version,
                Version::Live | Version::Session | Version::Acoustic
            ) && !found.contains(&version)
            {
                found.push(version);
            }
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_title_names_no_version() {
        assert!(versions("Coffee", "Coffee").is_empty());
        assert!(versions("Live Forever", "Definitely Maybe").is_empty());
    }

    #[test]
    fn bracketed_and_dashed_qualifiers_name_versions() {
        assert_eq!(
            versions("Coffee (Live in London)", "Live in London"),
            [Version::Live]
        );
        assert_eq!(
            versions(
                "Cowboys and Angels - Remastered",
                "Listen Without Prejudice"
            ),
            [Version::Remaster]
        );
        assert_eq!(
            versions("Sorry (Alternate Edit)", "Sorry"),
            [Version::Edit, Version::Alternate]
        );
        assert_eq!(
            versions("Ceilings - Bedroom Session", "Loveworm (Bedroom Sessions)"),
            [Version::Session]
        );
        assert_eq!(
            versions("Duvet - Acoustic", "Twilight"),
            [Version::Acoustic]
        );
        assert_eq!(
            versions("Song (Radio Edit) [Clean]", ""),
            [Version::Edit, Version::Clean]
        );
    }

    #[test]
    fn a_live_or_session_album_marks_its_songs() {
        assert_eq!(versions("Coffee", "Live in London"), [Version::Live]);
        assert_eq!(
            versions("1999", "Loveworm (Bedroom Sessions)"),
            [Version::Session]
        );
    }

    #[test]
    fn a_rerecording_is_its_own_version_but_a_cover_series_is_not() {
        assert_eq!(
            versions("At Ends - 2024 Version", ""),
            [Version::Rerecorded]
        );
        assert_eq!(
            versions("Love Story (Taylor's Version)", ""),
            [Version::Rerecorded]
        );
        assert!(versions("Sway - triple j Like A Version", "").is_empty());
        assert_eq!(versions("Song (Album Version)", ""), [Version::Album]);
    }

    #[test]
    fn a_hyphen_inside_a_name_is_not_a_qualifier() {
        assert!(versions("Anti-Hero", "Midnights").is_empty());
    }

    #[test]
    fn the_plain_name_drops_every_qualifier() {
        assert_eq!(plain("Coffee (Live in London)"), "Coffee");
        assert_eq!(
            plain("Cowboys and Angels - Remastered"),
            "Cowboys and Angels"
        );
        assert_eq!(plain("Anti-Hero"), "Anti-Hero");
    }

    #[test]
    fn a_word_of_the_title_itself_is_no_version() {
        for title in [
            "Live Forever",
            "Cover Me",
            "Stay With Me",
            "Slow Dancing in a Burning Room",
            "Extended Play",
            "Nightcore",
            "Karaoke Night",
        ] {
            assert!(versions(title, "").is_empty(), "{title}");
        }
    }

    #[test]
    fn altered_and_imitating_recordings_are_versions() {
        assert_eq!(versions("Little Life (Sped Up)", ""), [Version::SpedUp]);
        assert_eq!(
            versions("Little Life - Sped-Up Version", ""),
            [Version::SpedUp]
        );
        assert_eq!(versions("Heather - Slowed + Reverb", ""), [Version::Slowed]);
        // every slowed word takes its reverb along, and reverb alone is an effect
        for title in [
            "Heather (Daycore + Reverb)",
            "Heather (Chopped & Screwed Reverb)",
        ] {
            assert_eq!(versions(title, ""), [Version::Slowed], "{title}");
        }
        assert_eq!(versions("Heather (Reverb)", ""), [Version::Altered]);
        // a decomposed accent reads as the composed one
        assert_eq!(
            versions("Canción (Acu\u{301}stica)", ""),
            [Version::Acoustic]
        );
        assert_eq!(versions("Canción (Acústica)", ""), [Version::Acoustic]);
        assert_eq!(
            versions("Shallow (Karaoke Version)", ""),
            [Version::Karaoke]
        );
        assert_eq!(versions("Strobe [Extended Mix]", ""), [Version::Extended]);
        assert_eq!(versions("Angel (Nightcore)", ""), [Version::Nightcore]);
        assert_eq!(
            versions("Hallelujah - Acoustic Cover", ""),
            [Version::Acoustic, Version::Cover]
        );
    }

    #[test]
    fn versions_named_in_other_words_and_languages() {
        for (title, version) in [
            ("Song (Inst.)", Version::Instrumental),
            ("Song (Off Vocal)", Version::Instrumental),
            ("Song (A Cappella)", Version::Acappella),
            ("Song (Acapella)", Version::Acappella),
            ("Song (Japanese Ver.)", Version::Language),
            ("Song (日本語ver)", Version::Language),
            ("Song (En Vivo)", Version::Live),
            ("Song - Ao Vivo", Version::Live),
            ("Song (ライブ)", Version::Live),
            ("Song (Versión Acústica)", Version::Acoustic),
            ("Song (Piano Version)", Version::Arranged),
            ("Song (Duet Version)", Version::Arranged),
            ("Song (Reprise)", Version::Reprise),
            ("Song (Club Mix)", Version::Remix),
            ("Song (2019 Mix)", Version::Remix),
            ("Song (VIP)", Version::Remix),
            ("Song (Remezcla)", Version::Remix),
            ("Song (Chopped & Screwed)", Version::Slowed),
            ("Song (8D Audio)", Version::Altered),
            ("Song (Bass Boosted)", Version::Altered),
            ("Song (Re-Recorded)", Version::Rerecorded),
        ] {
            assert_eq!(versions(title, ""), [version], "{title}");
        }
        for title in ["Song (Original Mix)", "Song (Stereo Mix)", "Song (Mono)"] {
            assert!(versions(title, "").is_empty(), "{title}");
        }
    }

    #[test]
    fn an_album_names_only_what_marks_every_song_on_it() {
        assert_eq!(versions("Song", "En Vivo Desde Mexico"), [Version::Live]);
        for album in ["Cover Me", "Extended", "Club Mix", "Piano Man", "Reprise"] {
            assert!(!versioned_release(album), "{album}");
        }
        assert!(versioned_release("Live at Wembley"));
        assert!(versioned_release("Ao Vivo"));
    }

    #[test]
    fn a_credit_names_no_version() {
        assert_eq!(
            versions("Infinity Repeating (2013 Demo) [feat. Live Wire]", ""),
            [Version::Demo]
        );
    }
}
