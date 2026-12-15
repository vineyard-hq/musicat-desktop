//! Whether a sheet's word timing is what its source measured: every sung line timed word by word,
//! in order, against its own text, and not spread evenly or by letter count across the line the
//! way a sheet whose words were filled in afterwards is.

use std::collections::HashSet;
use std::time::Duration;

use music::{Lyrics, LyricsLine, LyricsWord};

/// The fewest sung lines a sheet needs before its timing can be trusted, so one timed line
/// cannot pass for a timed song.
const LEAST_LINES: usize = 4;
/// The share of sung lines that have to be timed word by word.
const COVERED: f64 = 0.9;
/// How far a word may start before the line or lane that holds it.
const EARLY: Duration = Duration::from_secs(1);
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
pub(crate) fn native(lyrics: &Lyrics, duration: Duration) -> bool {
    let Lyrics::Synced { lines } = lyrics else {
        return false;
    };
    let sung: Vec<&LyricsLine> = lines.iter().filter(|line| lettered(&line.text)).collect();
    if sung.len() < LEAST_LINES {
        return false;
    }
    if overruns(lines, duration) {
        return false;
    }
    let timed: Vec<&LyricsLine> = sung
        .iter()
        .copied()
        .filter(|line| credible_line(line))
        .collect();
    if (timed.len() as f64) < COVERED * sung.len() as f64 {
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

    let judged: Vec<Vec<&LyricsWord>> = timed
        .iter()
        .map(|line| visible(line.words.as_deref()))
        .filter(|words| words.len() >= JUDGED_WORDS)
        .collect();
    let even = judged.iter().filter(|words| filled_in(words)).count();
    judged.len() < JUDGED_LINES || even as f64 <= EVEN_LINES * judged.len() as f64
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

/// A partial sheet may have genuine timing on just a few lines. Keep those words, but
/// fall back to line highlighting where individual spans or the text are unusable.
pub(super) fn clean(lyrics: &mut Lyrics, duration: Duration) {
    let Lyrics::Synced { lines } = lyrics else {
        return;
    };
    // Removing just the outlying word could promote the rest of a different recording
    // to excellent. Keep the original in the cache, and use line timing for this play.
    let overrun = overruns(lines, duration);
    let usable = |words: Option<&[LyricsWord]>, text: &str, start: Duration| {
        !overrun && credible_words(words, text, start)
    };
    for line in std::sync::Arc::make_mut(lines) {
        if line.worded() && !usable(line.words.as_deref(), &line.text, line.start) {
            line.words = None;
        }
        for lane in &mut line.secondary {
            if lane.worded() && !usable(lane.words.as_deref(), &lane.text, lane.start) {
                lane.words = None;
            }
        }
    }
}

/// Whether a sung line is timed word by word with stamps that hold together, and every
/// background lane timed with it does too. A lane with no word timing of its own is left be.
fn credible_line(line: &LyricsLine) -> bool {
    credible_words(line.words.as_deref(), &line.text, line.start)
        && line
            .secondary
            .iter()
            .filter(|lane| lane.worded())
            .all(|lane| credible_words(lane.words.as_deref(), &lane.text, lane.start))
}

/// Whether `words` time `text` credibly: each in order and none held for ages, not piled on one
/// stamp or all instant, enough of them for the line's length, and together spelling the line
/// out.
fn credible_words(words: Option<&[LyricsWord]>, text: &str, start: Duration) -> bool {
    let words = visible(words);
    let Some(first) = words.first() else {
        return false;
    };
    if first.start.saturating_add(EARLY) < start {
        return false;
    }
    let mut previous: Option<Duration> = None;
    for word in &words {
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
    let units = units(text);
    if units >= 2 && (count < 2 || count * 3 < units) {
        return false;
    }

    let spelled: String = words.iter().map(|word| folded(&word.text)).collect();
    spells(&spelled, &folded(text)) || spells(&spelled, &folded(&unbracketed(text)))
}

/// Whether a line's words look spread across it afterwards: each meeting the next, with lengths
/// that split the line evenly or by letter count.
fn filled_in(words: &[&LyricsWord]) -> bool {
    let touching = words
        .windows(2)
        .all(|pair| pair[1].start.abs_diff(pair[0].end) <= TOUCHING);
    if !touching {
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
