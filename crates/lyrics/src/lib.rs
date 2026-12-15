//! Lyrics as every source and the app read them: LRC and TTML sheets parsed into lines, shaped
//! and romanised, and the hits of every source ranked against the track that is playing. The
//! sources that serve nothing but lyrics live in `lyric-sources`, and a provider with lyrics of
//! its own fetches them in its own crate.

pub mod catalog;
mod japanese;
pub mod lrc;
mod quality;
mod recording;
pub mod romanize;
mod shape;
pub mod sheet;
pub mod ttml;

use std::collections::HashSet;
use std::time::Duration;

use music::{Lyrics, LyricsHit, LyricsLine, LyricsQuery, LyricsWord};

/// The provider that reads a local file's own tags.
pub const LOCAL: &str = "Local";

/// Plain unsynced lyrics without an LRC header left in the text. [`romanize::Romanizer`] adds
/// the romanization once the sheet is shown.
pub fn plain(text: impl Into<String>) -> Lyrics {
    Lyrics::Plain {
        text: lrc::untagged(&text.into()),
        romanized: None,
    }
}

const CLOSE_ENOUGH: u64 = 3;
const WAY_OFF: u64 = 10;
const TITLE: u32 = 40;
const ARTIST: u32 = 30;
const ALBUM: u32 = 15;
const SYNCED: u32 = 200;
const WORDED: u32 = 400;
const DRIFTED: u32 = 50;
const TRUNCATED: u32 = 500;
const TRUSTED: u32 = 25;
/// The grade of a full synced sheet, of one timed word by word as its source measured when those
/// rank apart, and of such a sheet proven [`excellent`] for the track.
const SYNCED_GRADE: u8 = 2;
const WORDED_GRADE: u8 = 3;
const EXCELLENT_GRADE: u8 = 4;
/// The selectors that ask for text or emoji presentation of a symbol, so `♥` and `♥️` compare
/// equal.
const VARIATION_SELECTORS: [char; 2] = ['\u{fe0e}', '\u{fe0f}'];

/// The service a source's sheets come through, which has to be named with a link back wherever
/// they are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LyricsCredit {
    pub name: &'static str,
    pub url: &'static str,
}

/// The key lrc.red is stored under in the lyrics source settings, kept from when it was named
/// after the Apple Music sheets it serves.
pub const LRC_RED: &str = "Apple Music";
/// lrc.red's terms ask every app that shows its sheets to credit it with a link back.
const LRC_RED_CREDIT: LyricsCredit = LyricsCredit {
    name: "lrc.red",
    url: "https://lrc.red",
};

/// The credit a sheet from `source` has to carry, or `None` when its source asks for none.
pub fn credit(source: &str) -> Option<LyricsCredit> {
    match source {
        LRC_RED => Some(LRC_RED_CREDIT),
        "QQ Music" => Some(LyricsCredit {
            name: "QQ Music",
            url: "https://y.qq.com",
        }),
        "Kuwo" => Some(LyricsCredit {
            name: "Kuwo",
            url: "https://www.kuwo.cn",
        }),
        _ => None,
    }
}

pub fn rank(query: &LyricsQuery, hits: Vec<LyricsHit>) -> Vec<LyricsHit> {
    rank_with_priority(query, hits, &[], false)
}

/// Ranks hits best first and removes duplicates. Synced lyrics beat plain ones, which beat
/// cut-short ones. With `worded_first`, [`excellent`] sheets beat every other kind, then sheets
/// with credible word timing of their own, and a sheet whose word timing is too thin or broken
/// to trust ranks as merely synced. Within one of those kinds the source earlier in `priority`
/// wins, and the match score, which favours credible word timing, settles the rest. Sources
/// missing from `priority` come after the rest. Duplicates are removed after sorting, so the
/// copy that survives is the best graded one. Grading reads the sheets as sources sent them, so
/// call it before [`reshape`], whose filled-in timing never counts as native.
pub fn rank_with_priority(
    query: &LyricsQuery,
    hits: Vec<LyricsHit>,
    priority: &[String],
    worded_first: bool,
) -> Vec<LyricsHit> {
    let position = |source: &str| {
        priority
            .iter()
            .position(|name| name == source)
            .unwrap_or(priority.len())
    };
    let mut scored: Vec<(u8, usize, i64, LyricsHit)> = hits
        .into_iter()
        .filter(|hit| eligible(query, hit))
        .map(|mut hit| {
            let mut native = quality::native(&hit.lyrics, query.duration);
            if worded_first && !native && hit.lyrics.worded() {
                quality::clean(&mut hit.lyrics, query.duration);
                // a sheet held back only by a broken background lane is native once it is gone
                native = quality::native(&hit.lyrics, query.duration);
            }
            (
                grade(query, &hit, worded_first, native),
                position(hit.source),
                scored(query, &hit, native),
                hit,
            )
        })
        .collect();
    scored.sort_by(
        |(left_grade, left_place, left_score, left),
         (right_grade, right_place, right_score, right)| {
            right_grade
                .cmp(left_grade)
                .then_with(|| left_place.cmp(right_place))
                .then_with(|| right_score.cmp(left_score))
                .then_with(|| left.source.cmp(right.source))
                .then_with(|| left.title.cmp(&right.title))
        },
    );

    let mut seen = HashSet::new();
    scored
        .into_iter()
        .map(|(_, _, _, hit)| hit)
        .filter(|hit| seen.insert(fingerprint(&hit.lyrics)))
        .collect()
}

pub fn reshape(hits: &mut [LyricsHit]) {
    let Some(guide) = hits
        .iter()
        .find(|hit| hit.lyrics.synced() && !hit.lyrics.worded())
        .map(|hit| hit.lyrics.clone())
    else {
        return;
    };
    for hit in hits
        .iter_mut()
        .filter(|hit| hit.lyrics.worded() && hit.trust < TRUSTED && !layered(&hit.lyrics))
    {
        if let Some(conformed) = shape::conform(&hit.lyrics, &guide) {
            hit.lyrics = conformed;
        }
    }
}

fn layered(lyrics: &Lyrics) -> bool {
    let Lyrics::Synced { lines } = lyrics else {
        return false;
    };
    lines
        .iter()
        .any(|line| !line.secondary.is_empty() || !line.voice.lead())
}

pub fn eligible(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    matched(query, hit) && !hit.lyrics.is_empty() && !low_quality(&hit.lyrics)
}

/// Whether a hit is the best a source can hand over for the queried track: eligible, timed word
/// by word as its source measured on nearly every sung line, running the length of the track,
/// and known to be the same recording, with the same version labels and a length within a few
/// seconds, or from a source trusted to answer for the track itself when no length is known. A
/// sheet whose words were spread across its lines afterwards, a single timed line, and words
/// piled on one stamp or stamped at zero are never excellent.
pub fn excellent(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    eligible(query, hit) && quality::native(&hit.lyrics, query.duration) && proven(query, hit)
}

/// [`best_kind`] for a hit, which can be checked against the recording too: with `worded_first`
/// only an [`excellent`] hit is the best kind.
pub fn best_hit(query: &LyricsQuery, hit: &LyricsHit, worded_first: bool) -> bool {
    let best = match worded_first {
        true => EXCELLENT_GRADE,
        false => SYNCED_GRADE,
    };
    let native = quality::native(&hit.lyrics, query.duration);
    grade(query, hit, worded_first, native) == best
}

/// Whether an [`excellent`] hit's sheet is full length and for the queried recording, apart from
/// its word timing.
fn proven(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    !hit.instrumental
        && !truncated(&hit.lyrics, query.duration)
        && recording::confirmed(query, &hit.title, hit.album.as_deref())
        && match (hit.duration, query.duration.is_zero()) {
            (Some(duration), false) => {
                duration.as_secs().abs_diff(query.duration.as_secs()) <= CLOSE_ENOUGH
            }
            _ => hit.trust >= TRUSTED,
        }
}

pub fn instrumental(query: &LyricsQuery, hits: &[LyricsHit]) -> bool {
    let matching = || hits.iter().filter(|hit| matched(query, hit));
    matching().any(|hit| hit.instrumental) && !matching().any(|hit| !hit.lyrics.is_empty())
}

/// Whether a hit is for the queried track at all: the same title and artist, no version label
/// in its title or album that the track lacks, and a length close enough when both are known.
/// Ranking and the instrumental check never look at any other hit.
pub fn matched(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    released(
        query,
        &hit.title,
        &hit.artist,
        hit.album.as_deref(),
        hit.duration,
    )
}

/// [`matches`] with the album a source lists the song on, read as [`matched`] reads a hit's, so
/// a song on a live or session record never takes a place a source keeps for its candidates.
pub fn released(
    query: &LyricsQuery,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration: Option<Duration>,
) -> bool {
    if !alike(title, &query.title) || !artists_alike(artist, &query.artist) {
        return false;
    }
    if recording::apart(query, title, album) {
        return false;
    }
    duration.is_none_or(|duration| {
        query.duration.is_zero() || duration.as_secs().abs_diff(query.duration.as_secs()) <= WAY_OFF
    })
}

/// Require the same recording labels in both directions for trial catalogues. An unlabelled
/// studio take cannot stand in for a live recording just because the lengths are close.
pub fn same_recording(
    query: &LyricsQuery,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration: Option<Duration>,
) -> bool {
    if !released(query, title, artist, album, duration)
        || undecorated(title) != undecorated(&query.title)
        || !recording::confirmed(query, title, album)
    {
        return false;
    }
    // A shared guest credit alone can admit a cover. Require the lead credit and
    // reject extra artists, including remixes that only change the artist list.
    let artists = |value: &str| artist_names(value).map(undecorated).collect::<Vec<_>>();
    let wanted = artists(&query.artist);
    let found = artists(artist);
    found.first() == wanted.first()
        && found.iter().all(|name| wanted.contains(name))
        && recording::same_take(query, title, album)
}

/// [`matched`] for a song a source lists before handing over its lyrics, so a source can skip
/// downloading sheets that would be dropped anyway. A title that names another version, such as
/// `(Live)` for a studio track or `(Sped Up)`, is another recording. The music video tags of a
/// YouTube title and remaster labels name none.
pub fn matches(query: &LyricsQuery, title: &str, artist: &str, duration: Option<Duration>) -> bool {
    released(query, title, artist, None, duration)
}

/// How well a hit matches the query, higher being better. Word timing earns its bonus only when
/// it is credible as the source's own.
pub fn score(query: &LyricsQuery, hit: &LyricsHit) -> i64 {
    scored(query, hit, quality::native(&hit.lyrics, query.duration))
}

/// [`score`] with whether the hit's word timing is native already worked out.
fn scored(query: &LyricsQuery, hit: &LyricsHit, native: bool) -> i64 {
    let mut score: i64 = i64::from(hit.trust);
    if let Some(duration) = hit.duration {
        let drift = duration.as_secs().abs_diff(query.duration.as_secs());
        if drift <= CLOSE_ENOUGH {
            score += i64::from(100 - (drift as u32) * 10);
        } else if drift > WAY_OFF {
            score -= i64::from(DRIFTED);
        }
    }
    if alike(&hit.title, &query.title) {
        score += i64::from(TITLE);
    }
    if artists_alike(&hit.artist, &query.artist) {
        score += i64::from(ARTIST);
    }
    if let Some(album) = &query.album
        && let Some(named) = &hit.album
        && alike(named, album)
    {
        score += i64::from(ALBUM);
    }
    if hit.lyrics.synced() {
        score += i64::from(SYNCED);
    }
    if native {
        score += i64::from(WORDED);
    }
    if truncated(&hit.lyrics, query.duration) {
        score -= i64::from(TRUNCATED);
    }
    score
}

/// Whether a sheet is the best kind a source can offer: synced and running the length of the
/// track, and with `worded_first` credibly timed word by word too. Once the preferred source has
/// one, no later answer outranks it. A sheet alone cannot show it is for the same recording, so
/// a caller holding the hit asks [`best_hit`] instead.
pub fn best_kind(query: &LyricsQuery, lyrics: &Lyrics, worded_first: bool) -> bool {
    if truncated(lyrics, query.duration) || !lyrics.synced() {
        return false;
    }
    !worded_first || quality::native(lyrics, query.duration)
}

/// What kind of lyrics a hit is, for ranking: plain below synced, and with `worded_first`
/// synced below credible word timing, below [`excellent`]. A sheet that ends well before the
/// track does counts as the lowest kind whatever its timing. `native` is whether the sheet's
/// word timing is credible as its source's own.
fn grade(query: &LyricsQuery, hit: &LyricsHit, worded_first: bool, native: bool) -> u8 {
    let lyrics = &hit.lyrics;
    if truncated(lyrics, query.duration) {
        return 0;
    }
    if !lyrics.synced() {
        return 1;
    }
    match (worded_first && native, proven(query, hit)) {
        (false, _) => SYNCED_GRADE,
        (true, false) => WORDED_GRADE,
        (true, true) => EXCELLENT_GRADE,
    }
}

fn truncated(lyrics: &Lyrics, duration: Duration) -> bool {
    let Some(span) = lyrics.span() else {
        return false;
    };
    !duration.is_zero() && span.as_secs_f64() < duration.as_secs_f64() * 0.6
}

fn low_quality(lyrics: &Lyrics) -> bool {
    let Lyrics::Synced { lines } = lyrics else {
        return false;
    };
    let texts = lines.iter().flat_map(|line| {
        std::iter::once(line.text.as_str()).chain(
            line.secondary
                .iter()
                .map(|secondary| secondary.text.as_str()),
        )
    });
    let (total, noisy) = texts.fold((0usize, 0usize), |(total, noisy), text| {
        (total + 1, noisy + usize::from(stretched_shout(text)))
    });
    noisy >= 3 && noisy.saturating_mul(6) >= total
}

fn stretched_shout(text: &str) -> bool {
    let mut uppercase = false;
    let mut lowercase = false;
    let mut previous = None;
    let mut run = 0usize;
    let mut longest = 0usize;
    for letter in text.chars().filter(|letter| letter.is_alphabetic()) {
        uppercase |= letter.is_uppercase();
        lowercase |= letter.is_lowercase();
        let folded = letter.to_lowercase().next().unwrap_or(letter);
        if previous == Some(folded) {
            run += 1;
        } else {
            previous = Some(folded);
            run = 1;
        }
        longest = longest.max(run);
    }
    uppercase && !lowercase && longest >= 3
}

/// What two sheets share when they are the same lyrics: their letters and digits, lowercased,
/// behind what kind of sheet they are. It is written into one buffer sized for the whole sheet.
fn fingerprint(lyrics: &Lyrics) -> String {
    let trim = |print: &mut String, text: &str| {
        print.extend(
            text.chars()
                .filter(|letter| letter.is_alphanumeric())
                .flat_map(char::to_lowercase),
        );
    };
    match lyrics {
        Lyrics::Plain { text, .. } => {
            let mut print = String::with_capacity(text.len() + 6);
            print.push_str("plain:");
            trim(&mut print, text);
            print
        }
        Lyrics::Synced { lines } => {
            let worded = lines.iter().any(LyricsLine::worded);
            let texts = || {
                lines.iter().flat_map(|line| {
                    std::iter::once(line.text.as_str()).chain(
                        line.secondary
                            .iter()
                            .map(|secondary| secondary.text.as_str()),
                    )
                })
            };
            let mut print = String::with_capacity(texts().map(str::len).sum::<usize>() + 13);
            print.push_str(match worded {
                true => "synced:true:",
                false => "synced:false:",
            });
            for text in texts() {
                trim(&mut print, text);
            }
            print
        }
    }
}

fn alike(left: &str, right: &str) -> bool {
    let (left, right) = (undecorated(left), undecorated(right));
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let (short, long) = match left.len() <= right.len() {
        true => (&left, &right),
        false => (&right, &left),
    };
    long.contains(short.as_str()) && short.len() * 2 >= long.len()
}

fn artists_alike(left: &str, right: &str) -> bool {
    alike(left, right)
        || artist_names(left).any(|left| artist_names(right).any(|right| alike(left, right)))
}

fn artist_names(artists: &str) -> impl Iterator<Item = &str> {
    artists
        .split([',', '&', ';'])
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
}

/// A title or name folded for comparison: the lowercase letters and digits outside brackets and
/// before any ` - ` suffix. A name wholly in brackets, such as `(Interlude)`, keeps the outermost
/// text they hold, and one with no letter or digit, such as `☆♥`, keeps its other visible
/// characters instead, so each still matches itself.
pub(crate) fn undecorated(text: &str) -> String {
    let text = text.split(" - ").next().unwrap_or(text);
    let mut depth = 0usize;
    let nested: Vec<(usize, char)> = text
        .chars()
        .filter_map(|letter| match letter {
            '(' | '[' => {
                depth += 1;
                None
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                None
            }
            _ => Some((depth, letter)),
        })
        .collect();
    let shallowest = nested
        .iter()
        .filter(|(_, letter)| !letter.is_whitespace() && !VARIATION_SELECTORS.contains(letter))
        .map(|&(depth, _)| depth)
        .min()
        .unwrap_or(0);
    let bare: Vec<char> = nested
        .into_iter()
        .filter(|&(depth, _)| depth == shallowest)
        .map(|(_, letter)| letter)
        .collect();
    let letters: String = bare
        .iter()
        .filter(|letter| letter.is_alphanumeric())
        .flat_map(|letter| letter.to_lowercase())
        .collect();
    if !letters.is_empty() {
        return letters;
    }
    bare.into_iter()
        .filter(|symbol| !symbol.is_whitespace() && !VARIATION_SELECTORS.contains(symbol))
        .collect()
}

pub fn active(lines: &[LyricsLine], at: Duration) -> Option<usize> {
    lines.iter().rposition(|line| line.start <= at)
}

pub fn active_word(words: &[LyricsWord], at: Duration) -> Option<usize> {
    words
        .iter()
        .rposition(|word| word.start <= at)
        .filter(|index| at < words[*index].end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use music::{Lyrics, Voice};

    fn hit(title: &str, artist: &str, seconds: u64, synced: bool) -> LyricsHit {
        LyricsHit {
            source: "test",
            trust: 0,
            lyrics: match synced {
                true => Lyrics::Synced {
                    lines: vec![line(0, seconds.saturating_sub(2), title)].into(),
                },
                false => crate::plain(format!("la {title}")),
            },
            instrumental: false,
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: None,
            duration: Some(Duration::from_secs(seconds)),
            writers: Vec::new(),
        }
    }

    fn line(start: u64, end: u64, text: &str) -> LyricsLine {
        LyricsLine {
            start: Duration::from_secs(start),
            end: Some(Duration::from_secs(end)),
            text: text.to_owned(),
            romanized: None,
            words: None,
            secondary: Vec::new(),
            voice: Voice::Lead,
        }
    }

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Jaded".to_owned(),
            artist: "Spiritbox".to_owned(),
            album: None,
            duration: Duration::from_secs(263),
            track: None,
        }
    }

    const PHRASE: [(u64, u64, &str); 4] = [
        (0, 310, "alpha "),
        (370, 820, "bravo "),
        (910, 1430, "charlie "),
        (1520, 2300, "delta"),
    ];

    /// A line starting `at` seconds in whose words are timed as a source measured them.
    fn timed(at: u64, words: &[(u64, u64, &str)]) -> LyricsLine {
        let base = Duration::from_secs(at);
        let words: Vec<LyricsWord> = words
            .iter()
            .map(|(start, end, text)| LyricsWord {
                start: base + Duration::from_millis(*start),
                end: base + Duration::from_millis(*end),
                text: (*text).to_owned(),
            })
            .collect();
        LyricsLine {
            start: base,
            end: words.last().map(|word| word.end),
            text: words.iter().map(|word| word.text.as_str()).collect(),
            romanized: None,
            words: Some(words),
            secondary: Vec::new(),
            voice: Voice::Lead,
        }
    }

    fn sheet(lines: Vec<LyricsLine>) -> Lyrics {
        Lyrics::Synced {
            lines: lines.into(),
        }
    }

    /// Twelve lines every twenty seconds, each timed word by word as `words` say.
    fn sung(words: &[(u64, u64, &str)]) -> Lyrics {
        sheet((0..12).map(|index| timed(5 + index * 20, words)).collect())
    }

    /// A hit for `title` by Spiritbox of `seconds`, with measured word timing on every line.
    fn measured(title: &str, seconds: u64) -> LyricsHit {
        LyricsHit {
            lyrics: sung(&PHRASE),
            ..hit(title, "Spiritbox", seconds, true)
        }
    }

    #[test]
    fn measured_word_timing_is_excellent() {
        assert!(excellent(&query(), &measured("Jaded", 263)));
        assert!(excellent(&query(), &measured("Jaded", 261)));
    }

    #[test]
    fn syllables_cjk_and_duets_stay_excellent() {
        let syllables = sung(&[
            (0, 240, "Beau"),
            (260, 410, "ti"),
            (430, 800, "ful "),
            (950, 1700, "day"),
        ]);
        let cjk = sung(&[
            (0, 280, "君"),
            (300, 520, "の"),
            (560, 900, "名"),
            (960, 1600, "は"),
        ]);
        let duet = sheet(
            (0..12)
                .map(|index| {
                    let mut line = timed(5 + index * 20, &PHRASE);
                    if index % 2 == 1 {
                        line.voice = Voice::Counter;
                        // the second voice comes in before the first finishes
                        line.start -= Duration::from_secs(19);
                        for word in line.words.iter_mut().flatten() {
                            word.start -= Duration::from_secs(19);
                            word.end -= Duration::from_secs(19);
                        }
                    }
                    let echo = timed(5 + index * 20 + 2, &[(500, 900, "(ooh)")]);
                    line.secondary.push(music::LyricsLane {
                        start: echo.start,
                        end: echo.end,
                        text: echo.text,
                        romanized: None,
                        words: echo.words,
                    });
                    line
                })
                .collect(),
        );

        for (name, lyrics) in [("syllables", syllables), ("cjk", cjk), ("duet", duet)] {
            let found = LyricsHit {
                lyrics,
                ..hit("Jaded", "Spiritbox", 263, true)
            };
            assert!(excellent(&query(), &found), "{name}");
        }
    }

    #[test]
    fn broken_word_timing_is_never_excellent() {
        let whole_lines = sung(&[(0, 2300, "alpha bravo charlie delta")]);
        let piled = sung(&[
            (0, 300, "alpha "),
            (0, 300, "bravo "),
            (0, 300, "charlie "),
            (0, 300, "delta"),
        ]);
        let instant = sung(&[
            (0, 0, "alpha "),
            (370, 370, "bravo "),
            (910, 910, "charlie "),
            (1520, 2300, "delta"),
        ]);
        let zeroed = sheet(
            (0..12)
                .map(|index| {
                    let mut line = timed(5 + index * 20, &PHRASE);
                    for word in line.words.iter_mut().flatten() {
                        word.start = Duration::ZERO;
                        word.end = Duration::ZERO;
                    }
                    line
                })
                .collect(),
        );
        let spread = sung(&[
            (0, 500, "alpha "),
            (500, 1000, "bravo "),
            (1000, 1700, "charlie "),
            (1700, 2200, "delta"),
        ]);
        let wrong_words = sung(&[
            (0, 310, "nothing "),
            (370, 820, "like "),
            (910, 1430, "the "),
            (1520, 2300, "line"),
        ]);
        let mut wrong_words_lines = match wrong_words {
            Lyrics::Synced { lines } => lines.to_vec(),
            Lyrics::Plain { .. } => unreachable!(),
        };
        for line in &mut wrong_words_lines {
            line.text = "alpha bravo charlie delta echo foxtrot".to_owned();
        }
        let thin = sheet(
            (0..12)
                .map(|index| match index {
                    0 => timed(5, &PHRASE),
                    _ => line(5 + index * 20, 7 + index * 20, "alpha bravo charlie delta"),
                })
                .collect(),
        );
        let past_the_end = sheet(
            (0..12)
                .map(|index| timed(5 + index * 24, &PHRASE))
                .collect(),
        );

        for (name, lyrics) in [
            ("whole lines", whole_lines),
            ("piled", piled),
            ("instant", instant),
            ("zeroed", zeroed),
            ("spread", spread),
            ("wrong words", sheet(wrong_words_lines)),
            ("thin", thin),
            ("past the end", past_the_end),
        ] {
            let found = LyricsHit {
                lyrics,
                ..hit("Jaded", "Spiritbox", 263, true)
            };
            assert!(!excellent(&query(), &found), "{name}");
        }
    }

    #[test]
    fn an_unproven_recording_is_not_excellent() {
        let mut drifted = measured("Jaded", 268);
        assert!(!excellent(&query(), &drifted));
        assert!(eligible(&query(), &drifted));

        drifted.duration = None;
        assert!(!excellent(&query(), &drifted));
        drifted.trust = TRUSTED;
        assert!(excellent(&query(), &drifted));

        let mut short = query();
        short.duration = Duration::from_secs(600);
        assert!(!excellent(&short, &measured("Jaded", 600)));

        let mut quiet = measured("Jaded", 263);
        quiet.instrumental = true;
        assert!(!excellent(&query(), &quiet));
    }

    #[test]
    fn another_version_of_the_song_is_rejected() {
        for title in [
            "Jaded (Live)",
            "Jaded - Live at Wembley",
            "Jaded (Sped Up)",
            "Jaded (Acoustic)",
            "Jaded (Remix)",
            "Jaded (Instrumental)",
        ] {
            assert!(!matched(&query(), &measured(title, 263)), "{title}");
        }
        let mut live_album = measured("Jaded", 263);
        live_album.album = Some("Live in London".to_owned());
        assert!(!matched(&query(), &live_album));

        for title in ["Jaded (Remastered 2024)", "Jaded (Official Music Video)"] {
            assert!(excellent(&query(), &measured(title, 263)), "{title}");
        }
    }

    #[test]
    fn a_live_track_accepts_a_live_sheet_and_keeps_an_unlabelled_one_as_a_fallback() {
        let mut live = query();
        live.title = "Jaded (Official Live Video)".to_owned();

        assert!(excellent(&live, &measured("Jaded (Live)", 263)));
        let unlabelled = measured("Jaded", 263);
        assert!(eligible(&live, &unlabelled));
        assert!(!excellent(&live, &unlabelled));
        assert!(!matched(&live, &measured("Jaded (Acoustic)", 263)));
    }

    #[test]
    fn excellent_leads_with_fallbacks_kept_behind_it() {
        let mut unproven = measured("Jaded", 263);
        unproven.duration = None;
        unproven.lyrics = sung(&[
            (0, 280, "other "),
            (330, 800, "words "),
            (900, 1400, "sung "),
            (1500, 2200, "here"),
        ]);
        let mut spoof = hit("Jaded", "Spiritbox", 263, true);
        spoof.lyrics = sung(&[(0, 2300, "one long stamp per line")]);
        let synced = hit("Jaded", "Spiritbox", 263, true);
        let plain = hit("Jaded", "Spiritbox", 263, false);
        let best = measured("Jaded", 263);

        let ranked = rank_with_priority(
            &query(),
            vec![plain, spoof, synced, unproven, best.clone()],
            &[],
            true,
        );

        assert_eq!(ranked.len(), 5);
        assert_eq!(ranked[0], best);
        assert!(best_hit(&query(), &ranked[0], true));
        assert!(!best_hit(&query(), &ranked[1], true));
        assert_eq!(ranked[1].duration, None);
        assert!(ranked[2..4].iter().all(|hit| !hit.lyrics.worded()));
        assert!(!ranked[4].lyrics.synced());
    }

    #[test]
    fn a_padded_line_end_does_not_erase_the_other_lines_word_timing() {
        let mut hit = measured("Jaded", 263);
        let Lyrics::Synced { lines } = &mut hit.lyrics else {
            unreachable!()
        };
        let last = std::sync::Arc::make_mut(lines).last_mut().unwrap();
        last.words = None;
        last.end = Some(Duration::from_secs(280));
        let ranked = rank_with_priority(&query(), vec![hit], &[], true);
        assert!(excellent(&query(), &ranked[0]));
    }

    #[test]
    fn cleaning_an_overrun_cannot_certify_a_longer_recording() {
        let mut hit = measured("Jaded", 263);
        let Lyrics::Synced { lines } = &mut hit.lyrics else {
            unreachable!()
        };
        let last = std::sync::Arc::make_mut(lines).last_mut().unwrap();
        last.end = None;
        last.words.as_mut().unwrap().last_mut().unwrap().end = Duration::from_secs(280);
        let ranked = rank_with_priority(&query(), vec![hit], &[], true);
        assert!(ranked[0].lyrics.synced());
        assert!(!excellent(&query(), &ranked[0]));
    }

    #[test]
    fn a_sheet_cleaned_of_broken_lanes_is_graded_again() {
        let mut lanes = measured("Jaded", 263);
        let Lyrics::Synced { lines } = &mut lanes.lyrics else {
            unreachable!()
        };
        for line in std::sync::Arc::make_mut(lines) {
            // a background word held for half a minute is a stamp of something else
            let echo = timed(line.start.as_secs(), &[(500, 30_500, "(ooh)")]);
            line.secondary.push(music::LyricsLane {
                start: echo.start,
                end: echo.end,
                text: echo.text,
                romanized: None,
                words: echo.words,
            });
        }
        assert!(!excellent(&query(), &lanes));
        let mut synced = hit("Jaded", "Spiritbox", 263, true);
        synced.source = "First";

        let ranked = rank_with_priority(
            &query(),
            vec![synced, lanes],
            &["First".to_owned(), "test".to_owned()],
            true,
        );

        assert_eq!(ranked[0].source, "test");
        assert!(best_hit(&query(), &ranked[0], true));
        let Lyrics::Synced { lines } = &ranked[0].lyrics else {
            unreachable!()
        };
        assert!(lines.iter().all(|line| line.secondary[0].words.is_none()));
    }

    #[test]
    fn a_live_album_song_never_takes_a_candidate_place() {
        assert!(released(
            &query(),
            "Jaded",
            "Spiritbox",
            Some("Eternal Blue"),
            None
        ));
        assert!(!released(
            &query(),
            "Jaded",
            "Spiritbox",
            Some("Live in London"),
            None
        ));
        let mut korean = query();
        korean.title = "Jaded (Korean Ver.)".to_owned();
        assert!(!released(
            &korean,
            "Jaded (Japanese Ver.)",
            "Spiritbox",
            None,
            None
        ));
        assert!(!excellent(&korean, &measured("Jaded (Japanese Ver.)", 263)));
        assert!(excellent(&korean, &measured("Jaded (Korean Version)", 263)));
    }

    #[test]
    fn the_excellent_copy_survives_deduplication() {
        let mut unproven = measured("Jaded", 263);
        unproven.duration = None;
        unproven.source = "Alpha";
        let mut best = measured("Jaded", 263);
        best.source = "Zulu";

        let ranked = rank_with_priority(&query(), vec![unproven, best], &[], true);

        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].source, "Zulu");
    }

    #[test]
    fn the_closest_duration_wins() {
        let hits = vec![
            hit("Jaded", "Spiritbox", 200, true),
            hit("Jaded", "Spiritbox", 263, false),
        ];
        let ranked = rank(&query(), hits);
        assert_eq!(ranked[0].duration, Some(Duration::from_secs(263)));
    }

    #[test]
    fn synced_breaks_a_tie() {
        let hits = vec![
            hit("Jaded", "Spiritbox", 263, false),
            hit("Jaded", "Spiritbox", 263, true),
        ];
        let ranked = rank(&query(), hits);
        assert!(ranked[0].lyrics.synced());
    }

    #[test]
    fn a_wrong_track_falls_behind() {
        let hits = vec![
            hit("Something Else", "Nobody", 263, true),
            hit("Jaded", "Spiritbox", 261, false),
        ];
        let ranked = rank(&query(), hits);
        assert_eq!(ranked[0].title, "Jaded");
        assert_eq!(ranked.len(), 1);
    }

    #[test]
    fn karaoke_cannot_rescue_the_wrong_artist() {
        let mut wrong = hit("Jaded", "Aerosmith", 263, true);
        let Lyrics::Synced { lines } = &wrong.lyrics else {
            unreachable!()
        };
        let mut lines = lines.to_vec();
        lines[0].words = Some(vec![LyricsWord {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            text: "wrong song".to_owned(),
        }]);
        wrong.lyrics = Lyrics::Synced {
            lines: lines.into(),
        };

        let ranked = rank(&query(), vec![wrong, hit("Jaded", "Spiritbox", 263, false)]);

        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].artist, "Spiritbox");
    }

    #[test]
    fn noisy_karaoke_cannot_beat_clean_lyrics() {
        let mut noisy = hit("In Waves", "Trivium", 302, true);
        let mut lines: Vec<LyricsLine> = (0..12)
            .map(|index| line(index, index + 1, "Pulling everyone down with me"))
            .collect();
        for text in ["IN WAVESSSSS!", "PERPETUALLYYY!!!", "AHHHHHHH!!!!!"] {
            let mut shouted = line(lines.len() as u64, lines.len() as u64 + 1, text);
            shouted.words = Some(vec![LyricsWord {
                start: shouted.start,
                end: shouted.end.expect("the test line has an end"),
                text: text.to_owned(),
            }]);
            lines.push(shouted);
        }
        noisy.lyrics = Lyrics::Synced {
            lines: lines.into(),
        };

        let query = LyricsQuery {
            title: "In Waves".to_owned(),
            artist: "Trivium".to_owned(),
            album: Some("In Waves".to_owned()),
            duration: Duration::from_secs(302),
            track: None,
        };
        let ranked = rank(&query, vec![noisy, hit("In Waves", "Trivium", 302, true)]);

        assert_eq!(ranked.len(), 1);
        assert!(!low_quality(&ranked[0].lyrics));
    }

    #[test]
    fn one_stylized_shout_does_not_reject_an_otherwise_clean_sheet() {
        let mut lines: Vec<LyricsLine> = (0..12)
            .map(|index| line(index, index + 1, "ordinary line"))
            .collect();
        lines.push(line(12, 13, "NOOO!!!"));

        assert!(!low_quality(&Lyrics::Synced {
            lines: lines.into()
        }));
    }

    #[test]
    fn a_title_wholly_in_brackets_matches_itself() {
        for (title, found, matches) in [
            ("(Interlude)", "[Interlude]", true),
            ("(Interlude)", "(Outro)", false),
            ("((Interlude)\u{fe0f})", "Interlude", true),
            ("(Interlude (Acoustic))", "Interlude (Acoustic)", true),
            ("(Interlude - Acoustic)", "Interlude - Acoustic", true),
            (
                "(Interlude (Acoustic))",
                "(Interlude (Acoustic)) - Single",
                true,
            ),
        ] {
            assert_eq!(alike(title, found), matches, "{title} against {found}");
        }
    }

    #[test]
    fn a_title_of_symbols_alone_matches_itself() {
        let query = LyricsQuery {
            title: "☆♥".to_owned(),
            ..query()
        };

        let ranked = rank(
            &query,
            vec![
                hit("😂", "Spiritbox", 263, true),
                hit("☆ ♥\u{fe0f}", "Spiritbox", 263, false),
            ],
        );

        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].title, "☆ ♥\u{fe0f}");
    }

    #[test]
    fn a_same_length_song_by_the_same_artist_is_still_rejected() {
        let query = LyricsQuery {
            title: "Versailles".to_owned(),
            artist: "Pinback".to_owned(),
            album: Some("Nautical Antiques".to_owned()),
            duration: Duration::from_secs(213),
            track: None,
        };

        let ranked = rank(
            &query,
            vec![
                hit("Loro", "Pinback", 214, true),
                hit("Versailles", "Pinback", 213, false),
            ],
        );

        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].title, "Versailles");
    }

    #[test]
    fn a_different_recording_is_not_treated_as_the_same_track() {
        let ranked = rank(
            &query(),
            vec![
                hit("Jaded", "Spiritbox", 220, true),
                hit("Jaded", "Spiritbox", 263, false),
            ],
        );

        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].duration, Some(Duration::from_secs(263)));
    }

    #[test]
    fn one_shared_artist_is_enough_for_a_collaboration() {
        let mut query = query();
        query.artist = "Spiritbox, Megan Thee Stallion".to_owned();

        let ranked = rank(&query, vec![hit("Jaded", "Spiritbox", 263, false)]);

        assert_eq!(ranked.len(), 1);
    }

    #[test]
    fn worded_beats_merely_synced() {
        let ranked = rank(
            &query(),
            vec![hit("Jaded", "Spiritbox", 263, true), measured("Jaded", 263)],
        );
        assert!(ranked[0].lyrics.worded());
    }

    #[test]
    fn one_timed_line_earns_no_word_bonus() {
        let mut spoof = hit("Jaded", "Spiritbox", 263, true);
        spoof.lyrics = Lyrics::Synced {
            lines: vec![LyricsLine {
                words: Some(vec![LyricsWord {
                    start: Duration::ZERO,
                    end: Duration::from_secs(1),
                    text: "another take".to_owned(),
                }]),
                ..line(0, 261, "another take")
            }]
            .into(),
        };

        assert!(score(&query(), &spoof) < score(&query(), &measured("Jaded", 263)));
        assert!(!excellent(&query(), &spoof));
    }

    #[test]
    fn a_matching_album_pulls_ahead() {
        let mut named = hit("Jaded", "Spiritbox", 263, true);
        named.album = Some("Eternal Blue".to_owned());
        let mut plain = hit("Jaded", "Spiritbox", 263, true);
        plain.lyrics = Lyrics::Synced {
            lines: vec![line(0, 261, "a different upload")].into(),
        };

        let mut query = query();
        query.album = Some("Eternal Blue".to_owned());
        let ranked = rank(&query, vec![plain, named]);
        assert_eq!(ranked[0].album.as_deref(), Some("Eternal Blue"));
    }

    #[test]
    fn a_truncated_sync_falls_behind() {
        let mut cut = hit("Jaded", "Spiritbox", 263, true);
        cut.lyrics = Lyrics::Synced {
            lines: vec![line(0, 40, "stops far too early")].into(),
        };

        let ranked = rank(&query(), vec![cut, hit("Jaded", "Spiritbox", 263, true)]);
        assert!(ranked[0].lyrics.span() > Some(Duration::from_secs(200)));
    }

    #[test]
    fn equal_hits_keep_a_stable_order() {
        let mut left = hit("Jaded", "Spiritbox", 263, true);
        left.source = "Beta";
        let mut right = left.clone();
        right.source = "Alpha";
        right.lyrics = Lyrics::Synced {
            lines: vec![line(0, 261, "a different upload")].into(),
        };

        let ranked = rank(&query(), vec![left.clone(), right.clone()]);
        let reversed = rank(&query(), vec![right, left]);
        assert_eq!(ranked[0].source, "Alpha");
        assert_eq!(reversed[0].source, "Alpha");
    }

    #[test]
    fn twin_uploads_collapse_into_one() {
        let hits = vec![
            hit("Jaded", "Spiritbox", 263, true),
            hit("Jaded", "Spiritbox", 263, true),
        ];
        assert_eq!(rank(&query(), hits).len(), 1);
    }

    #[test]
    fn trust_settles_an_otherwise_even_match() {
        let mut direct = hit("Jaded", "Spiritbox", 263, true);
        direct.trust = 25;
        direct.lyrics = Lyrics::Synced {
            lines: vec![line(0, 261, "a different upload")].into(),
        };
        direct.source = "Direct";

        let ranked = rank(&query(), vec![hit("Jaded", "Spiritbox", 263, true), direct]);
        assert_eq!(ranked[0].source, "Direct");
    }

    #[test]
    fn a_short_title_does_not_match_a_long_one() {
        assert!(alike("Don't Stop", "dont stop"));
        assert!(alike("Jaded", "JADED"));
        assert!(!alike("Jaded", "Rotoscope"));
        assert!(!alike("Love", "Love Story (Taylor's Version)"));
        assert!(alike("Jaded", "Jaded - Single"));
        assert!(alike("Jaded (Remastered 2024)", "Jaded"));
        assert!(alike("Love Story", "Love Story (Taylor's Version)"));
    }

    #[test]
    fn the_active_line_follows_the_clock() {
        let lines = vec![line(0, 5, "one"), line(5, 9, "two")];
        assert_eq!(active(&lines, Duration::from_secs(2)), Some(0));
        assert_eq!(active(&lines, Duration::from_secs(6)), Some(1));
        assert_eq!(active(&lines, Duration::from_secs(30)), Some(1));
    }

    #[test]
    fn a_sung_line_holds_until_the_next_one_starts() {
        let mut padded = line(0, 12, "one");
        padded.words = Some(vec![LyricsWord {
            start: Duration::ZERO,
            end: Duration::from_secs(5),
            text: "one".to_owned(),
        }]);

        assert_eq!(
            active(std::slice::from_ref(&padded), Duration::from_secs(4)),
            Some(0)
        );
        assert_eq!(
            active(std::slice::from_ref(&padded), Duration::from_secs(8)),
            Some(0)
        );

        let pair = vec![padded, line(10, 14, "two")];
        assert_eq!(active(&pair, Duration::from_secs(8)), Some(0));
        assert_eq!(active(&pair, Duration::from_secs(10)), Some(1));
    }

    #[test]
    fn the_active_word_follows_the_clock() {
        let words = vec![
            LyricsWord {
                start: Duration::from_millis(0),
                end: Duration::from_millis(400),
                text: "one ".to_owned(),
            },
            LyricsWord {
                start: Duration::from_millis(400),
                end: Duration::from_millis(900),
                text: "two".to_owned(),
            },
        ];
        assert_eq!(active_word(&words, Duration::from_millis(100)), Some(0));
        assert_eq!(active_word(&words, Duration::from_millis(500)), Some(1));
        assert_eq!(active_word(&words, Duration::from_millis(2000)), None);
    }
}
