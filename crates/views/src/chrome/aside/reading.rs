//! How a lyrics sheet reads, line by line, which tells the lines a sheet put up in place of
//! another rewrote from the ones it kept.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use music::{LyricsLane, LyricsLine, Voice};
use unicode_normalization::UnicodeNormalization as _;
use unicode_normalization::char::is_combining_mark;

use super::sheet::INSTRUMENTAL_BREAK;
use super::verse::instrumental_gap_before;

/// The most cells the table that pairs the lines of two sheets may hold. Two sheets of 500 lines
/// fit. Longer ones that do not read alike line for line count as wholly new, so a sheet of any
/// length is told apart in a bounded time and room.
const PAIRING_MOST: usize = 250_000;
/// How many rows away a row a sheet no longer holds may find one it still holds to go by. Further
/// than that nothing a reader was looking at is left, and their place is not moved at all.
const NEAR: usize = 3;

/// What a sheet on show reads as, kept so the sheet that replaces it can be told apart from it.
#[derive(Default)]
pub(super) enum Script {
    /// Nothing to read: no lyrics, or none yet.
    #[default]
    Blank,
    /// Unsynced lyrics, as their words [read](reading).
    Plain(String),
    /// Synced lyrics, line by line.
    Lines(Vec<Reading>),
}

/// One synced line as it reads. When it is sung is left out on purpose: a line a better sheet
/// only times again, or times word by word, keeps still and shows it in the highlight alone.
pub(super) struct Reading {
    /// The line's own words as they [read](reading), which is what makes it the same line.
    words: String,
    /// Who sings it, which decides the side of the sheet it stands on.
    voice: Voice,
    /// Its romanization as written, empty without one.
    romanization: String,
    /// The voices behind it as written, each over its romanization.
    voices: String,
    /// Whether a melody break stands before it.
    rest: bool,
    /// When it starts, which only tells apart lines that read alike, such as a repeated chorus
    /// line: of those, the one sung nearest to when it was before is the same line.
    start: Duration,
}

/// What a sheet rewrote of a line. Each part it names fades in while the rest keeps still.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Rewrite {
    /// The line itself with all under it: its words are new, or it moved to the other side of
    /// the sheet.
    pub(super) line: bool,
    /// Only the romanization under it.
    pub(super) romanization: bool,
    /// Only the voices behind it.
    pub(super) voices: bool,
    /// The melody break before it, which the sheet before did not have there.
    pub(super) rest: bool,
}

/// How a sheet differs from the one it took the place of.
#[derive(Default)]
pub(super) struct Rewrites {
    /// The line of the earlier sheet each line reads as, `None` for a line it did not hold.
    from: Vec<Option<usize>>,
    /// What the sheet rewrote of its lines, by line. A line left out keeps still.
    lines: HashMap<usize, Rewrite>,
    /// Whether an unsynced sheet reads anew, which brings it in whole.
    paragraph: bool,
}

/// How a sheet takes the lyrics put up next under the same song.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arrival {
    /// They are put up as a sheet of their own, since nothing like them was on show.
    PutUp,
    /// They stand where the sheet before them stood, since they came while its play goes on:
    /// the sung line carries on and a reader's place is left alone.
    Stands,
    /// They keep the rows of the sheet before them but are followed afresh, since they came as
    /// the song began again.
    Restarts,
}

/// A row of a synced sheet as it was drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    /// The melody break before the line that follows it.
    Break,
    Line,
    /// The credit under the lines.
    Credit,
}

/// What a sheet is still bringing in, each part with when it began. It outlives the sheet it
/// began on, so a part that has not finished when another sheet arrives carries on from where it
/// stands rather than snapping sharp.
#[derive(Default)]
pub(super) struct Fades {
    lines: HashMap<usize, Fade>,
    paragraph: Option<Instant>,
}

/// When each part of a line began to come in, `None` for a part that stands. The parts are those
/// of [`Rewrite`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Fade {
    pub(super) line: Option<Instant>,
    pub(super) romanization: Option<Instant>,
    pub(super) voices: Option<Instant>,
    pub(super) rest: Option<Instant>,
}

impl Script {
    /// How `lyrics` read, `None` being no lyrics on show.
    pub(super) fn of(lyrics: Option<&music::Lyrics>) -> Self {
        match lyrics {
            None => Self::Blank,
            Some(music::Lyrics::Plain { text, .. }) => Self::Plain(reading(text)),
            Some(music::Lyrics::Synced { lines }) => Self::Lines(
                (0..lines.len())
                    .map(|index| Reading::of(lines, index))
                    .collect(),
            ),
        }
    }

    /// Whether a sheet reading as `next` stands in for this one where it stood: both are synced,
    /// or both unsynced. Any other sheet is put up from its top.
    pub(super) fn carries_on(&self, next: &Self) -> bool {
        matches!(
            (self, next),
            (Self::Lines(_), Self::Lines(_)) | (Self::Plain(_), Self::Plain(_))
        )
    }

    /// How lyrics reading as `next` arrive on this sheet, which was on show or not, as the play
    /// goes on or as the song began again.
    pub(super) fn arrival(&self, next: &Self, showed: bool, replayed: bool) -> Arrival {
        match (showed && self.carries_on(next), replayed) {
            (false, _) => Arrival::PutUp,
            (true, false) => Arrival::Stands,
            (true, true) => Arrival::Restarts,
        }
    }

    /// What a sheet reading as `next` rewrites of this one when it takes its place on screen.
    pub(super) fn rewritten_by(&self, next: &Self) -> Rewrites {
        match (self, next) {
            // nothing stood there to tell the sheet from, so it is simply put up
            (Self::Blank, _) | (_, Self::Blank) => Rewrites::default(),
            (Self::Lines(old), Self::Lines(new)) => {
                let from = pairs(old, new);
                let lines = (from.iter().enumerate())
                    .map(|(index, from)| {
                        let line = &new[index];
                        let rewrite = match from.map(|from| &old[from]) {
                            None => line.fresh(),
                            Some(was) => Rewrite {
                                rest: line.rest && !was.rest,
                                ..match was.voice == line.voice {
                                    true => Rewrite {
                                        romanization: was.romanization != line.romanization,
                                        voices: was.voices != line.voices,
                                        ..Rewrite::default()
                                    },
                                    false => line.fresh(),
                                }
                            },
                        };
                        (index, rewrite)
                    })
                    .filter(|(_, rewrite)| *rewrite != Rewrite::default())
                    .collect();
                Rewrites {
                    from,
                    lines,
                    paragraph: false,
                }
            }
            // an unsynced sheet has no lines of its own to keep still
            (Self::Plain(_), Self::Lines(new)) => Rewrites {
                from: vec![None; new.len()],
                lines: (new.iter().enumerate())
                    .map(|(index, line)| (index, line.fresh()))
                    .collect(),
                paragraph: false,
            },
            (Self::Plain(old), Self::Plain(new)) => Rewrites {
                paragraph: old != new,
                ..Rewrites::default()
            },
            (Self::Lines(_), Self::Plain(_)) => Rewrites {
                paragraph: true,
                ..Rewrites::default()
            },
        }
    }
}

impl Reading {
    /// How the line `index` of `lines` reads, with its lanes as written, since a lane spelled
    /// another way is drawn another way.
    fn of(lines: &[LyricsLine], index: usize) -> Self {
        let line = &lines[index];
        let lane = |lane: &LyricsLane| [lane.text.as_str(), romanized(&lane.romanized)].join("\n");
        Self {
            words: reading(&line.text),
            voice: line.voice,
            romanization: romanized(&line.romanized).to_owned(),
            voices: line
                .secondary
                .iter()
                .map(lane)
                .collect::<Vec<_>>()
                .join("\n"),
            rest: instrumental_gap_before(lines, index) >= INSTRUMENTAL_BREAK,
            start: line.start,
        }
    }

    /// The line as one the sheet before did not hold, which comes in whole with its break.
    fn fresh(&self) -> Rewrite {
        Rewrite {
            line: true,
            rest: self.rest,
            ..Rewrite::default()
        }
    }
}

impl Rewrites {
    /// What the sheet rewrote of its line `index`, nothing for a line that keeps still.
    pub(super) fn of(&self, index: usize) -> Rewrite {
        self.lines.get(&index).copied().unwrap_or_default()
    }

    /// Where the line that stood at `index` of the earlier sheet stands in this one, `None`
    /// when this sheet does not hold it.
    pub(super) fn carried(&self, index: usize) -> Option<usize> {
        self.from.iter().position(|from| *from == Some(index))
    }

    /// The rows of the earlier sheet, `drawn` in order, that do not stand at the same row of
    /// `lines`, this sheet: each with the row it stands at now, or `None` when nothing of it is
    /// left. A scroller then holds what stood on screen rather than a row number.
    ///
    /// A row this sheet no longer holds goes by the nearest line it still holds within `NEAR`
    /// rows, the one after it when two are as near, and is gone otherwise. The credit keeps to
    /// the credit and no line goes by it. `followed` is the row the earlier sheet followed and
    /// the row followed now: when this sheet rewrote the line followed, the line followed now
    /// takes its place, so the sung line stays where it was sung.
    pub(super) fn rekeyed(
        &self,
        drawn: impl IntoIterator<Item = Row>,
        lines: &[LyricsLine],
        followed: Option<(usize, usize)>,
    ) -> Vec<(usize, Option<usize>)> {
        // the row each line of this sheet stands at and whether a break stands before it,
        // counted once however long the sheet is
        let mut rows = 0;
        let places = (0..lines.len())
            .map(|line| {
                let rest = instrumental_gap_before(lines, line) >= INSTRUMENTAL_BREAK;
                rows += usize::from(rest) + 1;
                (rows - 1, rest)
            })
            .collect::<Vec<_>>();
        let drawn = drawn.into_iter().collect::<Vec<_>>();
        // where each line of the earlier sheet stands in this one, by its place in the earlier
        let mut moved = vec![None; drawn.iter().filter(|row| **row == Row::Line).count()];
        for (now, from) in self.from.iter().enumerate() {
            if let Some(slot) = from.and_then(|from| moved.get_mut(from)) {
                *slot = Some(now);
            }
        }
        let mut line = 0;
        let mut held = (drawn.iter())
            .map(|row| {
                let now = moved.get(line).copied().flatten();
                let now = now.and_then(|now| places.get(now).copied());
                match row {
                    // a break this sheet dropped goes by the line it stood before
                    Row::Break => now.map(|(row, rest)| row - usize::from(rest)),
                    Row::Line => {
                        line += 1;
                        now.map(|(row, _)| row)
                    }
                    Row::Credit => None,
                }
            })
            .collect::<Vec<_>>();
        if let Some((left, now)) = followed
            && let Some(row @ None) = held.get_mut(left)
            && drawn[left] != Row::Credit
        {
            *row = Some(now);
        }
        // the nearest row still held before each row that is not, then the nearest after it
        let mut near = vec![None::<(usize, usize)>; held.len()];
        let mut last = None;
        for (at, (held, near)) in held.iter().zip(&mut near).enumerate() {
            match held {
                Some(now) => last = Some((at, *now)),
                None => *near = last.map(|(from, now)| (at - from, now)),
            }
        }
        let mut last = None;
        for (at, (held, near)) in held.iter().zip(&mut near).enumerate().rev() {
            match held {
                Some(now) => last = Some((at, *now)),
                None => {
                    let after = last.map(|(from, now)| (from - at, now));
                    *near = match (*near, after) {
                        (Some(before), Some(after)) if before.0 < after.0 => Some(before),
                        (before, after) => after.or(before),
                    };
                }
            }
        }
        (drawn.iter().zip(held).zip(near).enumerate())
            .map(|(at, ((row, held), near))| {
                let now = match row {
                    Row::Credit => Some(rows),
                    Row::Break | Row::Line => {
                        held.or_else(|| near.filter(|(away, _)| *away <= NEAR).map(|(_, now)| now))
                    }
                };
                (at, now)
            })
            .filter(|(at, now)| *now != Some(*at))
            .collect()
    }

    /// Whether the sheet rewrote anything at all.
    #[cfg(test)]
    fn pending(&self) -> bool {
        self.paragraph || !self.lines.is_empty()
    }
}

impl Fades {
    /// The fades of a sheet that took the place of the one these belong to at `now`, having
    /// rewritten `rewrites`. What it rewrote starts to come in, and a part still coming in on a
    /// line it kept carries on from when it began.
    pub(super) fn taken_over(&self, rewrites: &Rewrites, now: Instant) -> Self {
        let lines = (rewrites.from.iter().enumerate())
            .filter_map(|(index, from)| {
                let rewrite = rewrites.of(index);
                let was = from
                    .and_then(|from| self.lines.get(&from).copied())
                    .unwrap_or_default();
                let part = |rewritten: bool, was: Option<Instant>| match rewritten {
                    true => Some(now),
                    false => was,
                };
                let fade = match rewrite.line {
                    // a line that comes in whole brings all under it along
                    true => Fade {
                        line: Some(now),
                        rest: part(rewrite.rest, was.rest),
                        ..Fade::default()
                    },
                    false => Fade {
                        line: was.line,
                        romanization: part(rewrite.romanization, was.romanization),
                        voices: part(rewrite.voices, was.voices),
                        rest: part(rewrite.rest, was.rest),
                    },
                };
                (fade != Fade::default()).then_some((index, fade))
            })
            .collect();
        Self {
            lines,
            paragraph: match rewrites.paragraph {
                true => Some(now),
                false => self.paragraph,
            },
        }
    }

    /// When each part of the line `index` began to come in.
    pub(super) fn of(&self, index: usize) -> Fade {
        self.lines.get(&index).copied().unwrap_or_default()
    }

    /// When an unsynced sheet that reads anew began to come in.
    pub(super) fn paragraph(&self) -> Option<Instant> {
        self.paragraph
    }

    /// Lets stand whatever has come in by `now`, each fade lasting `span`.
    pub(super) fn settle(&mut self, now: Instant, span: Duration) {
        let running = |since: &mut Option<Instant>| {
            *since = since.filter(|since| now.saturating_duration_since(*since) < span);
        };
        self.lines.retain(|_, fade| {
            running(&mut fade.line);
            running(&mut fade.romanization);
            running(&mut fade.voices);
            running(&mut fade.rest);
            *fade != Fade::default()
        });
        running(&mut self.paragraph);
    }
}

/// The text of a romanization, empty without one.
fn romanized(text: &Option<music::RomanizedText>) -> &str {
    text.as_ref().map_or("", |romanized| &romanized.text)
}

/// A line as it reads, lowercased, its words kept apart by single spaces and only their letters,
/// digits and the marks that combine with them kept, so two sources that write a line with other
/// capitals or punctuation count as reading it the same, while "a part" and "apart" do not. The
/// marks stay because in many scripts they tell words apart, as tone marks do in Thai, and the
/// text is composed first, so a letter written with its accent or as the two apart reads alike.
fn reading(text: &str) -> String {
    let text = text.nfc().collect::<String>();
    text.split(|letter: char| !(letter.is_alphanumeric() || is_combining_mark(letter)))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// For each line of `new`, the line of `old` it reads as, found by the longest run of lines the
/// two share in order. A line rewritten to read as another line of the song, as a repeated
/// chorus line does, still has no line it came from. Among the longest runs it takes the one
/// whose lines are sung nearest to when they were before, so of two lines that read alike the
/// one that stayed where it was is the one kept.
///
/// Sheets that read alike line for line, as when one only gains timings or a romanization, are
/// paired without a table. Others past `PAIRING_MOST` are not paired at all, and every line
/// counts as new.
fn pairs(old: &[Reading], new: &[Reading]) -> Vec<Option<usize>> {
    let alike =
        old.len() == new.len() && old.iter().zip(new).all(|(was, now)| was.words == now.words);
    if alike {
        return (0..new.len()).map(Some).collect();
    }
    let width = new.len() + 1;
    if old.len().saturating_mul(new.len()) > PAIRING_MOST {
        return vec![None; new.len()];
    }
    // best[i * width + j] is how many lines `old[i..]` and `new[j..]` share in order, and how far
    // in time those lines moved in all for the run that moves them least
    let mut best = vec![(0u32, 0u32); (old.len() + 1) * width];
    let better = |one: (u32, u32), other: (u32, u32)| {
        one.0 > other.0 || (one.0 == other.0 && one.1 < other.1)
    };
    let paired = |best: &[(u32, u32)], i: usize, j: usize| {
        let (shared, moved) = best[(i + 1) * width + j + 1];
        let apart = old[i].start.abs_diff(new[j].start).as_millis();
        let apart = u32::try_from(apart).unwrap_or(u32::MAX);
        (shared + 1, moved.saturating_add(apart))
    };
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            let (dropped, added) = (best[(i + 1) * width + j], best[i * width + j + 1]);
            let apart = match better(added, dropped) {
                true => added,
                false => dropped,
            };
            best[i * width + j] = match old[i].words == new[j].words {
                true if !better(apart, paired(&best, i, j)) => paired(&best, i, j),
                _ => apart,
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut from = Vec::with_capacity(new.len());
    while j < new.len() {
        let here = best[i * width + j];
        if i < old.len() && old[i].words == new[j].words && paired(&best, i, j) == here {
            from.push(Some(i));
            i += 1;
            j += 1;
        } else if i < old.len() && best[(i + 1) * width + j] == here {
            i += 1;
        } else {
            from.push(None);
            j += 1;
        }
    }
    from
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::{LyricsWord, RomanizedText, WritingSystem};

    use super::*;

    const KEPT: Rewrite = Rewrite {
        line: false,
        romanization: false,
        voices: false,
        rest: false,
    };
    const LINE: Rewrite = Rewrite { line: true, ..KEPT };

    fn line(text: &str, start: u64) -> LyricsLine {
        LyricsLine {
            start: Duration::from_secs(start),
            end: Some(Duration::from_secs(start + 3)),
            text: text.to_owned(),
            ..LyricsLine::default()
        }
    }

    fn synced(lines: Vec<LyricsLine>) -> Script {
        Script::of(Some(&music::Lyrics::Synced {
            lines: lines.into(),
        }))
    }

    /// A sheet of `lines` sung one after another with no break before any of them.
    fn sheet(lines: &[&str]) -> Script {
        synced(
            (lines.iter().enumerate())
                .map(|(index, text)| line(text, index as u64 * 3))
                .collect(),
        )
    }

    fn plain(text: &str) -> Script {
        Script::of(Some(&music::Lyrics::Plain {
            text: text.to_owned(),
            romanized: None,
        }))
    }

    fn latin(text: &str) -> Option<RomanizedText> {
        Some(RomanizedText {
            text: text.to_owned(),
            writing_system: WritingSystem::Japanese,
        })
    }

    fn echo() -> Vec<LyricsLane> {
        vec![LyricsLane {
            start: Duration::from_secs(4),
            text: "echo".to_owned(),
            ..LyricsLane::default()
        }]
    }

    /// What `new` rewrites of each of its `lines` when it takes the place of `old`.
    fn rewritten(old: &Script, new: &Script, lines: usize) -> Vec<Rewrite> {
        let rewrites = old.rewritten_by(new);
        (0..lines).map(|index| rewrites.of(index)).collect()
    }

    #[test]
    fn reading_keeps_words_apart() {
        assert_eq!(reading("A PART!"), reading("a, part"));
        assert_ne!(
            reading("We are a part of it"),
            reading("We are apart of it")
        );
    }

    #[test]
    fn a_sheet_that_reads_the_same_rewrites_nothing() {
        let old = sheet(&["lanterns over the harbour", "we count the boats"]);
        let new = sheet(&["Lanterns over the harbour,", "We count the boats!"]);
        let rewrites = old.rewritten_by(&new);
        assert!(!rewrites.pending());
        assert_eq!(rewrites.carried(1), Some(1));
    }

    #[test]
    fn a_line_timed_again_or_word_by_word_keeps_still() {
        let old = synced(vec![line("slow tide", 0), line("low moon", 3)]);
        let mut worded = line("slow tide", 1);
        worded.words = Some(vec![
            LyricsWord {
                start: Duration::from_secs(1),
                end: Duration::from_secs(2),
                text: "slow ".to_owned(),
            },
            LyricsWord {
                start: Duration::from_secs(2),
                end: Duration::from_secs(3),
                text: "tide".to_owned(),
            },
        ]);
        let new = synced(vec![worded, line("low moon", 4)]);
        assert!(!old.rewritten_by(&new).pending());
    }

    #[test]
    fn a_rewritten_line_reading_as_another_still_comes_in() {
        let old = sheet(&["misheard", "chorus"]);
        let new = sheet(&["chorus", "chorus"]);
        assert_eq!(rewritten(&old, &new, 2), [LINE, KEPT]);
        let old = sheet(&["chorus", "misheard"]);
        assert_eq!(rewritten(&old, &new, 2), [KEPT, LINE]);
    }

    #[test]
    fn inserted_and_dropped_lines_keep_the_rest_paired() {
        let old = sheet(&["one", "two", "three", "four"]);
        let new = sheet(&["one", "added", "two", "four"]);
        let rewrites = old.rewritten_by(&new);
        assert_eq!(rewritten(&old, &new, 4), [KEPT, LINE, KEPT, KEPT]);
        assert_eq!(rewrites.carried(1), Some(2));
        assert_eq!(rewrites.carried(2), None);
        assert_eq!(rewrites.carried(3), Some(3));
    }

    #[test]
    fn a_new_romanization_comes_in_alone_under_its_line() {
        let old = sheet(&["hoshi", "sora"]);
        let mut romanized = line("hoshi", 0);
        romanized.romanized = latin("star");
        let new = synced(vec![romanized, line("sora", 3)]);
        let lane = Rewrite {
            romanization: true,
            ..KEPT
        };
        assert_eq!(rewritten(&old, &new, 2), [lane, KEPT]);
    }

    #[test]
    fn voices_behind_a_line_come_in_without_its_romanization() {
        let mut call = line("call", 0);
        call.romanized = latin("yobu");
        let old = synced(vec![call.clone(), line("answer", 3)]);
        call.secondary = echo();
        let new = synced(vec![call, line("answer", 3)]);
        let voices = Rewrite {
            voices: true,
            ..KEPT
        };
        assert_eq!(rewritten(&old, &new, 2), [voices, KEPT]);
    }

    #[test]
    fn a_line_that_changes_sides_comes_in_whole_and_is_still_the_same_line() {
        let old = sheet(&["call", "answer"]);
        let mut answer = line("answer", 3);
        answer.voice = Voice::Counter;
        answer.romanized = latin("kotae");
        let new = synced(vec![line("call", 0), answer]);
        assert_eq!(rewritten(&old, &new, 2), [KEPT, LINE]);
        assert_eq!(old.rewritten_by(&new).carried(1), Some(1));
    }

    #[test]
    fn a_break_comes_in_only_where_the_sheet_before_had_none() {
        let old = synced(vec![line("one", 6), line("two", 9), line("three", 12)]);
        // the first break stood before, the second is new, and the third comes with its line
        let new = synced(vec![
            line("one", 6),
            line("two", 20),
            line("three", 23),
            line("four", 40),
        ]);
        let rest = Rewrite { rest: true, ..KEPT };
        let both = Rewrite { rest: true, ..LINE };
        assert_eq!(rewritten(&old, &new, 4), [KEPT, rest, KEPT, both]);
    }

    #[test]
    fn synced_lyrics_over_unsynced_come_in_whole() {
        let new = sheet(&["one", "two"]);
        let rewrites = plain("one\ntwo").rewritten_by(&new);
        assert_eq!([rewrites.of(0), rewrites.of(1)], [LINE, LINE]);
        assert_eq!(rewrites.carried(0), None);
        assert!(!rewrites.paragraph);
    }

    #[test]
    fn an_unsynced_sheet_comes_in_only_when_it_reads_anew() {
        let old = plain("one\ntwo");
        assert!(!old.rewritten_by(&plain("One,\nTwo.")).pending());
        assert!(old.rewritten_by(&plain("one\nthree")).paragraph);
        assert!(sheet(&["one", "two"]).rewritten_by(&old).paragraph);
    }

    #[test]
    fn a_sheet_put_up_over_nothing_rewrites_nothing() {
        let new = sheet(&["one", "two"]);
        assert!(!Script::Blank.rewritten_by(&new).pending());
        assert!(!Script::Blank.rewritten_by(&plain("one")).pending());
        assert!(!new.rewritten_by(&Script::Blank).pending());
    }

    #[test]
    fn of_two_lines_that_read_alike_the_one_that_stayed_is_kept() {
        let old = sheet(&["first", "refrain", "last"]);
        let new = sheet(&["rewritten", "refrain", "refrain"]);
        let rewrites = old.rewritten_by(&new);
        assert_eq!(rewritten(&old, &new, 3), [LINE, KEPT, LINE]);
        assert_eq!(rewrites.carried(1), Some(1));
        // the last line is new, so a sung middle line hands nothing over to it
        assert_eq!(rewrites.carried(2), None);
    }

    #[test]
    fn a_song_begun_again_is_followed_afresh_and_an_update_inside_a_play_stands() {
        let (lines, words) = (sheet(&["one", "two"]), plain("one"));
        let better = sheet(&["one", "two", "three"]);
        // better lyrics while the play goes on
        assert_eq!(lines.arrival(&better, true, false), Arrival::Stands);
        assert_eq!(words.arrival(&plain("two"), true, false), Arrival::Stands);
        // the same or better lyrics as the song starts again, by repeat or by picking it again
        assert_eq!(lines.arrival(&lines, true, true), Arrival::Restarts);
        assert_eq!(lines.arrival(&better, true, true), Arrival::Restarts);
        assert_eq!(words.arrival(&words, true, true), Arrival::Restarts);
        // nothing like them was on show
        assert_eq!(lines.arrival(&better, false, false), Arrival::PutUp);
        assert_eq!(words.arrival(&lines, true, false), Arrival::PutUp);
        assert_eq!(Script::Blank.arrival(&lines, true, true), Arrival::PutUp);
    }

    /// Thirty lines with no break, of which `rewritten` reads anew, under `added` new ones.
    fn long_sheet(added: usize, rewritten: Option<usize>) -> Vec<LyricsLine> {
        let texts = (0..added).map(|index| format!("added {index}"));
        let texts = texts.chain((0..30).map(|index| match Some(index) == rewritten {
            true => "corrected".to_owned(),
            false => format!("line {index}"),
        }));
        (texts.enumerate())
            .map(|(index, text)| line(&text, index as u64 * 3))
            .collect()
    }

    #[test]
    fn a_rewritten_sung_line_keeps_the_sung_place_under_rows_added_above() {
        let old = long_sheet(0, None);
        let new = long_sheet(6, Some(20));
        let rewrites = synced(old).rewritten_by(&synced(new.clone()));
        // row 20 was sung, and its corrected line is sung at row 26 now
        let rekeyed = rewrites.rekeyed(drawn(30), &new, Some((20, 26)));
        let expected = (0..=30).map(|row| (row, Some(row + 6))).collect::<Vec<_>>();
        assert_eq!(rekeyed, expected);
        // which is the row the scroller holds where row 20 stood
        assert_eq!(ui::renamed(&rekeyed, &20), Some(&26));
    }

    #[test]
    fn a_reader_scrolled_away_keeps_the_nearest_line_the_new_sheet_still_holds() {
        let old = long_sheet(0, None);
        let new = long_sheet(6, Some(20));
        let rewrites = synced(old).rewritten_by(&synced(new.clone()));
        let rekeyed = rewrites.rekeyed(drawn(30), &new, None);
        // every row moved down six, and the rewritten one goes by the line after it
        assert_eq!(ui::renamed(&rekeyed, &3), Some(&9));
        assert_eq!(ui::renamed(&rekeyed, &19), Some(&25));
        assert_eq!(ui::renamed(&rekeyed, &20), Some(&27));
        assert_eq!(ui::renamed(&rekeyed, &21), Some(&27));
        assert_eq!(ui::renamed(&rekeyed, &30), Some(&36));
    }

    #[test]
    fn rows_move_up_when_the_new_sheet_drops_lines_above_them() {
        // the first six lines are gone, so the earlier sheet is the longer one
        let old = long_sheet(6, None);
        let new = long_sheet(0, None);
        let rewrites = synced(old).rewritten_by(&synced(new.clone()));
        let rekeyed = rewrites.rekeyed(drawn(36), &new, None);
        // a dropped row goes by the first kept line when that is near enough, and is gone before
        assert_eq!(ui::renamed(&rekeyed, &2), None);
        assert_eq!(ui::renamed(&rekeyed, &3), Some(&0));
        assert_eq!(ui::renamed(&rekeyed, &6), Some(&0));
        assert_eq!(ui::renamed(&rekeyed, &35), Some(&29));
        assert_eq!(ui::renamed(&rekeyed, &36), Some(&30));
    }

    #[test]
    fn rows_are_rekeyed_across_breaks_that_come_and_go() {
        // a break before the first line and before the third
        let old = vec![line("one", 6), line("two", 9), line("three", 20)];
        // the first break is gone, a line is added, and the other break stays
        let new = vec![
            line("added", 0),
            line("one", 3),
            line("two", 6),
            line("three", 20),
        ];
        let rewrites = synced(old).rewritten_by(&synced(new.clone()));
        let drawn = [
            Row::Break,
            Row::Line,
            Row::Line,
            Row::Break,
            Row::Line,
            Row::Credit,
        ];
        // The dropped break goes by the line it stood before. The added line takes the row the
        // break gave up, so every other row is where it was.
        assert_eq!(rewrites.rekeyed(drawn, &new, None), [(0, Some(1))]);
    }

    #[test]
    fn a_reader_of_a_sheet_with_nothing_kept_is_left_where_they_are() {
        // another transcription: no line survives, and the credit under it moves down a row
        let new = vec![line("uno", 0), line("dos", 3), line("tres", 6)];
        let rewrites = sheet(&["one", "two"]).rewritten_by(&synced(new.clone()));
        let rekeyed = rewrites.rekeyed(drawn(2), &new, None);
        assert_eq!(rekeyed, [(0, None), (1, None), (2, Some(3))]);
        // the scroller finds nothing to hold for either verse, least of all the credit
        assert_eq!(ui::renamed(&rekeyed, &0), None);
        assert_eq!(ui::renamed(&rekeyed, &1), None);
        // while a reader at the credit stays at the credit
        assert_eq!(ui::renamed(&rekeyed, &2), Some(&3));
    }

    #[test]
    fn the_line_sung_now_takes_the_sung_place_when_nothing_else_is_kept() {
        let new = vec![line("uno", 0), line("dos", 3), line("tres", 6)];
        let rewrites = sheet(&["one", "two"]).rewritten_by(&synced(new.clone()));
        let rekeyed = rewrites.rekeyed(drawn(2), &new, Some((0, 2)));
        // its neighbour goes by it, being a row away, and the credit by the credit
        assert_eq!(rekeyed, [(0, Some(2)), (1, Some(2)), (2, Some(3))]);
    }

    #[test]
    fn a_rewritten_ending_never_sends_its_reader_to_the_credit() {
        // six lines kept and the eight after them written anew
        let texts = |ending: &str| {
            (0..14)
                .map(|index| match index < 6 {
                    true => line(&format!("line {index}"), index * 3),
                    false => line(&format!("{ending} {index}"), index * 3),
                })
                .collect::<Vec<_>>()
        };
        let (old, new) = (texts("heard"), texts("corrected"));
        let rewrites = synced(old).rewritten_by(&synced(new.clone()));
        let rekeyed = rewrites.rekeyed(drawn(14), &new, None);
        // the rows next to the last kept line go by it, up to three rows away
        assert_eq!(ui::renamed(&rekeyed, &6), Some(&5));
        assert_eq!(ui::renamed(&rekeyed, &8), Some(&5));
        // further down nothing is held, and no row goes by the credit at row 14
        assert!((9..14).all(|row| ui::renamed(&rekeyed, &row).is_none()));
        assert!((0..14).all(|row| ui::renamed(&rekeyed, &row) != Some(&14)));
        assert_eq!(ui::renamed(&rekeyed, &14), Some(&14));
    }

    #[test]
    fn a_followed_credit_is_never_taken_for_a_line() {
        let new = vec![line("uno", 0), line("dos", 3), line("tres", 6)];
        let rewrites = sheet(&["one", "two"]).rewritten_by(&synced(new.clone()));
        // a row number past the lines names the credit, which keeps to the credit
        let rekeyed = rewrites.rekeyed(drawn(2), &new, Some((2, 1)));
        assert_eq!(rekeyed, [(0, None), (1, None), (2, Some(3))]);
    }

    #[test]
    fn a_mark_that_tells_two_words_apart_makes_another_line() {
        // the same Thai letters under one tone mark and under another, and a Latin word with
        // its accents written as marks of their own, acute and then grave
        assert_ne!(
            reading("\u{0e21}\u{0e48}\u{0e32}"),
            reading("\u{0e21}\u{0e49}\u{0e32}")
        );
        assert_ne!(
            reading("re\u{0301}sume\u{0301}"),
            reading("re\u{0300}sume\u{0300}")
        );
        // a mark with no letter of its own to compose into stays a mark of the word
        assert_eq!(reading("Q\u{0301}at!"), "q\u{0301}at");
    }

    #[test]
    fn a_letter_with_its_accent_reads_alike_however_it_is_written() {
        // one letter, and the same letter as an e under a combining acute
        assert_eq!(reading("caf\u{e9}"), reading("cafe\u{301}"));
        let old = sheet(&["un caf\u{e9}", "deux"]);
        let new = sheet(&["un cafe\u{301}", "deux"]);
        assert!(!old.rewritten_by(&new).pending());
    }

    #[test]
    fn a_copy_added_after_a_line_leaves_the_line_that_kept_its_time() {
        // the refrain stays where it was sung, and the sheet adds another after it
        let old = synced(vec![line("first", 0), line("refrain", 3)]);
        let new = synced(vec![
            line("rewritten", 0),
            line("refrain", 3),
            line("refrain", 6),
        ]);
        let rewrites = old.rewritten_by(&new);
        assert_eq!(rewritten(&old, &new, 3), [LINE, KEPT, LINE]);
        assert_eq!(rewrites.carried(1), Some(1));
    }

    #[test]
    fn a_copy_added_before_a_line_leaves_the_line_that_kept_its_time() {
        // the mirror: the refrain stays at three seconds, and another is added before it
        let old = synced(vec![line("refrain", 3), line("last", 6)]);
        let new = synced(vec![
            line("refrain", 0),
            line("refrain", 3),
            line("rewritten", 6),
        ]);
        let rewrites = old.rewritten_by(&new);
        assert_eq!(rewritten(&old, &new, 3), [LINE, KEPT, LINE]);
        assert_eq!(rewrites.carried(0), Some(1));
    }

    #[test]
    fn a_copy_far_from_the_ends_is_told_by_its_time_too() {
        let old = synced(vec![line("verse", 0), line("refrain", 9), line("end", 12)]);
        let new = synced(vec![
            line("verse", 0),
            line("refrain", 3),
            line("bridge", 6),
            line("refrain", 9),
            line("end", 12),
        ]);
        assert_eq!(rewritten(&old, &new, 5), [KEPT, LINE, LINE, KEPT, KEPT]);
    }

    /// `count` lines that all read apart, the line `changed` reading as nothing else does.
    fn many(count: u64, changed: Option<u64>) -> Vec<LyricsLine> {
        (0..count)
            .map(|index| match Some(index) == changed {
                true => line("corrected", index * 3),
                false => line(&format!("line {index}"), index * 3),
            })
            .collect()
    }

    /// The rows of a sheet of `lines` lines with no break, and the credit under them.
    fn drawn(lines: usize) -> impl Iterator<Item = Row> {
        std::iter::repeat_n(Row::Line, lines).chain([Row::Credit])
    }

    #[test]
    fn a_long_sheet_that_reads_the_same_is_paired_and_rekeyed_in_one_pass() {
        // a table for these lines would hold 3,600 million cells, and finding each line's row
        // by counting the breaks before it would take 1,800 million steps
        let lines = many(60_000, None);
        let mut romanized = lines.clone();
        for line in &mut romanized {
            line.romanized = latin("rain");
        }
        let (old, new) = (synced(lines), synced(romanized.clone()));
        let rewrites = old.rewritten_by(&new);
        assert_eq!(rewrites.carried(59_999), Some(59_999));
        let lane = Rewrite {
            romanization: true,
            ..KEPT
        };
        assert!((0..60_000).all(|index| rewrites.of(index) == lane));
        // every row stands where it stood, so the scroller is told nothing
        assert_eq!(rewrites.rekeyed(drawn(60_000), &romanized, None), []);
    }

    #[test]
    fn a_long_sheet_that_reads_apart_counts_as_new_and_moves_no_reader() {
        // one line of 60,000 corrected: too long to pair, so the sheet comes in whole
        let (old, new) = (many(60_000, None), many(60_000, Some(30_000)));
        let rewrites = synced(old).rewritten_by(&synced(new.clone()));
        assert!((0..60_000).all(|index| rewrites.of(index) == LINE));
        let rekeyed = rewrites.rekeyed(drawn(60_000), &new, None);
        // nothing a reader saw is left to hold, wherever they were, and the credit is the credit
        assert_eq!(rekeyed.len(), 60_000);
        assert!(rekeyed.iter().all(|(_, now)| now.is_none()));
        assert_eq!(ui::renamed(&rekeyed, &30_000), None);
        assert_eq!(ui::renamed(&rekeyed, &60_000), Some(&60_000));
    }

    #[test]
    fn a_sheet_just_within_reach_is_still_paired_line_by_line() {
        // 499 lines against 500 fit the table: one added at the top moves every row down one
        let old = many(499, None);
        let mut new = vec![line("added", 0)];
        new.extend(many(499, None).into_iter().map(|mut line| {
            line.start += Duration::from_secs(3);
            line
        }));
        let rewrites = synced(old).rewritten_by(&synced(new.clone()));
        assert_eq!(rewrites.of(0), LINE);
        assert!((1..500).all(|index| rewrites.of(index) == KEPT));
        let rekeyed = rewrites.rekeyed(drawn(499), &new, None);
        assert_eq!(rekeyed.len(), 500);
        assert!((rekeyed.iter()).all(|(was, now)| *now == Some(was + 1)));
    }

    #[test]
    fn a_fade_under_way_carries_on_under_the_next_sheet() {
        let (first, second) = (Instant::now(), Instant::now() + Duration::from_millis(100));
        let old = sheet(&["one", "two"]);
        let better = sheet(&["one", "added", "two"]);
        let fades = Fades::default().taken_over(&old.rewritten_by(&better), first);
        assert_eq!(fades.of(1).line, Some(first));

        // the next sheet adds a line above and a romanization under the line still coming in
        let mut added = line("added", 6);
        added.romanized = latin("kuwaeta");
        let best = synced(vec![line("zero", 0), line("one", 3), added, line("two", 9)]);
        let fades = fades.taken_over(&better.rewritten_by(&best), second);
        assert_eq!(fades.of(0).line, Some(second));
        assert_eq!(fades.of(1), Fade::default());
        assert_eq!(
            fades.of(2),
            Fade {
                line: Some(first),
                romanization: Some(second),
                ..Fade::default()
            }
        );
    }

    #[test]
    fn a_break_still_coming_in_carries_on_when_its_line_changes_sides() {
        let (first, second) = (Instant::now(), Instant::now() + Duration::from_millis(100));
        let old = synced(vec![line("one", 0), line("two", 3)]);
        // a break opens before the second line
        let better = synced(vec![line("one", 0), line("two", 12)]);
        let fades = Fades::default().taken_over(&old.rewritten_by(&better), first);
        assert_eq!(fades.of(1).rest, Some(first));

        // then that line turns out to be the other voice's, and comes in whole on its side
        let mut two = line("two", 12);
        two.voice = Voice::Counter;
        let best = synced(vec![line("one", 0), two]);
        let fades = fades.taken_over(&better.rewritten_by(&best), second);
        assert_eq!(
            fades.of(1),
            Fade {
                line: Some(second),
                rest: Some(first),
                ..Fade::default()
            }
        );
    }

    #[test]
    fn fades_stand_once_they_have_run_their_span() {
        let began = Instant::now();
        let span = Duration::from_millis(200);
        let old = sheet(&["one"]);
        let mut fades = Fades::default().taken_over(&old.rewritten_by(&sheet(&["two"])), began);
        fades.settle(began + span / 2, span);
        assert_eq!(fades.of(0).line, Some(began));
        fades.settle(began + span, span);
        assert_eq!(fades.of(0), Fade::default());

        let mut fades = Fades::default().taken_over(&plain("a").rewritten_by(&plain("b")), began);
        assert_eq!(fades.paragraph(), Some(began));
        fades.settle(began + span, span);
        assert_eq!(fades.paragraph(), None);
    }

    #[test]
    fn only_sheets_of_one_kind_carry_on() {
        let (lines, words) = (sheet(&["one"]), plain("one"));
        assert!(lines.carries_on(&sheet(&["two"])));
        assert!(words.carries_on(&plain("two")));
        assert!(!lines.carries_on(&words));
        assert!(!words.carries_on(&lines));
        assert!(!Script::Blank.carries_on(&lines));
    }
}
