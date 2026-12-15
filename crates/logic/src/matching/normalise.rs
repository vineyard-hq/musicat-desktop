//! A title in comparison form: the core title apart from its qualifiers, with the guests a
//! qualifier credits moved out, the versions it names read, a video's promotion dropped and part
//! numbers spelled one way.

use music::Version;
use music::text;
use music::version;

/// Words a qualifier opens with when it credits guests rather than naming a version. `with`
/// counts only at the start of a bracket, so "Stay With Me" stays whole.
const CREDITS: &[&str] = &["feat", "ft", "featuring", "with", "con", "avec"];

/// Words that start a credit at the end of the core title itself, as in `Song feat. Guest`.
const TAIL_CREDITS: &[&str] = &["feat", "ft", "featuring"];

/// Words of a qualifier that only promotes an upload. A qualifier made of nothing else, such as
/// `Official Music Video` or `Lyric Video HD`, says nothing about the recording.
const NOISE: &[&str] = &[
    "official",
    "music",
    "video",
    "lyric",
    "lyrics",
    "audio",
    "visualizer",
    "visualiser",
    "hd",
    "hq",
    "4k",
    "topic",
    "explicit",
    "mv",
    "m",
    "v",
    "clip",
    "videoclip",
    "full",
];

/// Words that open a producer's credit, which names neither a guest nor a version.
const PRODUCER: &[&str] = &["prod", "produced", "producer"];

/// Words a qualifier may be made of and still name the same recording as the plain title: a
/// mono or stereo copy, the original or main mix, the single or album copy, a bonus track or
/// an explicit copy. "Mix" counts only beside mono, stereo or original.
const SAME: &[&str] = &[
    "mono",
    "stereo",
    "mix",
    "original",
    "main",
    "lp",
    "version",
    "single",
    "bonus",
    "track",
    "deluxe",
    "edition",
    "digital",
    "explicit",
    "remaster",
    "remastered",
];

/// The words that open a part number, in the languages titles most often use.
const PART: &[&str] = &["part", "pt", "teil", "parte", "partie"];

/// Roman numerals a part number is written with, in order from one.
const ROMAN: &[&str] = &["i", "ii", "iii", "iv", "v", "vi", "vii", "viii", "ix", "x"];

/// A title in comparison form. Only the fields named `text` keep the spelling, for a query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Title {
    /// The core title as a comparison key, with a part number spelled `part 2`.
    pub core: String,
    /// The core title as written, with its part number, for a query or a romanisation.
    pub text: String,
    /// The guests a qualifier or a trailing `feat.` credits, as written.
    pub guests: Vec<String>,
    /// The recording-changing versions the qualifiers name, sorted.
    pub versions: Vec<Version>,
    /// The comparison keys of the qualifiers that named those versions, sorted, so "Skrillex
    /// Remix" and "Diplo Remix" tell apart where both are only a [`Version::Remix`].
    pub marks: Vec<String>,
    /// Whether a qualifier calls the recording explicit.
    pub explicit: bool,
    /// Whether a qualifier calls the recording clean or censored.
    pub clean: bool,
    /// The qualifiers as written that are neither a credit, a part number, a version, promotion
    /// nor a known suffix of the same recording, such as `Something Nobody Named`. A match
    /// treats one it cannot read as a doubt, and an imitation is told by them too.
    pub other: Vec<String>,
    /// The comparison keys of [`Title::other`], sorted, for comparing two titles.
    pub unread: Vec<String>,
}

impl Title {
    /// Reads `title`. A leading `Artist - ` is taken off when `is_artist` says the part before the
    /// dash names an artist of the recording, as a video titled `Artist - Song` does.
    pub fn read(title: &str, is_artist: impl Fn(&str) -> bool) -> Self {
        let title = dashes(title);
        let title = match artist_prefix(&title) {
            Some((artist, rest)) if is_artist(artist) => rest.to_owned(),
            _ => title,
        };
        let mut read = Self::default();
        let mut text = version::plain(&title);
        if let Some((core, guest)) = tail_credit(&text) {
            read.guests.push(guest);
            text = core;
        }
        let mut part = None;
        for qualifier in version::qualifiers(&title) {
            if let Some(guest) = credit(&qualifier) {
                read.guests.push(guest);
                continue;
            }
            if let Some(number) = part_of(&text::key(&qualifier)) {
                part = Some(number);
                continue;
            }
            let key = text::key(&qualifier);
            if producer(&key) {
                continue;
            }
            // `(Explicit)`, `(Explicit Version)`: whatever else the qualifier says, unless it
            // negates the word, as `(Clean Non-Explicit Version)` does
            let words: Vec<&str> = key.split(' ').collect();
            read.explicit |= words.iter().enumerate().any(|(at, word)| {
                *word == "explicit"
                    && !at
                        .checked_sub(1)
                        .is_some_and(|before| matches!(words[before], "non" | "not" | "no"))
            });
            if noise(&key) {
                continue;
            }
            let mut named = version::named_by(&qualifier);
            if named.is_empty() && own_version(&qualifier, &is_artist) {
                named.push(Version::Rerecorded);
            }
            if named.is_empty() {
                if !same_recording(&key) {
                    read.unread.push(key);
                }
                read.other.push(qualifier);
                continue;
            }
            read.clean |= named.contains(&Version::Clean);
            let changing: Vec<Version> = named
                .into_iter()
                .filter(|version| !version.keeps_recording())
                .collect();
            if changing.is_empty() {
                continue;
            }
            for version in changing {
                if !read.versions.contains(&version) {
                    read.versions.push(version);
                }
            }
            read.marks.push(key);
        }
        if let Some(number) = part {
            text = format!("{text} Part {number}");
        }
        if text.trim().is_empty() {
            text = title.trim().to_owned();
        }
        read.core = core_key(&text);
        read.text = text;
        read.versions.sort();
        read.marks.sort();
        read.unread.sort();
        read
    }

    /// The core title with the qualifiers that named its versions, as written for a query.
    pub fn with_versions(&self) -> String {
        std::iter::once(self.text.as_str())
            .chain(self.marks.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The comparison key of a core title, with every part number spelled `part N` in digits.
pub(crate) fn core_key(text: &str) -> String {
    let key = text::key(text);
    let words: Vec<&str> = key.split(' ').filter(|word| !word.is_empty()).collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut at = 0;
    while at < words.len() {
        if PART.contains(&words[at])
            && let Some(number) = words.get(at + 1).and_then(|word| number(word))
        {
            out.push("part".to_owned());
            out.push(number.to_string());
            at += 2;
            continue;
        }
        out.push(words[at].to_owned());
        at += 1;
    }
    out.join(" ")
}

/// The words of a key that are numbers, in order. Two titles whose numbers differ name
/// different songs, as "Song Part 2" and "Song Part 3" do.
pub(crate) fn numbers(key: &str) -> Vec<&str> {
    key.split(' ')
        .filter(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()))
        .collect()
}

/// The text before the first ` - ` outside brackets, and the rest after it. An en or em dash
/// between spaces counts as the same, as [`Title::read`] reads it.
pub(crate) fn artist_prefix(title: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (at, c) in title.char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ' ' if depth == 0 => {
                let Some(dash) = [" - ", " – ", " — "]
                    .into_iter()
                    .find(|dash| title[at..].starts_with(dash))
                else {
                    continue;
                };
                let rest = title[at + dash.len()..].trim();
                return (!rest.is_empty()).then(|| (title[..at].trim(), rest));
            }
            _ => {}
        }
    }
    None
}

/// `title` with its en and em dashes between spaces read as the ` - ` a qualifier follows.
fn dashes(title: &str) -> String {
    title.replace(" – ", " - ").replace(" — ", " - ")
}

/// The core title and the guest of a trailing `feat. Guest`, as in `Song feat. Guest`.
fn tail_credit(text: &str) -> Option<(String, String)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let at = words.iter().enumerate().skip(1).find_map(|(at, word)| {
        let bare = word.trim_end_matches('.').to_lowercase();
        TAIL_CREDITS.contains(&bare.as_str()).then_some(at)
    })?;
    let guest = words[at + 1..].join(" ");
    (!guest.is_empty()).then(|| (words[..at].join(" "), guest))
}

/// The guest a lowercased qualifier credits, when it opens with a credit word such as `feat.`.
fn credit(qualifier: &str) -> Option<String> {
    let trimmed = qualifier.trim();
    let end = trimmed.find([' ', '.']).unwrap_or(trimmed.len());
    if !CREDITS.contains(&&trimmed[..end]) {
        return None;
    }
    let guest = trimmed[end..].trim_start_matches('.').trim();
    (!guest.is_empty()).then(|| guest.to_owned())
}

/// The part number a qualifier key names when it is nothing but one, as `pt 2` or `part ii`.
fn part_of(key: &str) -> Option<u32> {
    match key.split(' ').collect::<Vec<_>>()[..] {
        [word, value] if PART.contains(&word) => number(value),
        _ => None,
    }
}

/// A number written in digits or as a roman numeral up to ten.
fn number(word: &str) -> Option<u32> {
    if let Ok(value) = word.parse() {
        return Some(value);
    }
    ROMAN
        .iter()
        .position(|numeral| *numeral == word)
        .map(|at| at as u32 + 1)
}

/// Whether a qualifier reads `<artist> Version`, as "G.E.M. Version" does: like "Taylor's
/// Version", the artist's own newer recording of the song.
fn own_version(qualifier: &str, is_artist: impl Fn(&str) -> bool) -> bool {
    qualifier
        .strip_suffix("version")
        .map(str::trim)
        .is_some_and(|name| !name.is_empty() && is_artist(name))
}

/// Whether a qualifier key credits a producer, as `prod. Someone` does.
fn producer(key: &str) -> bool {
    key.split(' ')
        .next()
        .is_some_and(|word| PRODUCER.contains(&word))
}

/// Whether a qualifier key that names no version is still a known suffix of the same
/// recording: `from "Some Film"`, or words of [`SAME`] and years only, such as `mono`,
/// `2009 stereo mix` or `bonus track`.
fn same_recording(key: &str) -> bool {
    let words: Vec<&str> = key.split(' ').filter(|word| !word.is_empty()).collect();
    if words.first() == Some(&"from") {
        return true;
    }
    let year = |word: &str| word.len() == 4 && word.chars().all(|c| c.is_ascii_digit());
    let plain_mix = ["mono", "stereo", "original"]
        .iter()
        .any(|word| words.contains(word));
    !words.is_empty()
        && words.iter().any(|word| !year(word))
        && words.iter().all(|word| SAME.contains(word) || year(word))
        && (!words.contains(&"mix") || plain_mix)
}

/// Whether every word of a qualifier key only promotes the upload.
fn noise(key: &str) -> bool {
    !key.is_empty() && key.split(' ').all(|word| NOISE.contains(&word))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(title: &str) -> Title {
        Title::read(title, |_| false)
    }

    #[test]
    fn a_word_of_the_title_stays_in_the_title() {
        for title in [
            "Stay With Me",
            "Live Forever",
            "Cover Me",
            "Dancing With Myself",
        ] {
            let read = read(title);
            assert_eq!(read.core, text::key(title), "{title}");
            assert!(
                read.guests.is_empty() && read.versions.is_empty(),
                "{title}"
            );
        }
        assert_eq!(read("Remix (I Like The)").core, "remix");
    }

    #[test]
    fn a_credit_moves_out_only_from_the_start_of_a_bracket_or_the_tail() {
        let read_with = read("Old Town Road (feat. Billy Ray Cyrus) [Remix]");
        assert_eq!(read_with.core, "old town road");
        assert_eq!(read_with.guests, ["billy ray cyrus"]);
        assert_eq!(read_with.versions, [Version::Remix]);
        assert_eq!(
            read("Señorita (with Camila Cabello)").guests,
            ["camila cabello"]
        );
        let tail = read("Mood ft. iann dior");
        assert_eq!(tail.core, "mood");
        assert_eq!(tail.guests, ["iann dior"]);
    }

    #[test]
    fn promotion_is_dropped_but_a_video_cut_is_a_version() {
        for title in [
            "Song (Official Music Video)",
            "Song [Official Audio]",
            "Song (Lyric Video) [HD]",
            "Song (Visualizer)",
            "Song (M/V)",
        ] {
            let read = read(title);
            assert_eq!(read.core, "song", "{title}");
            assert!(read.versions.is_empty(), "{title}");
        }
        assert!(read("Song [Explicit]").explicit);
        assert_eq!(
            read("Song (Video Edit)").versions,
            [Version::Edit, Version::Video]
        );
    }

    #[test]
    fn a_version_named_after_the_artist_is_a_new_recording() {
        // G.E.M. recorded 光年之外 again; the catalog names the new one after her
        let is_gem = |name: &str| name == "g.e.m.";
        let rerecorded = Title::read(
            "光年之外 (G.E.M.重生版) - Light Years Away (G.E.M. Version)",
            is_gem,
        );
        assert_eq!(rerecorded.versions, [Version::Rerecorded]);
        assert!(
            Title::read("Cupid (Twin Version)", is_gem)
                .versions
                .is_empty()
        );
    }

    #[test]
    fn every_spelling_of_a_part_reads_alike() {
        let two = core_key("Song Part 2");
        for title in [
            "Song Pt. 2",
            "Song, Part II",
            "Song (Pt. 2)",
            "Song - Part 2",
        ] {
            assert_eq!(read(title).core, two, "{title}");
        }
        assert_ne!(read("Song Part 3").core, two);
        assert_eq!(numbers(&two), ["2"]);
    }

    #[test]
    fn an_artist_before_the_dash_comes_off_only_when_it_is_the_artist() {
        let video = Title::read("Oasis - Live Forever (Official Video)", |name| {
            name == "Oasis"
        });
        assert_eq!(video.core, "live forever");
        assert!(video.versions.is_empty());
        let live = read("Live Forever - Live at Knebworth");
        assert_eq!(live.core, "live forever");
        assert_eq!(live.versions, [Version::Live]);
    }

    #[test]
    fn a_qualifier_nothing_reads_is_kept_apart_from_known_suffixes() {
        for title in [
            "Song (Mono)",
            "Song - 2009 Stereo Mix",
            "Song (Original Mix)",
            "Song (From \"Some Film\")",
            "Song [Bonus Track]",
            "Song (Prod. Someone)",
        ] {
            assert!(read(title).unread.is_empty(), "{title}");
        }
        assert_eq!(read("Song (Something Else)").unread, ["something else"]);
        assert_eq!(read("Song (Mix)").versions, [Version::Remix]);
        assert_eq!(read("Song (1999)").unread, ["1999"]);
    }

    #[test]
    fn identity_keeping_versions_leave_no_mark() {
        for title in [
            "Song - 2011 Remaster",
            "Song (Album Version)",
            "Song (Remastered 2009)",
        ] {
            let read = read(title);
            assert_eq!(read.core, "song", "{title}");
            assert!(read.versions.is_empty() && read.marks.is_empty(), "{title}");
        }
        assert!(read("Song [Clean]").clean);
    }

    #[test]
    fn a_negated_explicit_label_is_not_explicit() {
        for title in ["Song (Clean Non-Explicit Version)", "Song (Non Explicit)"] {
            assert!(!read(title).explicit, "{title}");
        }
        assert!(read("Song (Explicit Version)").explicit);
    }
}
