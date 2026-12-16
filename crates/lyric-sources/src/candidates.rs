//! The songs a source opens at once, gathered so an excellent sheet answers as soon as no
//! better-matching song is still being asked.

use std::collections::HashMap;
use std::future::Future;

use anyhow::Result;
use music::{LyricsHit, LyricsQuery};
use tokio::task::{Id, JoinSet};

/// What asking a source for one song's sheets came to.
pub(crate) enum Found {
    /// Every request answered, with the hits they made, which may be none.
    Hits(Vec<LyricsHit>),
    /// A request failed before the song gave a hit, so its sheet is unknown rather than missing.
    Failed,
}

/// The songs a source is asking at once, each ranked by how far its length lies from the
/// track's, lower being closer.
#[derive(Default)]
pub(crate) struct Songs {
    tasks: JoinSet<Found>,
    ranks: HashMap<Id, u64>,
}

/// What the songs answered so far, kept apart from the tasks so the rule can be tested alone.
#[derive(Default)]
struct Tally {
    pending: Vec<u64>,
    hits: Vec<(u64, LyricsHit)>,
    failed: bool,
}

impl Songs {
    /// Asks one song, ranked by how far its length lies from the track's.
    pub(crate) fn spawn(&mut self, rank: u64, ask: impl Future<Output = Found> + Send + 'static) {
        let id = self.tasks.spawn(ask).id();
        self.ranks.insert(id, rank);
    }

    /// Every hit, returned once an excellent one with a known length arrives and no equally close or closer song
    /// is still being asked, which cancels the rest. Otherwise waits for every song. Fails only
    /// when no song gave a hit and one of them failed, so a lookup that could not ask can be told
    /// from one that found nothing.
    pub(crate) async fn gather(
        mut self,
        query: &LyricsQuery,
        source: &str,
    ) -> Result<Vec<LyricsHit>> {
        let mut tally = Tally {
            pending: self.ranks.values().copied().collect(),
            ..Tally::default()
        };
        while let Some(joined) = self.tasks.join_next_with_id().await {
            let (id, found) = match joined {
                Ok((id, found)) => (id, found),
                Err(error) => (error.id(), Found::Failed),
            };
            let rank = self.ranks.remove(&id).unwrap_or(u64::MAX);
            tally.landed(rank, found);
            if tally.settled(query) {
                log::debug!("lyrics: {source} answered before every song did");
                break;
            }
        }
        tally.finish(source)
    }
}

impl Tally {
    fn landed(&mut self, rank: u64, found: Found) {
        if let Some(at) = self.pending.iter().position(|pending| *pending == rank) {
            self.pending.swap_remove(at);
        }
        match found {
            Found::Hits(hits) => self.hits.extend(hits.into_iter().map(|hit| (rank, hit))),
            Found::Failed => self.failed = true,
        }
    }

    /// Whether a hit in hand is excellent, measured against a real length on both sides, and no
    /// song still being asked is as close or closer in length. A tie can win on album.
    fn settled(&self, query: &LyricsQuery) -> bool {
        !query.duration.is_zero()
            && self.hits.iter().any(|(rank, hit)| {
                hit.duration.is_some()
                    && lyrics::excellent(query, hit)
                    && self.pending.iter().all(|pending| pending > rank)
            })
    }

    fn finish(self, source: &str) -> Result<Vec<LyricsHit>> {
        if self.hits.is_empty() && self.failed {
            anyhow::bail!(
                "cannot ask {source} for a sheet: no song answered with one and a request failed"
            );
        }
        Ok(self.hits.into_iter().map(|(_, hit)| hit).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::{Lyrics, LyricsLine, LyricsWord, Voice};

    use super::*;

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Blinding Lights".to_owned(),
            artist: "The Weeknd".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        }
    }

    /// A sheet worded on every line across the whole track, or timed by line alone.
    fn sheet(worded: bool, duration: Option<u64>) -> LyricsHit {
        let lines = (0..19u64)
            .map(|index| {
                let start = Duration::from_secs(5 + index * 10);
                let words = (0..3u64)
                    .map(|word| LyricsWord {
                        start: start + Duration::from_millis(word * 900),
                        end: start + Duration::from_millis(word * 900 + 800),
                        text: format!("word{word} "),
                    })
                    .collect();
                LyricsLine {
                    start,
                    end: Some(start + Duration::from_millis(2_700)),
                    words: worded.then_some(words),
                    text: "word0 word1 word2".to_owned(),
                    romanized: None,
                    secondary: Vec::new(),
                    voice: Voice::Lead,
                }
            })
            .collect::<Vec<_>>();
        LyricsHit {
            source: "Test",
            trust: 0,
            lyrics: Lyrics::Synced {
                lines: lines.into(),
            },
            instrumental: false,
            title: "Blinding Lights".to_owned(),
            artist: "The Weeknd".to_owned(),
            album: None,
            duration: duration.map(Duration::from_secs),
            writers: Vec::new(),
            candidate: None,
        }
    }

    fn tally(ranks: &[u64]) -> Tally {
        Tally {
            pending: ranks.to_vec(),
            ..Tally::default()
        }
    }

    #[test]
    fn an_excellent_sheet_waits_for_closer_and_tied_songs() {
        let query = query();
        assert!(lyrics::excellent(&query, &sheet(true, Some(201))));

        let mut songs = tally(&[0, 1, 1, 4]);
        songs.landed(1, Found::Hits(vec![sheet(true, Some(201))]));
        assert!(!songs.settled(&query), "a closer song is still being asked");
        songs.landed(0, Found::Hits(Vec::new()));
        assert!(
            !songs.settled(&query),
            "a tie can still match the album better"
        );
        songs.landed(1, Found::Hits(vec![sheet(true, Some(199))]));
        assert!(songs.settled(&query), "only a farther song is left");
    }

    #[test]
    fn a_line_sheet_or_an_unknown_length_never_settles() {
        let query = query();
        let mut songs = tally(&[0, 1]);
        songs.landed(0, Found::Hits(vec![sheet(false, Some(200))]));
        songs.landed(0, Found::Hits(vec![sheet(true, None)]));
        assert!(!songs.settled(&query));

        let unknown = LyricsQuery {
            duration: Duration::ZERO,
            ..query
        };
        let mut songs = tally(&[0, 1]);
        songs.landed(0, Found::Hits(vec![sheet(true, Some(200))]));
        assert!(!songs.settled(&unknown));
    }

    #[test]
    fn failures_fail_only_when_nothing_was_found() {
        let mut songs = tally(&[0, 1]);
        songs.landed(0, Found::Failed);
        songs.landed(1, Found::Failed);
        assert!(songs.finish("Test").is_err());

        let mut songs = tally(&[0, 1]);
        songs.landed(0, Found::Failed);
        songs.landed(1, Found::Hits(vec![sheet(false, Some(200))]));
        assert_eq!(songs.finish("Test").expect("the hit is kept").len(), 1);

        let mut songs = tally(&[0]);
        songs.landed(0, Found::Hits(Vec::new()));
        assert!(songs.finish("Test").expect("nothing matched").is_empty());
    }
}
