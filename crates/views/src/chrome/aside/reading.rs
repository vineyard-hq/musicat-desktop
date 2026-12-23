//! How a lyrics sheet reads, line by line, which tells the lines a sheet put up in place of
//! another rewrote from the ones it kept.

use std::collections::HashMap;

use music::{LyricsLane, LyricsLine, Voice};

use super::sheet::INSTRUMENTAL_BREAK;
use super::verse::instrumental_gap_before;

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

    /// Whether an unsynced sheet reads anew.
    pub(super) fn paragraph(&self) -> bool {
        self.paragraph
    }

    /// Whether anything is left to bring in.
    pub(super) fn pending(&self) -> bool {
        self.paragraph || !self.lines.is_empty()
    }
}

/// The text of a romanization, empty without one.
fn romanized(text: &Option<music::RomanizedText>) -> &str {
    text.as_ref().map_or("", |romanized| &romanized.text)
}

/// A line as it reads, lowercased, its words kept apart by single spaces and only their letters
/// and digits kept, so two sources that write a line with other capitals or punctuation count as
/// reading it the same, while "a part" and "apart" do not.
fn reading(text: &str) -> String {
    text.split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// For each line of `new`, the line of `old` it reads as, found by the longest run of lines the
/// two share in order. A line rewritten to read as another line of the song, as a repeated
/// chorus line does, still has no line it came from.
fn pairs(old: &[Reading], new: &[Reading]) -> Vec<Option<usize>> {
    // shared[i][j] is how many lines `old[i..]` and `new[j..]` share in order
    let mut shared = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            shared[i][j] = match old[i].words == new[j].words {
                true => shared[i + 1][j + 1] + 1,
                false => shared[i + 1][j].max(shared[i][j + 1]),
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut from = Vec::with_capacity(new.len());
    while j < new.len() {
        if i < old.len() && old[i].words == new[j].words {
            from.push(Some(i));
            i += 1;
            j += 1;
        } else if i < old.len() && shared[i + 1][j] > shared[i][j + 1] {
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
        assert!(!rewrites.paragraph());
    }

    #[test]
    fn an_unsynced_sheet_comes_in_only_when_it_reads_anew() {
        let old = plain("one\ntwo");
        assert!(!old.rewritten_by(&plain("One,\nTwo.")).pending());
        assert!(old.rewritten_by(&plain("one\nthree")).paragraph());
        assert!(sheet(&["one", "two"]).rewritten_by(&old).paragraph());
    }

    #[test]
    fn a_sheet_put_up_over_nothing_rewrites_nothing() {
        let new = sheet(&["one", "two"]);
        assert!(!Script::Blank.rewritten_by(&new).pending());
        assert!(!Script::Blank.rewritten_by(&plain("one")).pending());
        assert!(!new.rewritten_by(&Script::Blank).pending());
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
