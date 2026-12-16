//! Lyrics as every source and the app read them: LRC and TTML sheets parsed into lines, shaped
//! and romanised, and the hits of every source ranked against the track that is playing. The
//! sources that serve nothing but lyrics live in `lyric-sources`, and a provider with lyrics of
//! its own fetches them in its own crate.

pub mod catalog;
mod japanese;
pub mod lrc;
mod quality;
mod recording;
mod selection;
pub use quality::line_end;
pub use selection::Selection;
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
/// The selectors that ask for text or emoji presentation of a symbol, so `♥` and `♥️` compare
/// equal.
const VARIATION_SELECTORS: [char; 2] = ['\u{fe0e}', '\u{fe0f}'];
/// Unbracketed guest credits, lowercase, that end a title or part an artist credit.
const CREDITS: [&str; 5] = [" feat. ", " feat ", " ft. ", " ft ", " featuring "];

/// Quality of an eligible sheet, ordered as in automatic selection. A synced sheet for
/// an uncertain recording is a fallback behind line timing for a matching recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Grade {
    Truncated,
    Plain,
    Uncertain,
    Synced,
    Worded,
    Excellent,
}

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
/// cut-short ones. With `worded_first`, prefer timing for the right recording, then credible
/// word timing. A different duration or an omitted version can leave even a word-timed sheet
/// behind a line-synced match. Within one grade the source earlier in `priority`
/// wins, followed by the match score. For equally strong matches prefer a sheet with its
/// own vocal parts and writer credits, without borrowing from a different take. Sources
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
    let mut scored: Vec<(Grade, usize, i64, LyricsHit)> = hits
        .into_iter()
        .filter(|hit| eligible(query, hit))
        .map(|mut hit| {
            let native = match worded_first {
                true => quality::prepare(hit.source, &mut hit.lyrics, query.duration),
                false => quality::native(&hit.lyrics, query.duration),
            };
            (
                grade(query, &hit, &hit.lyrics, worded_first, native),
                position(hit.source),
                scored(query, &hit, native),
                hit,
            )
        })
        .collect();
    let detail = |grade: Grade, hit: &LyricsHit| {
        (grade == Grade::Excellent).then(|| (layered(&hit.lyrics), !hit.writers.is_empty()))
    };
    scored.sort_by(
        |(left_grade, left_place, left_score, left),
         (right_grade, right_place, right_score, right)| {
            right_grade
                .cmp(left_grade)
                .then_with(|| left_place.cmp(right_place))
                .then_with(|| right_score.cmp(left_score))
                .then_with(|| detail(*right_grade, right).cmp(&detail(*left_grade, left)))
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

/// Whether automatic display would retain credible word timing, independent
/// of recording eligibility, track coverage and competing copies of the text.
pub fn native_timing(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    quality::prepare(hit.source, &mut hit.lyrics.clone(), query.duration)
}

/// Whether a hit is the best a source can hand over for the queried track: eligible, timed word
/// by word as its source measured on nearly every sung line, running the length of the track,
/// and known to be the same recording, with the same version labels and a length within a few
/// seconds, or from a source trusted to answer for the track itself when no length is known. A
/// sheet whose words were spread across its lines afterwards, a single timed line, and words
/// piled on one stamp or stamped at zero are never excellent.
pub fn excellent(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    eligible(query, hit) && automatic_grade(query, hit) == Grade::Excellent
}

/// Clean only the display copy of a frozen approval, using the automatic ranker's
/// timing rules without replacing the owner's choice or its source identity.
pub fn prepare_approval(lyrics: &mut Lyrics, duration: Duration) {
    quality::clean(lyrics, duration);
}

/// [`best_kind`] for a hit, which can be checked against the recording too: with `worded_first`
/// only an [`excellent`] hit is the best kind.
pub fn best_hit(query: &LyricsQuery, hit: &LyricsHit, worded_first: bool) -> bool {
    match worded_first {
        true => excellent(query, hit),
        false => eligible(query, hit) && best_kind(query, &hit.lyrics, false),
    }
}

/// A close length cannot confirm a different take. Missing length alone is not a mismatch.
fn fits_recording(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    !hit.instrumental
        && hit.duration.is_none_or(|length| {
            query.duration.is_zero()
                || length.abs_diff(query.duration) <= Duration::from_secs(CLOSE_ENOUGH)
        })
        && recording::confirmed(query, &hit.title, hit.album.as_deref())
}

/// Without a pair of durations only trusted sources can establish an excellent match.
fn trusted_length(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    (hit.duration.is_some() && !query.duration.is_zero()) || hit.trust >= TRUSTED
}

/// Only a sheet playback can actually show can displace a confirmed instrumental.
pub fn instrumental(query: &LyricsQuery, hits: &[LyricsHit]) -> bool {
    hits.iter()
        .any(|hit| hit.instrumental && matched(query, hit))
        && !hits.iter().any(|hit| eligible(query, hit))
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

/// Require the performance labels in both directions when saving a source's answer
/// for this request. The same recording may include an extra guest credit.
pub fn same_performance(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    matched(query, hit) && recording::same_performance(query, &hit.title, hit.album.as_deref())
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
    if !titles_alike(title, &query.title) || !artists_alike(artist, &query.artist) {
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
    if let Some(duration) = hit.duration.filter(|_| !query.duration.is_zero()) {
        let drift = duration.as_secs().abs_diff(query.duration.as_secs());
        if drift <= CLOSE_ENOUGH {
            score += i64::from(100 - (drift as u32) * 10);
        } else if drift > WAY_OFF {
            score -= i64::from(DRIFTED);
        }
    }
    if titles_alike(&hit.title, &query.title) {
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

/// Apply the same timing checks to a source's early-stop decision and the ranked copy.
pub fn automatic_grade(query: &LyricsQuery, hit: &LyricsHit) -> Grade {
    if !hit.lyrics.synced() {
        return Grade::Plain;
    }
    let mut lyrics = hit.lyrics.clone();
    let native = quality::prepare(hit.source, &mut lyrics, query.duration);
    grade(query, hit, &lyrics, true, native)
}

/// What kind of lyrics a hit is, for ranking: plain below synced, and with `worded_first`
/// synced below credible word timing, below [`excellent`]. A sheet that ends well before the
/// track does counts as the lowest kind whatever its timing. `native` is whether the sheet's
/// word timing is credible as its source's own.
fn grade(
    query: &LyricsQuery,
    hit: &LyricsHit,
    lyrics: &Lyrics,
    worded_first: bool,
    native: bool,
) -> Grade {
    if truncated(lyrics, query.duration) {
        return Grade::Truncated;
    }
    if !lyrics.synced() {
        return Grade::Plain;
    }
    if !worded_first {
        return Grade::Synced;
    }
    // Timing for an unconfirmed take is a fallback even behind line timing for this recording.
    if !fits_recording(query, hit) {
        return Grade::Uncertain;
    }
    if !native {
        return Grade::Synced;
    }
    match trusted_length(query, hit) && !quality::starts_only(hit.source, lyrics) {
        true => Grade::Excellent,
        false => Grade::Worded,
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

/// Whether two titles name the same song for [`released`]: equal once folded and once a guest
/// credit written into the title, such as `Song feat. Guest`, is set aside. Unlike [`alike`], a
/// title that merely contains the other, such as `Hello` in `Hello World`, is another song.
fn titles_alike(left: &str, right: &str) -> bool {
    let (left, right) = (
        undecorated(uncredited(left)),
        undecorated(uncredited(right)),
    );
    !left.is_empty() && left == right
}

/// A title up to any unbracketed guest credit, such as the `Song` of `Song feat. Guest`.
fn uncredited(title: &str) -> &str {
    let credit_at = |index: usize| {
        CREDITS.iter().any(|credit| {
            title[index..]
                .get(..credit.len())
                .is_some_and(|text| text.eq_ignore_ascii_case(credit))
        })
    };
    let mut depth = 0usize;
    for (index, ch) in title.char_indices() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ' ' if depth == 0 && credit_at(index) => return &title[..index],
            _ => {}
        }
    }
    title
}

/// A guest in common cannot establish the performer. Accept omitted guests after
/// the lead and allow a collaboration to list the same names in another order.
fn artists_alike(left: &str, right: &str) -> bool {
    let names = |value: &str| {
        let mut folded = String::new();
        music::text::fold_into(value, &mut folded);
        for credit in CREDITS {
            if folded.contains(credit) {
                folded = folded.replace(credit, ",");
            }
        }
        artist_names(&folded)
            .map(undecorated)
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>()
    };
    if left == right && !left.trim().is_empty() {
        return true;
    }
    // A comma or ampersand can be part of one act's name.
    let whole = music::text::key(left);
    if !whole.is_empty() && whole == music::text::key(right) {
        return true;
    }
    let (left, right) = (names(left), names(right));
    let (short, long) = match left.len() <= right.len() {
        true => (&left, &right),
        false => (&right, &left),
    };
    !short.is_empty()
        && (short.first() == long.first() || short.len() == long.len())
        && short.iter().all(|name| long.contains(name))
        && (short.len() != long.len() || long.iter().all(|name| short.contains(name)))
}

fn artist_names(artists: &str) -> impl Iterator<Item = &str> {
    artists
        .split([',', '&', ';', '、', '，'])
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
            candidate: None,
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
    fn lrclib_word_starts_survive_without_turning_even_splits_into_native_timing() {
        let mut hit = measured("Jaded", 263);
        hit.source = "LrcLib";
        hit.lyrics = sung(&[
            (0, 0, "alpha "),
            (370, 370, "bravo "),
            (910, 910, "charlie "),
            (1520, 2300, "delta"),
        ]);
        let query = query();
        assert_eq!(automatic_grade(&query, &hit), Grade::Worded);
        let ranked = rank_with_priority(&query, vec![hit.clone()], &[], true);
        assert_eq!(automatic_grade(&query, &ranked[0]), Grade::Worded);
        let complete = measured("Jaded", 263);
        let both = rank_with_priority(&query, vec![hit.clone(), complete.clone()], &[], true);
        assert_eq!(both[0], complete);
        let expected = sung(&[
            (0, 370, "alpha "),
            (370, 910, "bravo "),
            (910, 1520, "charlie "),
            (1520, 2300, "delta"),
        ]);
        assert_eq!(ranked[0].lyrics, expected);
        assert_ne!(hit.lyrics, expected);

        hit.lyrics = sung(&[
            (0, 0, "alpha "),
            (500, 500, "bravo "),
            (1000, 1000, "charlie "),
            (1500, 2000, "delta"),
        ]);
        assert!(!excellent(&query, &hit));
        let ranked = rank_with_priority(&query, vec![hit], &[], true);
        assert!(!ranked[0].lyrics.worded());
    }

    #[test]
    fn lrclib_starts_survive_a_trailing_backing_phrase() {
        let mut hit = measured("Jaded", 263);
        hit.source = "LrcLib";
        let mut lines = (0..12)
            .map(|i| {
                timed(
                    5 + i * 20,
                    &[
                        (0, 0, "alpha "),
                        (370, 370, "bravo "),
                        (910, 910, "(charlie "),
                        (1520, 2300, "delta)"),
                    ],
                )
            })
            .collect();
        lrc::normalize(&mut lines);
        hit.lyrics = sheet(lines);
        let query = query();
        let ranked = rank_with_priority(&query, vec![hit], &[], true);
        assert_eq!(automatic_grade(&query, &ranked[0]), Grade::Worded);
        let Lyrics::Synced { lines } = &ranked[0].lyrics else {
            panic!()
        };
        let lead = lines[0].words.as_ref().unwrap();
        let backing = lines[0].secondary[0].words.as_ref().unwrap();
        assert_eq!(lead[0].end, lead[1].start);
        assert_eq!(lead[1].end, backing[0].start);
        assert_eq!(backing[0].end, backing[1].start);
        assert_eq!(Some(backing[1].end), lines[0].end);
    }

    #[test]
    fn lrclib_preserves_a_measured_lead_end_before_a_backing_phrase() {
        let mut lines = vec![timed(
            1,
            &[
                (0, 0, "alpha "),
                (400, 800, "bravo "),
                (1100, 1100, "(charlie "),
                (1700, 2300, "delta)"),
            ],
        )];
        let mut next = timed(2, &PHRASE);
        next.start = Duration::from_millis(1800);
        lines.push(next);
        lrc::normalize(&mut lines);
        let mut hit = measured("Jaded", 263);
        hit.source = "LrcLib";
        hit.lyrics = sheet(lines);
        let ranked = rank_with_priority(&query(), vec![hit], &[], true);
        let Lyrics::Synced { lines } = &ranked[0].lyrics else {
            panic!()
        };
        let lead = lines[0].words.as_ref().unwrap();
        assert_eq!(active_word(lead, Duration::from_millis(1100)), Some(0));
        assert_eq!(lead[1].end, Duration::from_millis(1800));
        assert_eq!(active_word(lead, Duration::from_millis(1900)), None);
    }

    #[test]
    fn lrclib_does_not_hold_the_last_word_until_the_next_line() {
        for (third, fourth) in [("charlie ", "delta"), ("(charlie ", "delta)")] {
            let mut lines = (0..12)
                .map(|i| {
                    let mut line = timed(
                        5 + i * 20,
                        &[
                            (0, 0, "alpha "),
                            (370, 370, "bravo "),
                            (910, 910, third),
                            (1520, 1520, fourth),
                        ],
                    );
                    line.end = None;
                    line
                })
                .collect();
            lrc::normalize(&mut lines);
            let mut hit = measured("Jaded", 263);
            hit.source = "LrcLib";
            hit.lyrics = sheet(lines);
            let ranked = rank_with_priority(&query(), vec![hit], &[], true);
            assert!(!ranked[0].lyrics.worded());
        }
    }

    #[test]
    fn a_separate_backing_line_cannot_supply_the_leads_end() {
        let mut lead = timed(1, &[(0, 0, "alpha "), (500, 500, "bravo")]);
        lead.end = None;
        let backing = timed(12, &[(0, 310, "(charlie "), (420, 920, "delta)")]);
        let mut lines = vec![lead, backing, timed(20, &PHRASE)];
        lrc::normalize(&mut lines);
        assert_eq!(lines[0].end, Some(lines[0].secondary[0].start));
        let mut hit = measured("Jaded", 263);
        hit.source = "LrcLib";
        hit.lyrics = sheet(lines);
        let ranked = rank_with_priority(&query(), vec![hit], &[], true);
        let Lyrics::Synced { lines } = &ranked[0].lyrics else {
            panic!()
        };
        assert!(lines[0].words.is_none());
        assert!(lines[0].secondary[0].worded());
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
    fn exact_line_timing_beats_word_timing_for_an_uncertain_take() {
        for (wanted, duration) in [("Jaded", 271), ("Jaded (Live)", 263)] {
            let mut query = query();
            query.title = wanted.to_owned();
            let mut other = measured("Jaded", duration);
            other.trust = 180;
            let exact = hit(wanted, "Spiritbox", 263, true);
            let ranked = rank_with_priority(&query, vec![other.clone(), exact.clone()], &[], true);
            assert_eq!(ranked, [exact, other]);
        }
    }

    #[test]
    fn a_late_word_falls_back_on_its_line_even_on_an_excellent_sheet() {
        let mut hit = measured("Jaded", 263);
        let Lyrics::Synced { lines } = &mut hit.lyrics else {
            unreachable!()
        };
        let line = &mut std::sync::Arc::make_mut(lines)[0];
        line.end = Some(line.start + Duration::from_millis(200));
        let mut expected = hit.clone();
        let Lyrics::Synced { lines } = &mut expected.lyrics else {
            unreachable!()
        };
        std::sync::Arc::make_mut(lines)[0].words = None;
        assert!(excellent(&query(), &hit));
        let ranked = rank_with_priority(&query(), vec![hit.clone()], &[], true);
        assert_eq!(ranked, [expected]);
        assert_ne!(ranked[0], hit);
    }

    #[test]
    fn measured_phrases_survive_without_passing_as_word_timing() {
        let mut hit = measured("Jaded", 263);
        hit.lyrics = sung(&[
            (0, 750, "one two three "),
            (920, 2100, "four five six seven"),
        ]);
        assert!(!excellent(&query(), &hit));
        assert_eq!(
            rank_with_priority(&query(), vec![hit.clone()], &[], true),
            [hit]
        );
    }

    #[test]
    fn an_overlapping_voice_does_not_cut_off_word_timing() {
        let mut hit = measured("Jaded", 263);
        let Lyrics::Synced { lines } = &mut hit.lyrics else {
            unreachable!()
        };
        let lines = std::sync::Arc::make_mut(lines);
        lines[1] = timed(6, &PHRASE);
        lines[1].voice = Voice::Counter;
        lines[0].end = Some(lines[1].start);
        lines[0].words.as_mut().unwrap()[3].start = Duration::from_millis(7100);
        assert_eq!(
            rank_with_priority(&query(), vec![hit.clone()], &[], true),
            [hit]
        );
    }

    #[test]
    fn a_filled_in_sheet_keeps_only_the_measured_phrases() {
        let mut hit = measured("Jaded", 263);
        let Lyrics::Synced { lines } = &mut hit.lyrics else {
            unreachable!()
        };
        let lines = std::sync::Arc::make_mut(lines);
        let short = timed(25, &PHRASE[..2]);
        lines[1] = short.clone();
        for line in &mut lines[2..] {
            for (i, word) in line.words.iter_mut().flatten().enumerate() {
                word.start = line.start + Duration::from_millis(i as u64 * 500);
                word.end = word.start + Duration::from_millis(500);
            }
        }
        let ranked = rank_with_priority(&query(), vec![hit], &[], true);
        let Lyrics::Synced { lines } = &ranked[0].lyrics else {
            unreachable!()
        };
        assert_eq!(lines[0], timed(5, &PHRASE));
        assert_eq!(lines[1], short);
        assert!(lines[2..].iter().all(|line| !line.worded()));
        assert!(!excellent(&query(), &ranked[0]));
    }

    #[test]
    fn removing_long_interpolated_lines_cannot_certify_the_short_ones() {
        let mut hit = measured("Jaded", 263);
        hit.lyrics = sheet(
            (0..30)
                .map(|i| {
                    let words = [
                        (0, 500, "a "),
                        (500, 1000, "b "),
                        (1000, 1500, "c "),
                        (1500, 2000, "d"),
                    ];
                    timed(5 + i * 8, &words[..if i < 3 { 4 } else { 2 }])
                })
                .collect(),
        );
        assert!(!excellent(&query(), &hit));
        let ranked = rank_with_priority(&query(), vec![hit], &[], true);
        assert!(!ranked[0].lyrics.worded());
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
    fn confirmed_studio_sheets_survive_release_labels_and_guest_credits() {
        for label in [
            "Single Version",
            "Original Version",
            "Explicit Version",
            "LP Version",
            "Official Audio",
            "Clean",
            "Bonus Track",
            "From 'Soundtrack'",
            "with Guest",
            "feat Guest",
            "featuring Guest",
        ] {
            let title = format!("Jaded ({label})");
            let hit = measured(&title, 263);
            assert!(excellent(&query(), &hit), "{label}");
            assert!(same_performance(&query(), &hit), "{label}");
            let listing = LyricsQuery { title, ..query() };
            assert!(
                same_performance(&listing, &measured("Jaded", 263)),
                "{label}"
            );
        }
        for label in [
            "Live",
            "Session",
            "Remix",
            "Acoustic",
            "KTV版伴奏",
            "with Orchestra",
            "Tribute version originally performed by Artist",
        ] {
            let title = format!("Jaded ({label})");
            assert!(
                !same_performance(&query(), &measured(&title, 263)),
                "{label}"
            );
        }
    }

    #[test]
    fn a_live_track_accepts_a_live_sheet_and_keeps_an_unlabelled_one_as_a_fallback() {
        let mut live = query();
        live.title = "Jaded (Official Live Video)".to_owned();

        assert!(excellent(&live, &measured("Jaded (Live)", 263)));
        assert!(same_performance(&live, &measured("Jaded (Live)", 263)));
        assert!(!same_performance(
            &live,
            &measured("Jaded (Live in Paris)", 263)
        ));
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
        assert!(!quality::native(&lanes.lyrics, query().duration));
        assert!(excellent(&query(), &lanes));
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
    fn equally_timed_copies_keep_their_own_voices_and_credits() {
        let mut bare = measured("Jaded", 263);
        bare.source = "Alpha";
        let mut credited = bare.clone();
        credited.source = "Beta";
        credited.writers.push("Writer".to_owned());
        let mut duet = bare.clone();
        duet.source = "Gamma";
        let Lyrics::Synced { lines } = &mut duet.lyrics else {
            unreachable!()
        };
        std::sync::Arc::make_mut(lines)[1].voice = Voice::Counter;
        let pick = |hits| rank_with_priority(&query(), hits, &[], true).remove(0);
        assert_eq!(pick(vec![bare, credited.clone()]), credited);
        assert_eq!(pick(vec![credited, duet.clone()]), duet);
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

    #[test]
    fn artist_identity_survives_credit_formatting_but_not_a_different_lead() {
        for (wanted, found) in [
            ("Prince", "Prince, The Revolution"),
            ("Beyoncé, Jay-Z", "Beyonce & Jay-Z"),
            ("Earth, Wind & Fire", "Earth Wind & Fire"),
            ("Mumford & Sons", "Mumford and Sons"),
            ("A, B, C", "A、B"),
            ("A, B", "B & A"),
            ("A", "A feat. B"),
        ] {
            assert!(artists_alike(wanted, found), "{wanted} against {found}");
        }
        assert!(!artists_alike("Lead, Guest", "Cover, Guest"));
        assert!(!artists_alike("Lead feat. Guest", "Guest"));
        assert!(!artists_alike("Drake", "Drake Bell"));
    }

    #[test]
    fn a_title_can_drop_a_guest_credit_but_not_part_of_its_name() {
        assert!(!titles_alike("Jaded", "Jaded Heart"));
        assert!(titles_alike("Jaded", "JADED feat. Someone"));
        let east = "Song (with Strings feat. Guest) East";
        assert!(!titles_alike(east, "Song (with Strings feat. Guest) West"));
        assert!(titles_alike(east, "Song East feat. Guest"));
    }

    #[test]
    fn a_counter_phrase_survives_interpolated_lead_vocals() {
        let mut counter = timed(205, &[(0, 300, "one "), (300, 920, "two")]);
        counter.voice = Voice::Counter;
        let mut lines = (0..3)
            .map(|i| {
                timed(
                    5 + i * 20,
                    &[
                        (0, 500, "a "),
                        (500, 1000, "b "),
                        (1000, 1500, "c "),
                        (1500, 2000, "d"),
                    ],
                )
            })
            .collect::<Vec<_>>();
        lines.push(counter.clone());
        let mut lyrics = sheet(lines);
        quality::clean(&mut lyrics, query().duration);
        let Lyrics::Synced { lines } = lyrics else {
            unreachable!()
        };
        assert!(lines[..3].iter().all(|line| !line.worded()));
        assert_eq!(lines[3], counter);
    }

    #[test]
    fn early_stop_grades_the_same_voices_as_automatic_ranking() {
        let mut hit = measured("Jaded", 263);
        let Lyrics::Synced { lines } = &mut hit.lyrics else {
            unreachable!()
        };
        for line in &mut std::sync::Arc::make_mut(lines)[..3] {
            line.voice = Voice::Counter;
            for (i, word) in line.words.iter_mut().flatten().enumerate() {
                word.start = line.start + Duration::from_millis(i as u64 * 500);
                word.end = word.start + Duration::from_millis(500);
            }
        }
        let ranked = rank_with_priority(&query(), vec![hit.clone()], &[], true);
        assert!(!excellent(&query(), &hit));
        assert_eq!(automatic_grade(&query(), &hit), Grade::Synced);
        assert_eq!(automatic_grade(&query(), &ranked[0]), Grade::Synced);
        assert_eq!(
            rank_with_priority(&query(), ranked.clone(), &[], true),
            ranked
        );
    }
}
