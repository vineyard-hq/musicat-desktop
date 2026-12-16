//! What a refresh must preserve, judged by the same automatic selection as playback.

use music::{Lyrics, LyricsHit, LyricsQuery};

use crate::{Grade, automatic_grade, instrumental, rank_with_priority, score};

/// The winning sheet and its native detail, or the reason there is no sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Missing,
    Instrumental,
    Sheet {
        source: &'static str,
        grade: Grade,
        score: i64,
        counter: bool,
        background: bool,
        credited: bool,
    },
}

impl Selection {
    /// Ranking prepares the words on its own copy. Keep the original source replies for storage.
    pub fn of(query: &LyricsQuery, hits: Vec<LyricsHit>) -> Self {
        let instrumental = instrumental(query, &hits);
        let ranked = rank_with_priority(query, hits, &[], true);
        let Some(hit) = ranked.first() else {
            return match instrumental {
                true => Self::Instrumental,
                false => Self::Missing,
            };
        };
        let (counter, background) = match &hit.lyrics {
            Lyrics::Synced { lines } => (
                lines.iter().any(|line| !line.voice.lead()),
                lines.iter().any(|line| !line.secondary.is_empty()),
            ),
            _ => (false, false),
        };
        Self::Sheet {
            source: hit.source,
            grade: automatic_grade(query, hit),
            score: score(query, hit),
            counter,
            background,
            credited: !hit.writers.is_empty(),
        }
    }

    /// Accept equal-quality corrections. At the same grade, keep match confidence, each
    /// vocal part and writer credits. A confirmed instrumental only gives way to real lyrics.
    pub fn replaces(self, held: Self) -> bool {
        match (self, held) {
            (_, Self::Missing) => true,
            (Self::Missing, _) => false,
            (_, Self::Instrumental) => true,
            (Self::Instrumental, _) => false,
            (
                Self::Sheet {
                    grade,
                    score,
                    counter,
                    background,
                    credited,
                    ..
                },
                Self::Sheet {
                    grade: old,
                    score: previous,
                    counter: duet,
                    background: backing,
                    credited: writers,
                    ..
                },
            ) => {
                grade > old
                    || (grade == old
                        && score >= previous
                        && counter >= duet
                        && background >= backing
                        && credited >= writers)
            }
        }
    }
}
