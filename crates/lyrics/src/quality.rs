//! Whether a sheet's word timing is what its source measured: every sung line timed word by word,
//! in order, against its own text, and not spread evenly or by letter count across the line the
//! way a sheet whose words were filled in afterwards is.

use std::collections::HashSet;
use std::time::Duration;

use music::{Lyrics, LyricsLine, LyricsWord, Voice};

const LRCLIB: &str = "LrcLib";
/// The fewest sung lines a sheet needs before its timing can be trusted, so one timed line
/// cannot pass for a timed song.
const LEAST_LINES: usize = 4;
/// The share of sung lines that have to be timed word by word.
const COVERED: f64 = 0.9;
/// How far a word may start before the line or lane that holds it.
const EARLY: Duration = Duration::from_secs(1);
/// How far a word may start after the end of the line or lane that holds it.
const LATE: Duration = Duration::from_secs(1);
/// How long one word may be held, past which its end is a stamp of something else.
const LONGEST_WORD: Duration = Duration::from_secs(20);
/// How far a word may start before the one ahead of it, for rounding in the source.
const BACKSTEP: Duration = Duration::from_millis(100);
/// How far past the end of the track a word may run before the sheet is for a longer recording.
const OVERRUN: Duration = Duration::from_secs(3);
/// The share of a line's letters its words have to spell out.
const SPELLED: f64 = 0.85;
/// Words that meet when their gap is within this, as a filled-in line's always do.
const TOUCHING: Duration = Duration::from_millis(15);
/// How closely each word's length has to follow an even or letter-count split to look filled in.
const EVEN_SLACK: f64 = 0.08;
const EVEN_FLOOR: f64 = 0.015;
/// The most lines of a sheet that may look filled in before the whole sheet counts as filled in,
/// once enough lines are long enough to tell.
const EVEN_LINES: f64 = 0.5;
const JUDGED_LINES: usize = 3;
/// The fewest words a line needs before its spacing says anything.
const JUDGED_WORDS: usize = 4;
/// The share of timed lines that have to start at a time of their own.
const DISTINCT_LINES: f64 = 0.8;

/// Whether `lyrics` carries word timing a source measured for a track of `duration`: enough sung
/// lines, nearly all of them timed word by word with credible stamps, and no sign of words
/// spread across their lines afterwards. Syllables, characters of a CJK line, duet voices and
/// timed background lanes all count, since each is timed on its own. A zero `duration` skips the
/// check against the track's end.
pub fn native(lyrics: &Lyrics, duration: Duration) -> bool {
    let Lyrics::Synced { lines } = lyrics else {
        return false;
    };
    let sung = lines.iter().filter(|line| lettered(&line.text)).count();
    if sung < LEAST_LINES {
        return false;
    }
    if overruns(lines, duration) {
        return false;
    }
    let timed: Vec<&LyricsLine> = lines
        .iter()
        .enumerate()
        .filter(|(i, line)| lettered(&line.text) && credible_line(line, line_end(lines, *i)))
        .map(|(_, line)| line)
        .collect();
    if (timed.len() as f64) < COVERED * sung as f64 {
        return false;
    }

    let openings: Vec<Duration> = timed
        .iter()
        .filter_map(|line| {
            visible(line.words.as_deref())
                .first()
                .map(|word| word.start)
        })
        .collect();
    if openings.iter().filter(|start| start.is_zero()).count() > 1 {
        return false;
    }
    let distinct: HashSet<u128> = openings.iter().map(Duration::as_millis).collect();
    if (distinct.len() as f64) < DISTINCT_LINES * openings.len() as f64 {
        return false;
    }

    let mut spacing = Spacing::default();
    for line in timed {
        spacing.check(&visible(line.words.as_deref()));
    }
    !spacing.interpolated()
}

/// Count evenly split lines separately for each voice. One regular
/// phrase is not enough evidence to discard its timing.
#[derive(Default)]
struct Spacing {
    judged: usize,
    even: usize,
}

impl Spacing {
    fn check(&mut self, words: &[&LyricsWord]) -> bool {
        if words.len() < JUDGED_WORDS {
            return false;
        }
        self.judged += 1;
        let even = filled_in(words);
        self.even += usize::from(even);
        even
    }

    fn interpolated(&self) -> bool {
        self.judged >= JUDGED_LINES && self.even as f64 > EVEN_LINES * self.judged as f64
    }
}

/// Even a single vocal past the end may indicate a longer recording.
fn overruns(lines: &[LyricsLine], duration: Duration) -> bool {
    !duration.is_zero()
        && lines
            .iter()
            .filter(|line| lettered(&line.text))
            .map(LyricsLine::last_vocal_stamp)
            .any(|end| end > duration.saturating_add(OVERRUN))
}

/// LRC fills missing ends from the next start, which can overlap a different voice.
/// Such a boundary cannot prove that the preceding voice has stopped.
pub fn line_end(lines: &[LyricsLine], i: usize) -> Option<Duration> {
    lines
        .get(i)?
        .end
        .filter(|end| lines.get(i + 1).is_none_or(|next| next.start != *end))
}

/// Clean a candidate before deciding whether it has native timing. A source can
/// check a shared copy without changing the sheet it returns.
pub(super) fn prepare(source: &str, lyrics: &mut Lyrics, duration: Duration) -> bool {
    if !lyrics.worded() {
        return false;
    }
    if source == LRCLIB
        && let Lyrics::Synced { lines } = lyrics
    {
        close_starts(lines);
    }
    clean(lyrics, duration);
    native(lyrics, duration)
}

/// Contiguous LRCLIB lead words cannot be distinguished from starts alone.
/// Independent backing ends do not establish how long the lead was sung.
pub(super) fn starts_only(source: &str, lyrics: &Lyrics) -> bool {
    let Lyrics::Synced { lines } = lyrics else {
        return false;
    };
    source == LRCLIB
        && lines
            .iter()
            .filter_map(|line| line.words.as_ref())
            .all(|words| {
                words
                    .windows(2)
                    .all(|pair| pair[0].end == pair[0].start || pair[0].end == pair[1].start)
            })
}

/// LRCLIB lyricsfiles can supply only word starts and a final line end. Their
/// missing ends arrive equal to the starts. Close only that pattern on the
/// display copy, before checking for interpolation, without moving any onset.
fn close_starts(lines: &mut std::sync::Arc<[LyricsLine]>) {
    for index in 0..lines.len() {
        let line = &lines[index];
        let starts = |words: &[LyricsWord]| words.first().is_some_and(|w| w.start == w.end);
        if !line.words.as_deref().is_some_and(starts)
            && !line
                .secondary
                .iter()
                .any(|lane| lane.words.as_deref().is_some_and(starts))
        {
            continue;
        }
        // The next line may now be attached as a backing lane, or a
        // preceding backing line may have been attached to this one.
        let backing: HashSet<_> = line.secondary.iter().map(|lane| lane.start).collect();
        let next = lines.get(index + 1).map(|line| line.start);
        let start = line.start;
        let borrowed = |end: Option<Duration>| {
            end.is_some_and(|at| at == start || Some(at) == next || backing.contains(&at))
        };
        let end = line.end.filter(|_| !borrowed(line.end));
        let line = &mut std::sync::Arc::make_mut(lines)[index];
        // Normalization can move the last phrase, including its closing
        // stamp, into a background lane. Its first onset ends the lead.
        let trailing = line.secondary.iter().find(|lane| {
            lane.end == end
                && lane.words.as_deref().is_some_and(|words| {
                    words.first().is_some_and(|w| w.start == lane.start)
                        && words
                            .last()
                            .is_some_and(|w| Some(w.end) == end && w.end > w.start)
                })
        });
        close_lane(
            &mut line.words,
            line.end,
            borrowed(line.end),
            trailing.map(|lane| lane.start),
        );
        for lane in &mut line.secondary {
            close_lane(&mut lane.words, lane.end, borrowed(lane.end), None);
        }
    }
}

/// Accept only strictly increasing starts with a known closing boundary.
/// A measured lead can finish before the backing phrase closes the line.
fn close_lane(
    timing: &mut Option<Vec<LyricsWord>>,
    end: Option<Duration>,
    borrowed: bool,
    trailing: Option<Duration>,
) {
    let Some(words) = timing else { return };
    if !words
        .windows(2)
        .all(|pair| pair[0].end == pair[0].start && pair[0].start < pair[1].start)
    {
        return;
    }
    let Some(last) = words.last_mut() else { return };
    if last.end == last.start {
        let Some(next) = trailing.filter(|next| *next > last.start) else {
            return;
        };
        last.end = next;
    } else if last.end < last.start {
        return;
    } else if Some(last.end) != end {
        // Only the line end can have been borrowed during normalization.
        if trailing.is_none_or(|start| last.end >= start) {
            return;
        }
    } else if borrowed && words.len() > 1 {
        // Normalization can borrow the next line's start. Even a two-word
        // phrase would otherwise hold its final word across the entire gap.
        *timing = None;
        return;
    }
    for i in 1..words.len() {
        words[i - 1].end = words[i].start;
    }
}

/// Drop bad spans only from the ranked copy. On an interpolated sheet keep phrases
/// with independent timing. Short spans alone cannot rule out interpolation.
pub(super) fn clean(lyrics: &mut Lyrics, duration: Duration) {
    let Lyrics::Synced { lines } = lyrics else {
        return;
    };
    // A single vocal beyond the track can mean the whole sheet belongs to a longer take.
    let overrun = overruns(lines, duration);
    let mut lead = Spacing::default();
    let mut counter = Spacing::default();
    let mut background = Spacing::default();
    let mut drops = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let mut inspect = |lane, words: Option<&[LyricsWord]>, text: &str, start, end| {
            let Some(words) = words.filter(|words| !words.is_empty()) else {
                return;
            };
            let words = visible(Some(words));
            let invalid = overrun || !credible_words(&words, text, start, end);
            let spacing = match (lane, line.voice) {
                (Some(_), _) => &mut background,
                (None, Voice::Lead) => &mut lead,
                (None, Voice::Counter) => &mut counter,
            };
            if invalid || (words.len() < JUDGED_WORDS && touching(&words)) || spacing.check(&words)
            {
                drops.push((index, lane, invalid));
            }
        };
        inspect(
            None,
            line.words.as_deref(),
            &line.text,
            line.start,
            line_end(lines, index),
        );
        for (i, lane) in line.secondary.iter().enumerate() {
            inspect(
                Some(i),
                lane.words.as_deref(),
                &lane.text,
                lane.start,
                lane.end,
            );
        }
    }
    for (index, lane, invalid) in drops {
        let filled = match (lane, lines[index].voice) {
            (Some(_), _) => background.interpolated(),
            (None, Voice::Lead) => lead.interpolated(),
            (None, Voice::Counter) => counter.interpolated(),
        };
        if invalid || filled {
            let line = &mut std::sync::Arc::make_mut(lines)[index];
            match lane {
                None => line.words = None,
                Some(i) => line.secondary[i].words = None,
            }
        }
    }
}

/// Whether a sung line is timed word by word with stamps that hold together, and every
/// background lane timed with it does too. A lane with no word timing of its own is left be.
fn credible_line(line: &LyricsLine, end: Option<Duration>) -> bool {
    // A provider can time two long phrases accurately. Keep them on screen, but
    // only count finer timing toward word coverage.
    let worded = |words: Option<&[LyricsWord]>, text: &str, start, end| {
        let words = visible(words);
        words.len() * 3 >= units(text) && credible_words(&words, text, start, end)
    };
    worded(line.words.as_deref(), &line.text, line.start, end)
        && line
            .secondary
            .iter()
            .filter(|lane| lane.worded())
            .all(|lane| worded(lane.words.as_deref(), &lane.text, lane.start, lane.end))
}

/// Whether `words` time `text` credibly: each in order and none held for ages, not piled on one
/// stamp or all instant, enough of them for the line's length, and together spelling the line
/// out. A word that starts well after the end the line or lane gives itself times something
/// else.
fn credible_words(
    words: &[&LyricsWord],
    text: &str,
    start: Duration,
    end: Option<Duration>,
) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    if first.start.saturating_add(EARLY) < start {
        return false;
    }
    let close = end.filter(|end| *end > start);
    if close.is_some_and(|end| {
        words
            .iter()
            .any(|word| word.start > end.saturating_add(LATE))
    }) {
        return false;
    }
    let mut previous: Option<Duration> = None;
    for word in words {
        if word.end < word.start || word.end - word.start > LONGEST_WORD {
            return false;
        }
        if previous.is_some_and(|previous| word.start.saturating_add(BACKSTEP) < previous) {
            return false;
        }
        previous = Some(word.start);
    }

    let count = words.len();
    let instant = words.iter().filter(|word| word.end <= word.start).count();
    if instant * 2 > count {
        return false;
    }
    let starts: HashSet<u128> = words.iter().map(|word| word.start.as_millis()).collect();
    if count >= 3 && starts.len() * 3 < count * 2 {
        return false;
    }
    if count < 2 && units(text) >= 2 {
        return false;
    }

    let spelled: String = words.iter().map(|word| folded(&word.text)).collect();
    spells(&spelled, &folded(text)) || spells(&spelled, &folded(&unbracketed(text)))
}

/// Whether a line's words look spread across it afterwards: each meeting the next, with lengths
/// that split the line evenly or by letter count.
fn filled_in(words: &[&LyricsWord]) -> bool {
    if !touching(words) {
        return false;
    }
    let lengths: Vec<f64> = words
        .iter()
        .map(|word| (word.end - word.start).as_secs_f64())
        .collect();
    let letters: Vec<f64> = words
        .iter()
        .map(|word| folded(&word.text).chars().count().max(1) as f64)
        .collect();
    let total: f64 = lengths.iter().sum();
    let mean = total / lengths.len() as f64;
    let rate = total / letters.iter().sum::<f64>();
    let near = |length: f64, expected: f64| {
        (length - expected).abs() <= EVEN_FLOOR.max(expected * EVEN_SLACK)
    };
    let even = lengths.iter().all(|length| near(*length, mean));
    let lettered = lengths
        .iter()
        .zip(&letters)
        .all(|(length, letters)| near(*length, rate * letters));
    even || lettered
}

/// A clear gap rules out contiguous interpolation even in a two-word phrase.
fn touching(words: &[&LyricsWord]) -> bool {
    words
        .windows(2)
        .all(|pair| pair[1].start.abs_diff(pair[0].end) <= TOUCHING)
}

/// Whether `spelled`, a line's words run together, holds the same letters as `line`, give or
/// take a few the source dropped or added.
fn spells(spelled: &str, line: &str) -> bool {
    if spelled == line {
        return true;
    }
    let (spelled, line): (Vec<char>, Vec<char>) =
        (spelled.chars().collect(), line.chars().collect());
    let longest = spelled.len().max(line.len());
    if longest == 0 {
        return false;
    }
    let shortest = spelled.len().min(line.len());
    let head = spelled
        .iter()
        .zip(&line)
        .take_while(|(left, right)| left == right)
        .count();
    let tail = spelled
        .iter()
        .rev()
        .zip(line.iter().rev())
        .take(shortest - head)
        .take_while(|(left, right)| left == right)
        .count();
    (head + tail) as f64 >= SPELLED * longest as f64
}

/// How many words a line holds, counting two CJK characters as one, since a source may time
/// such a line by character or by phrase.
fn units(text: &str) -> usize {
    let mut words = 0usize;
    let mut wide = 0usize;
    let mut open = false;
    for letter in text.chars() {
        if wide_letter(letter) {
            wide += 1;
            open = false;
        } else if letter.is_alphanumeric() {
            words += usize::from(!open);
            open = true;
        } else if !matches!(letter, '\'' | '\u{2019}') {
            open = false;
        }
    }
    words + wide.div_ceil(2)
}

fn visible(words: Option<&[LyricsWord]>) -> Vec<&LyricsWord> {
    words
        .into_iter()
        .flatten()
        .filter(|word| lettered(&word.text))
        .collect()
}

fn lettered(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

fn folded(text: &str) -> String {
    text.chars()
        .filter(|letter| letter.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn unbracketed(text: &str) -> String {
    let mut depth = 0usize;
    text.chars()
        .filter(|letter| match letter {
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
}

fn wide_letter(letter: char) -> bool {
    matches!(letter,
        '\u{3040}'..='\u{30ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7af}'
        | '\u{f900}'..='\u{faff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(start: u64, end: u64, text: &str) -> LyricsWord {
        LyricsWord {
            start: Duration::from_millis(start),
            end: Duration::from_millis(end),
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_cjk_line_counts_by_character_pairs() {
        assert_eq!(units("君の名は"), 2);
        assert_eq!(units("don't stop me now"), 4);
        assert_eq!(units("愛してる baby"), 3);
    }

    #[test]
    fn words_split_evenly_or_by_letters_look_filled_in() {
        let even = [
            word(0, 400, "one "),
            word(400, 800, "two "),
            word(800, 1200, "three "),
            word(1200, 1600, "four"),
        ];
        let lettered = [
            word(0, 500, "alpha "),
            word(500, 1000, "bravo "),
            word(1000, 1700, "charlie "),
            word(1700, 2200, "delta"),
        ];
        let measured = [
            word(0, 310, "alpha "),
            word(370, 820, "bravo "),
            word(910, 1430, "charlie "),
            word(1520, 2300, "delta"),
        ];
        assert!(filled_in(&even.iter().collect::<Vec<_>>()));
        assert!(filled_in(&lettered.iter().collect::<Vec<_>>()));
        assert!(!filled_in(&measured.iter().collect::<Vec<_>>()));
    }

    #[test]
    fn words_have_to_spell_their_line() {
        assert!(spells("hellothere", "hellothere"));
        assert!(spells("hellotheree", "hellothere"));
        assert!(!spells("hello", "hellothereeveryone"));
    }
}
