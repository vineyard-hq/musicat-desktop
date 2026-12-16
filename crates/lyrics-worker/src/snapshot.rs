//! A complete lookup kept for publication: the exact NDJSON a client would have streamed, with
//! the stable winner's reply first, and the policy for how long it stays fresh and whether a
//! newer lookup may take its place.

use std::collections::HashSet;
use std::time::Duration;

use axum::body::Bytes;
use lyrics::{Grade, Selection};
use music::lyrics_wire::{Event, OPTIONAL_SOURCES, SOURCES};
use music::{LyricsHit, LyricsQuery};

use crate::server::{self, RESPONSE_LIMIT};

/// How long a lookup that found nothing stays fresh, the shortest lifetime of any snapshot.
pub const SHORTEST: Duration = Duration::from_secs(5 * 60);
/// How long a lookup whose best sheet is excellent stays fresh.
const EXCELLENT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long any other usable sheet, or a confirmed instrumental, stays fresh.
const USABLE: Duration = Duration::from_secs(60 * 60);

/// One complete lookup ready to serve: every core reply, any optional replies, and the closing
/// fresh `Done`, as one canonical NDJSON body. A new body leaves room to swap that line for the
/// stale one within the relay budget.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub body: Bytes,
    verdict: Selection,
    trials: Vec<(&'static str, Bytes)>,
}

impl Snapshot {
    /// The snapshot of a finished lookup from its reply `lines`, one NDJSON `Reply` each with its
    /// newline and no `Done`, or `None` unless every core source answered exactly once, every
    /// source is known, every line is well formed and the replies fit the relay budget beside
    /// the longest closing line.
    #[cfg(test)]
    pub fn build(query: &LyricsQuery, lines: &[Bytes]) -> Option<Self> {
        Self::refresh(query, lines, None)
    }

    /// Only missing optional replies can come from the last publication. An explicit empty
    /// reply counts as an answer and a missing core reply always makes the refresh incomplete.
    pub fn refresh(query: &LyricsQuery, lines: &[Bytes], old: Option<&Self>) -> Option<Self> {
        Self::assemble(query, lines, old, RESPONSE_LIMIT - reserve())
    }

    /// The snapshot of `lines` whose replies, including any carried forward from `old`, take
    /// at most `budget` bytes.
    fn assemble(
        query: &LyricsQuery,
        lines: &[Bytes],
        old: Option<&Self>,
        budget: usize,
    ) -> Option<Self> {
        let mut replies: Vec<(&'static str, Bytes)> = Vec::with_capacity(lines.len());
        let mut hits: Vec<LyricsHit> = Vec::new();
        let mut seen = HashSet::new();
        for line in lines {
            let json = framed(line)?;
            let event: Event = serde_json::from_slice(json).ok()?;
            let (source, found) = event.into_reply().ok()??;
            if !seen.insert(source) {
                return None;
            }
            hits.extend(found);
            replies.push((source, line.clone()));
        }
        if !SOURCES.iter().all(|source| seen.contains(source)) {
            return None;
        }

        let done = done();
        let mut size = replies.iter().map(|(_, line)| line.len()).sum::<usize>();
        if size > budget {
            return None;
        }

        if let Some(old) = old {
            for (source, line) in &old.trials {
                if seen.contains(source) || line.len() > budget - size {
                    continue;
                }
                let event: Event = serde_json::from_slice(line).ok()?;
                hits.extend(event.into_reply().ok()??.1);
                replies.push((source, line.clone()));
                size += line.len();
            }
        }
        let verdict = Selection::of(query, hits);
        let winner = match verdict {
            Selection::Sheet { source, .. } => Some(source),
            _ => None,
        };
        replies.sort_by_key(|(source, _)| (Some(*source) != winner, order(source)));

        let mut body = Vec::with_capacity(size + done.len());
        for (_, line) in &replies {
            body.extend_from_slice(line);
        }
        body.extend_from_slice(&done);
        Some(Self {
            body: Bytes::from(body),
            verdict,
            trials: replies
                .into_iter()
                .filter(|(name, _)| OPTIONAL_SOURCES.contains(name))
                .collect(),
        })
    }

    /// Re-evaluate a complete stored body with today's ranking. The winning source may
    /// have changed since the original publication. A body stored before the stale marker
    /// existed may fill the whole relay budget and is still read, so a refresh keeps comparing
    /// against it.
    pub fn read(query: &LyricsQuery, body: Bytes) -> Option<Self> {
        if body.len() > RESPONSE_LIMIT {
            return None;
        }
        let done = done();
        let replies = body.len().checked_sub(done.len())?;
        if body[replies..] != done[..] {
            return None;
        }
        let mut lines = Vec::new();
        let mut start = 0;
        while start < replies {
            let end = start + body[start..replies].iter().position(|b| *b == b'\n')? + 1;
            lines.push(body.slice(start..end));
            start = end;
        }
        Self::assemble(query, &lines, None, replies)
    }

    /// Whether this newer snapshot may take the place of `held`. A refresh never trades a sheet
    /// for a miss or an instrumental verdict, never trades a confirmed instrumental for a miss,
    /// and never takes a lower grade. Within one grade it must keep the match score, the vocal
    /// layers and the writer credits.
    pub fn replaces(&self, held: &Self) -> bool {
        self.verdict.replaces(held.verdict)
    }

    /// How long this snapshot may be served before it is looked up again.
    pub fn lifetime(&self) -> Duration {
        match self.verdict {
            Selection::Missing => SHORTEST,
            Selection::Instrumental => USABLE,
            Selection::Sheet {
                grade: Grade::Excellent,
                ..
            } => EXCELLENT,
            Selection::Sheet { .. } => USABLE,
        }
    }

    /// Whether the lookup found neither a sheet nor a confirmed instrumental.
    pub fn missing(&self) -> bool {
        self.verdict == Selection::Missing
    }
}

/// The JSON of one NDJSON line, or `None` unless it ends in its only newline.
fn framed(line: &[u8]) -> Option<&[u8]> {
    let (&b'\n', json) = line.split_last()? else {
        return None;
    };
    (!json.is_empty() && !json.contains(&b'\n')).then_some(json)
}

/// The fresh closing line, written exactly as the server writes it and as old clients read it.
pub fn done() -> Bytes {
    server::line(&Event::DONE, RESPONSE_LIMIT).expect("the closing event fits")
}

/// The closing line of a replay of a stored answer that is being looked up again.
pub fn stale() -> Bytes {
    server::line(&Event::Done { stale: true }, RESPONSE_LIMIT).expect("the closing event fits")
}

/// Leave room for a later stale replay when publishing a new snapshot.
fn reserve() -> usize {
    stale().len()
}

/// A stale replay of a stored `body`: its replies, shared rather than copied, then the stale
/// closing line. `None` when the body does not end in the fresh closing line or was stored
/// before the reservation and leaves no room for the longer line.
pub fn replay(body: &Bytes) -> Option<[Bytes; 2]> {
    let done = done();
    let stale = stale();
    let replies = body.len().checked_sub(done.len())?;
    if body[replies..] != done[..] || replies + stale.len() > RESPONSE_LIMIT {
        return None;
    }
    Some([body.slice(..replies), stale])
}

/// Where a source's reply goes after the winner's: core sources in their listed order, then
/// optional ones.
fn order(source: &str) -> usize {
    SOURCES
        .iter()
        .chain(OPTIONAL_SOURCES)
        .position(|known| *known == source)
        .unwrap_or(usize::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use music::{Lyrics, LyricsLine, LyricsWord, Voice};

    use super::*;

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Synthetic".to_owned(),
            artist: "Tester".to_owned(),
            album: None,
            duration: Duration::from_secs(263),
            track: None,
        }
    }

    fn hit(source: &'static str, lyrics: Lyrics) -> LyricsHit {
        LyricsHit {
            source,
            trust: 0,
            lyrics,
            instrumental: false,
            title: "Synthetic".to_owned(),
            artist: "Tester".to_owned(),
            album: None,
            duration: Some(Duration::from_secs(263)),
            writers: Vec::new(),
            candidate: None,
        }
    }

    /// Twelve lines, each timed word by word as a source measured them.
    fn worded(source: &'static str) -> LyricsHit {
        let lines: Vec<LyricsLine> = (0..12u64)
            .map(|index| {
                let base = Duration::from_secs(5 + index * 20);
                let words: Vec<LyricsWord> = [
                    (0, 310, "alpha "),
                    (370, 820, "bravo "),
                    (910, 1430, "charlie "),
                    (1520, 2300, "delta"),
                ]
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
            })
            .collect();
        hit(
            source,
            Lyrics::Synced {
                lines: lines.into(),
            },
        )
    }

    fn synced(source: &'static str) -> LyricsHit {
        let line = LyricsLine {
            start: Duration::ZERO,
            end: Some(Duration::from_secs(261)),
            text: "synthetic".to_owned(),
            romanized: None,
            words: None,
            secondary: Vec::new(),
            voice: Voice::Lead,
        };
        hit(
            source,
            Lyrics::Synced {
                lines: vec![line].into(),
            },
        )
    }

    fn instrumental(source: &'static str) -> LyricsHit {
        LyricsHit {
            instrumental: true,
            ..hit(source, Lyrics::default())
        }
    }

    fn line(source: &'static str, hits: Vec<LyricsHit>) -> Bytes {
        let mut bytes = serde_json::to_vec(&Event::reply(source, hits)).unwrap();
        bytes.push(b'\n');
        Bytes::from(bytes)
    }

    /// Every core source answering, with `found` given to the sources it names.
    fn lookup(found: Vec<LyricsHit>) -> Vec<Bytes> {
        SOURCES
            .iter()
            .map(|source| {
                let hits = found
                    .iter()
                    .filter(|hit| hit.source == *source)
                    .cloned()
                    .collect();
                line(source, hits)
            })
            .collect()
    }

    fn snapshot(found: Vec<LyricsHit>) -> Snapshot {
        Snapshot::build(&query(), &lookup(found)).unwrap()
    }

    /// A reply line from `source` of exactly `size` bytes, newline included.
    pub(crate) fn padded(source: &'static str, size: usize) -> Bytes {
        let reply = |length| {
            let hit = LyricsHit {
                source,
                title: "x".repeat(length),
                ..Default::default()
            };
            server::line(&Event::reply(source, vec![hit]), RESPONSE_LIMIT).unwrap()
        };
        let line = reply(size - reply(0).len());
        assert_eq!(line.len(), size);
        line
    }

    /// Every core source answering, the first with a reply padded so the replies take `size`.
    fn filled(size: usize) -> Vec<Bytes> {
        let mut lines = lookup(Vec::new());
        let rest = lines[1..].iter().map(|line| line.len()).sum::<usize>();
        lines[0] = padded(SOURCES[0], size - rest);
        lines
    }

    #[test]
    fn a_new_snapshot_leaves_room_to_replay_it_as_stale() {
        let query = query();
        let grow = stale().len() - done().len();
        let largest = Snapshot::build(&query, &filled(RESPONSE_LIMIT - reserve())).unwrap();
        assert_eq!(largest.body.len() + grow, RESPONSE_LIMIT);
        let [replies, close] = replay(&largest.body).unwrap();
        assert_eq!(close, stale());
        assert_eq!(replies.len() + close.len(), RESPONSE_LIMIT);
        assert_eq!(replies.as_ptr(), largest.body.as_ptr());
        assert!(Snapshot::build(&query, &filled(RESPONSE_LIMIT - reserve() + 1)).is_none());

        let mut legacy = filled(RESPONSE_LIMIT - done().len()).concat();
        legacy.extend_from_slice(&done());
        let legacy = Bytes::from(legacy);
        assert_eq!(legacy.len(), RESPONSE_LIMIT);
        assert_eq!(Snapshot::read(&query, legacy.clone()).unwrap().body, legacy);
        assert!(replay(&legacy).is_none());

        let mut unclosed = largest.body.to_vec();
        unclosed.truncate(largest.body.len() - done().len());
        unclosed.extend_from_slice(&stale());
        assert!(replay(&Bytes::from(unclosed)).is_none());
    }

    #[test]
    fn a_kept_trial_never_takes_the_room_of_the_stale_close() {
        let trial = line("Kuwo", vec![synced("Kuwo")]);
        let mut original = lookup(Vec::new());
        original.push(trial.clone());
        let old = Snapshot::build(&query(), &original).unwrap();
        let room = RESPONSE_LIMIT - reserve();

        let crowded = filled(room - trial.len() + 1);
        let next = Snapshot::refresh(&query(), &crowded, Some(&old)).unwrap();
        assert_eq!(next.body, Snapshot::build(&query(), &crowded).unwrap().body);

        let fits = filled(room - trial.len());
        let next = Snapshot::refresh(&query(), &fits, Some(&old)).unwrap();
        assert_eq!(next.body.len() + reserve() - done().len(), RESPONSE_LIMIT);
        assert!(replay(&next.body).is_some());
    }

    #[test]
    fn only_a_complete_well_formed_lookup_is_kept() {
        let query = query();
        let complete = lookup(Vec::new());
        assert!(Snapshot::build(&query, &complete).is_some());
        assert!(Snapshot::build(&query, &complete[1..]).is_none());

        let mut duplicate = complete.clone();
        duplicate.push(line("Kugou", Vec::new()));
        assert!(Snapshot::build(&query, &duplicate).is_none());

        let mut trial = complete.clone();
        trial.push(line("Kuwo", Vec::new()));
        assert!(Snapshot::build(&query, &trial).is_some());

        let mut oversized = complete;
        let mut huge = synced("QQ Music");
        huge.title = "x".repeat(RESPONSE_LIMIT);
        oversized.push(line("QQ Music", vec![huge]));
        assert!(Snapshot::build(&query, &oversized).is_none());
    }

    #[test]
    fn the_winner_leads_and_the_body_reads_back_exactly() {
        let query = query();
        let mut lines = lookup(vec![synced("Apple Music"), worded("LrcLib")]);
        lines.insert(0, line("Kuwo", Vec::new()));
        lines.reverse();
        let snapshot = Snapshot::build(&query, &lines).unwrap();

        assert!(snapshot.body.starts_with(&lines[1]));
        lines.reverse();
        assert_eq!(Snapshot::build(&query, &lines).unwrap().body, snapshot.body);
        let read = Snapshot::read(&query, snapshot.body.clone()).unwrap();
        assert_eq!(read.body, snapshot.body);
        assert_eq!(read.verdict, snapshot.verdict);

        let truncated = snapshot.body.slice(..snapshot.body.len() - 1);
        assert!(Snapshot::read(&query, truncated).is_none());
    }

    #[test]
    fn a_trial_that_did_not_answer_keeps_its_previous_reply() {
        let core = lookup(vec![worded("Apple Music")]);
        let mut original = core.clone();
        original.push(line("Kuwo", vec![synced("Kuwo")]));
        let old = Snapshot::build(&query(), &original).unwrap();
        let next = Snapshot::refresh(&query(), &core, Some(&old)).unwrap();
        assert_eq!(next.body, old.body);
        assert!(Snapshot::refresh(&query(), &core[1..], Some(&old)).is_none());
        let mut answered = core;
        answered.push(line("Kuwo", vec![]));
        assert_eq!(
            Snapshot::refresh(&query(), &answered, Some(&old))
                .unwrap()
                .body,
            Snapshot::build(&query(), &answered).unwrap().body
        );
    }

    #[test]
    fn verdicts_set_the_lifetime() {
        let excellent = snapshot(vec![worded("Apple Music")]);
        let usable = snapshot(vec![synced("Kugou")]);
        let instrumental = snapshot(vec![instrumental("NetEase")]);
        let missing = snapshot(Vec::new());
        assert_eq!(excellent.lifetime(), EXCELLENT);
        assert_eq!(usable.lifetime(), USABLE);
        assert_eq!(instrumental.lifetime(), USABLE);
        assert_eq!(missing.lifetime(), SHORTEST);
        assert!(missing.missing());
        assert!(!instrumental.missing() && !usable.missing());
    }

    #[test]
    fn a_refresh_never_takes_something_worse() {
        let excellent = snapshot(vec![worded("Apple Music")]);
        let usable = snapshot(vec![synced("Kugou")]);
        let instrumental = snapshot(vec![instrumental("NetEase")]);
        let missing = snapshot(Vec::new());

        for worse in [&usable, &instrumental, &missing] {
            assert!(!worse.replaces(&excellent));
        }
        assert!(!missing.replaces(&usable));
        assert!(!instrumental.replaces(&usable));
        assert!(!missing.replaces(&instrumental));
        assert!(usable.replaces(&instrumental));
        assert!(excellent.replaces(&usable));
        assert!(excellent.replaces(&excellent));
        assert!(missing.replaces(&missing));

        let mut credited = worded("Apple Music");
        credited.writers = vec!["Synthetic Writer".to_owned()];
        let credited = snapshot(vec![credited]);
        assert!(!excellent.replaces(&credited));
        assert!(credited.replaces(&excellent));
    }
}
