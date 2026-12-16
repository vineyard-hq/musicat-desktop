//! What one background request means for a held answer. Pure and off the UI thread: the caller
//! schedules the request, guards the generation and saves what this reports as changed. Nothing
//! here touches the sheet a play has locked, and a background answer never earns the grace a
//! finished prefetch gets.

use lyrics::Selection;
use music::lyrics_wire::{Background, ONLINE, Request, Revision, SOURCES};
use music::{LyricsHit, LyricsQuery};

use super::{Adoption, Found, merge, usable_online, weigh};

impl Found {
    /// Applies what a background request established about exactly the recording `query` asks
    /// for, for the next play. Says whether anything changed that needs saving: clocks, the
    /// revision, coverage or sheets.
    ///
    /// Only a validated revision of this recording, or a complete fresh discovery, advances
    /// `checked`. A 404 leaves the sheets and clocks alone and makes the next play ask Musicat
    /// Online again. A stale or partial discovery only fills in when nothing better is held.
    pub(super) fn refresh(&mut self, query: &LyricsQuery, answer: Background, now: u64) -> bool {
        let request = Request::from(query);
        let changed = match answer {
            Background::Fresh(revision) => {
                if !revision.matches(&request) {
                    log::debug!("lyrics: a background revision names another recording");
                    return false;
                }
                let sources = SOURCES.to_vec();
                self.validated(query, revision, sources, now)
                    .unwrap_or(false)
            }
            Background::Gone => self.gone(&request),
            Background::Discovery {
                stale,
                revision,
                replies,
            } => self.discovered(query, &request, stale, revision, replies, now),
        };
        if changed {
            self.recording = Some(request.fingerprint());
        }
        changed
    }

    /// Takes a whole validated revision through [`weigh`] and certifies the check, saying whether
    /// anything changed. `None` when the body cannot be read, in which case nothing did.
    fn validated(
        &mut self,
        query: &LyricsQuery,
        revision: Revision,
        sources: Vec<&'static str>,
        now: u64,
    ) -> Option<bool> {
        let prior = self
            .revision
            .as_ref()
            .filter(|prior| prior.matches(&Request::from(query)));
        let adoption = weigh(query, prior, &self.hits, revision);
        if adoption == Adoption::Reject {
            return None;
        }
        self.backfill.recover = false;
        let adopted = self.adopt(query, adoption, now);
        Some(self.certify(sources, now) | adopted)
    }

    /// The held handle expired. Its sheets and clocks stay, and the next play asks Musicat
    /// Online again with an ordinary lookup instead of a check bound to fail. No stale delivery
    /// is recorded, since the server never said its answer was stale.
    fn gone(&mut self, request: &Request) -> bool {
        if !self
            .revision
            .as_ref()
            .is_some_and(|revision| revision.matches(request))
        {
            return false;
        }
        self.replaces = self.revision.take().map(|prior| prior.etag().to_owned());
        self.backfill.recover = true;
        self.prefetched = None;
        self.answered.retain(|source| *source != ONLINE);
        true
    }

    /// One discovery lookup. Its replies are kept only for this recording, and only a reply
    /// from every core source counts as complete.
    fn discovered(
        &mut self,
        query: &LyricsQuery,
        request: &Request,
        stale: bool,
        revision: Option<Revision>,
        replies: Vec<(&'static str, Vec<LyricsHit>)>,
        now: u64,
    ) -> bool {
        let sources: Vec<&'static str> = replies.iter().map(|(source, _)| *source).collect();
        let complete = SOURCES.iter().all(|core| sources.contains(core));
        let found: Vec<LyricsHit> = replies
            .into_iter()
            .flat_map(|(_, hits)| hits)
            .filter(|hit| {
                music::lyrics_wire::source(hit.source).is_some()
                    && lyrics::same_performance(query, hit)
            })
            .collect();
        if revision
            .as_ref()
            .is_some_and(|value| !value.matches(request))
        {
            return false;
        }
        if !complete || stale {
            let improved = self.fall_back(query, found);
            if complete && stale {
                self.record_delivery(&[ONLINE], Some(query), now);
                if !self.answered.contains(&ONLINE) {
                    self.answered.push(ONLINE);
                }
                return true;
            }
            return improved;
        }
        self.backfill.completed = now;
        self.backfill.recover = false;
        if let Some(revision) = revision {
            return self
                .validated(query, revision, sources, now)
                .unwrap_or(false);
        }
        self.legacy(query, found, sources, now)
    }

    /// A complete fresh answer without a revision, from a worker that keeps none. Each source
    /// is replaced only by a sheet of at least its quality, and a held revision of this
    /// recording with a usable sheet keeps its sheets until a check replaces them as a set.
    fn legacy(
        &mut self,
        query: &LyricsQuery,
        found: Vec<LyricsHit>,
        sources: Vec<&'static str>,
        now: u64,
    ) -> bool {
        let request = Request::from(query);
        let protected = self
            .revision
            .as_ref()
            .is_some_and(|revision| revision.matches(&request))
            && usable_online(query, &self.hits);
        let before = self.hits.clone();
        let dropped = self.revision.take().is_some();
        match protected {
            true => {
                let new: Vec<LyricsHit> = found
                    .into_iter()
                    .filter(|hit| !self.hits.iter().any(|held| held.source == hit.source))
                    .collect();
                self.hits.extend(new);
            }
            false => {
                // A complete answer without a handle supersedes one made for another take.
                merge(query, &mut self.hits, found);
            }
        }
        self.retire_fallback(query);
        let replaced = self.hits != before;
        if replaced {
            self.changed = now;
            self.shown = None;
        }
        self.certify(sources, now) | replaced | dropped
    }

    /// A stale or partial answer cannot certify anything. Its sheets fill in only when they
    /// beat what is held, from sources that hold nothing, so a replay never undoes a
    /// correction and every clock and the revision stay as they were.
    fn fall_back(&mut self, query: &LyricsQuery, found: Vec<LyricsHit>) -> bool {
        let new: Vec<LyricsHit> = found
            .into_iter()
            .filter(|hit| !self.hits.iter().any(|held| held.source == hit.source))
            .collect();
        if new.is_empty() {
            return false;
        }
        let online: Vec<LyricsHit> = self
            .hits
            .iter()
            .filter(|hit| music::lyrics_wire::source(hit.source).is_some())
            .cloned()
            .collect();
        let held = Selection::of(query, online.clone());
        let joined = Selection::of(query, online.into_iter().chain(new.clone()).collect());
        if !(joined.replaces(held) && !held.replaces(joined)) {
            return false;
        }
        self.hits.extend(new);
        self.shown = None;
        true
    }

    /// Records a complete fresh check of Musicat Online by `sources` at `now`, saying whether
    /// that changed anything kept. It never grants the grace of a finished prefetch.
    fn certify(&mut self, sources: Vec<&'static str>, now: u64) -> bool {
        let retried = self.stale.take().is_some();
        let mut changed = retried || self.checked != now;
        self.checked = now;
        self.prefetched = None;
        for name in std::iter::once(ONLINE).chain(sources) {
            if !self.answered.contains(&name) {
                self.answered.push(name);
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::lyrics_wire::{Background, Event, ONLINE, Request, Revision, SOURCES};
    use music::{Lyrics as Sheet, LyricsHit, LyricsLane, LyricsLine, LyricsQuery, LyricsWord};

    use super::Found;

    const NOW: u64 = 2_000_000_000;
    const HOUR: u64 = 60 * 60;
    const HANDLE: &str = "0123456789abcdef0123456789abcdef";
    const RENEWED: &str = "fedcba9876543210fedcba9876543210";

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "title".to_owned(),
            artist: "artist".to_owned(),
            duration: Duration::from_secs(263),
            ..LyricsQuery::default()
        }
    }

    /// Twelve lines of placeholder words, each word timed, the second word moved by `shift`.
    fn worded(shift: Duration) -> Sheet {
        let phrase = [
            (0, 310, "alpha "),
            (370, 820, "bravo "),
            (910, 1430, "charlie "),
            (1520, 2300, "delta"),
        ];
        let lines: Vec<LyricsLine> = (0..12)
            .map(|index| {
                let base = Duration::from_secs(5 + index * 20);
                let words: Vec<LyricsWord> = phrase
                    .iter()
                    .enumerate()
                    .map(|(at, (start, end, text))| LyricsWord {
                        start: base
                            + Duration::from_millis(*start)
                            + if at == 1 { shift } else { Duration::ZERO },
                        end: base + Duration::from_millis(*end),
                        text: (*text).to_owned(),
                    })
                    .collect();
                LyricsLine {
                    start: base,
                    end: words.last().map(|word| word.end),
                    text: words.iter().map(|word| word.text.as_str()).collect(),
                    words: Some(words),
                    ..Default::default()
                }
            })
            .collect();
        Sheet::Synced {
            lines: lines.into(),
        }
    }

    fn lined() -> Sheet {
        let Sheet::Synced { lines } = worded(Duration::ZERO) else {
            unreachable!()
        };
        let mut lines = lines.to_vec();
        for line in &mut lines {
            line.words = None;
        }
        Sheet::Synced {
            lines: lines.into(),
        }
    }

    fn hit(source: &'static str, lyrics: Sheet) -> LyricsHit {
        LyricsHit {
            source,
            lyrics,
            title: "title".to_owned(),
            artist: "artist".to_owned(),
            duration: Some(Duration::from_secs(263)),
            ..Default::default()
        }
    }

    /// A worded sheet sung by two voices, with backing vocals and writer credits.
    fn layered(shift: Duration) -> LyricsHit {
        let Sheet::Synced { lines } = worded(shift) else {
            unreachable!()
        };
        let mut lines = lines.to_vec();
        lines[1].voice = music::Voice::Counter;
        let start = lines[0].start;
        lines[0].secondary.push(LyricsLane {
            start,
            text: "echo".to_owned(),
            ..Default::default()
        });
        LyricsHit {
            writers: vec!["Writer".to_owned()],
            ..hit(
                "Apple Music",
                Sheet::Synced {
                    lines: lines.into(),
                },
            )
        }
    }

    /// Every core reply for `query`, each with the sheets in `hits` from it.
    fn replies(hits: &[LyricsHit]) -> Vec<(&'static str, Vec<LyricsHit>)> {
        SOURCES
            .iter()
            .map(|source| {
                let found = hits
                    .iter()
                    .filter(|hit| hit.source == *source)
                    .cloned()
                    .collect();
                (*source, found)
            })
            .collect()
    }

    fn publication(query: &LyricsQuery, handle: &str, hits: &[LyricsHit]) -> Revision {
        let mut body = String::new();
        for (source, found) in replies(hits) {
            body += &(serde_json::to_string(&Event::reply(source, found)).unwrap() + "\n");
        }
        body += "{\"type\":\"done\"}\n";
        Revision::new(Request::from(query).fingerprint(), handle, body.as_bytes()).unwrap()
    }

    /// A held answer from a complete check at `checked`, changed at `changed`, under `HANDLE`.
    fn held(hits: Vec<LyricsHit>, checked: u64, changed: u64) -> Found {
        let mut answered = vec![ONLINE];
        answered.extend(SOURCES.iter().copied());
        Found {
            revision: Some(publication(&query(), HANDLE, &hits)),
            hits,
            answered,
            checked,
            changed,
            ..Found::default()
        }
    }

    #[test]
    fn a_same_grade_correction_reaches_the_next_play_whole() {
        let mut found = held(vec![layered(Duration::ZERO)], NOW - HOUR, 5);
        found.prefetched = Some(query());
        let corrected = layered(Duration::from_millis(25));
        let revision = publication(&query(), RENEWED, std::slice::from_ref(&corrected));
        assert!(found.refresh(&query(), Background::Fresh(revision.clone()), NOW));
        assert_eq!(found.hits, [corrected]);
        assert_eq!(found.revision, Some(revision));
        assert_eq!((found.checked, found.changed), (NOW, NOW));
        assert!(found.answered.contains(&ONLINE));
        // a background check never earns a prefetch's grace
        assert!(found.prefetched.is_none());
    }

    #[test]
    fn a_new_revision_without_voices_or_credits_keeps_the_held_sheet() {
        let best = layered(Duration::ZERO);
        let mut found = held(vec![best.clone()], NOW - HOUR, 5);
        let plain = LyricsHit {
            trust: best.trust + 1,
            ..hit("Kugou", worded(Duration::from_millis(40)))
        };
        let revision = publication(&query(), RENEWED, &[plain]);
        assert!(found.refresh(&query(), Background::Fresh(revision.clone()), NOW));
        // timing, lanes, the second voice and the credits all stay
        assert_eq!(found.hits, [best]);
        assert_eq!(found.revision, Some(revision));
        assert_eq!(found.checked, NOW);
    }

    #[test]
    fn the_same_content_advances_only_the_check() {
        let hits = vec![layered(Duration::ZERO)];
        let mut found = held(hits.clone(), NOW - HOUR, 5);
        let renewed = publication(&query(), RENEWED, &hits);
        assert!(found.refresh(&query(), Background::Fresh(renewed.clone()), NOW));
        assert_eq!((found.checked, found.changed), (NOW, 5));
        assert_eq!(found.hits, hits);
        assert_eq!(found.revision, Some(renewed.clone()));
        // the same answer at the same moment has nothing to save
        assert!(!found.refresh(&query(), Background::Fresh(renewed), NOW));
    }

    #[test]
    fn a_404_makes_the_next_play_ask_again_without_losing_anything() {
        let hits = vec![layered(Duration::ZERO)];
        let mut found = held(hits.clone(), NOW - HOUR, 5);
        assert!(found.refresh(&query(), Background::Gone, NOW));
        assert_eq!(found.hits, hits);
        assert_eq!((found.checked, found.changed), (NOW - HOUR, 5));
        assert!(found.revision.is_none() && found.stale.is_none());
        assert!(!found.answered.contains(&ONLINE));
        // the sources' own coverage stays for the sources asked directly
        assert!(found.answered.contains(&"Apple Music"));
        assert!(!found.refresh(&query(), Background::Gone, NOW));
    }

    #[test]
    fn a_stale_or_partial_answer_never_replaces_a_held_sheet_or_its_clocks() {
        let best = layered(Duration::ZERO);
        let older = layered(Duration::from_millis(10));
        for (stale, partial) in [(true, false), (false, true)] {
            let mut found = held(vec![best.clone()], NOW - HOUR, 5);
            let revision = found.revision.clone();
            let mut sent = replies(&[older.clone(), hit("Kugou", lined())]);
            if partial {
                sent.retain(|(source, _)| *source != "NetEase");
            }
            let answer = Background::Discovery {
                stale,
                revision: None,
                replies: sent,
            };
            assert_eq!(found.refresh(&query(), answer, NOW), stale);
            assert_eq!(found.stale.is_some(), stale);
            assert_eq!(found.hits, std::slice::from_ref(&best));
            assert_eq!(found.revision, revision);
            assert_eq!((found.checked, found.changed), (NOW - HOUR, 5));
            assert!(found.answered.contains(&ONLINE));
        }
    }

    #[test]
    fn a_stale_or_partial_answer_fills_in_only_when_nothing_better_is_held() {
        let sheet = hit("Kugou", lined());
        for (stale, partial) in [(true, false), (false, true)] {
            let mut found = Found::default();
            let mut sent = replies(std::slice::from_ref(&sheet));
            if partial {
                sent.retain(|(source, _)| *source != "NetEase");
            }
            let answer = Background::Discovery {
                stale,
                revision: None,
                replies: sent,
            };
            assert!(found.refresh(&query(), answer, NOW));
            assert_eq!(found.hits, std::slice::from_ref(&sheet));
            assert_eq!(found.checked, 0);
            assert_eq!(found.stale.is_some(), stale);
            assert_eq!(found.answered.contains(&ONLINE), stale);
            if stale {
                use super::super::sync::{due, request_for};
                assert!(!due(&found, &query(), NOW + 1, true));
                assert!(due(&found, &query(), NOW + 75, false));
                assert!(request_for(&found, &query(), false).is_none());
                assert!(request_for(&found, &query(), true).is_some());
                let fresh = Background::Discovery {
                    stale: false,
                    revision: None,
                    replies: replies(std::slice::from_ref(&sheet)),
                };
                assert!(found.refresh(&query(), fresh, NOW + 75));
                assert!(request_for(&found, &query(), true).is_none());
            }
        }
    }

    #[test]
    fn a_complete_legacy_answer_cannot_downgrade_but_certifies_the_check() {
        let best = hit("Apple Music", worded(Duration::ZERO));
        let mut found = held(vec![best.clone()], NOW - HOUR, 5);
        found.revision = None;
        let lower = hit("Apple Music", lined());
        let answer = Background::Discovery {
            stale: false,
            revision: None,
            replies: replies(&[lower]),
        };
        assert!(found.refresh(&query(), answer, NOW));
        assert_eq!(found.hits, [best]);
        assert_eq!((found.checked, found.changed), (NOW, 5));

        // a held correction under a revision is not undone by a same-grade legacy replay
        let corrected = layered(Duration::from_millis(25));
        let mut found = held(vec![corrected.clone()], NOW - HOUR, 5);
        let answer = Background::Discovery {
            stale: false,
            revision: None,
            replies: replies(&[layered(Duration::ZERO)]),
        };
        assert!(found.refresh(&query(), answer, NOW));
        assert_eq!(found.hits, [corrected]);
        assert!(found.revision.is_none());
    }

    #[test]
    fn a_fresh_discovery_with_a_revision_is_adopted_for_a_backfill() {
        let best = layered(Duration::ZERO);
        let revision = publication(&query(), HANDLE, std::slice::from_ref(&best));
        let mut found = Found::default();
        let answer = Background::Discovery {
            stale: false,
            revision: Some(revision.clone()),
            replies: replies(std::slice::from_ref(&best)),
        };
        assert!(found.refresh(&query(), answer, NOW));
        assert_eq!(found.hits, [best]);
        assert_eq!(found.revision, Some(revision));
        assert_eq!(found.checked, NOW);
        assert!(SOURCES.iter().all(|source| found.answered.contains(source)));
    }

    #[test]
    fn a_studio_fallback_cannot_become_the_live_download() {
        let live = LyricsQuery {
            title: "title (Live)".into(),
            ..query()
        };
        let studio = layered(Duration::ZERO);
        assert!(lyrics::matched(&live, &studio));
        let answers = replies(std::slice::from_ref(&studio));
        let published = publication(&live, HANDLE, std::slice::from_ref(&studio));
        for response in [
            Background::Fresh(published),
            Background::Discovery {
                stale: true,
                revision: None,
                replies: answers.clone(),
            },
            Background::Discovery {
                stale: false,
                revision: None,
                replies: answers[..1].to_vec(),
            },
            Background::Discovery {
                stale: false,
                revision: None,
                replies: answers,
            },
        ] {
            let mut held = Found::default();
            held.refresh(&live, response, NOW);
            assert!(held.hits.is_empty());
        }
        let mut labelled = studio;
        labelled.title.clone_from(&live.title);
        let published = publication(&live, HANDLE, std::slice::from_ref(&labelled));
        let mut held = Found::default();
        assert!(held.refresh(&live, Background::Fresh(published), NOW));
        assert_eq!(held.hits, [labelled]);
    }

    #[test]
    fn another_take_changes_nothing() {
        let other = LyricsQuery {
            duration: Duration::from_secs(264),
            ..query()
        };
        let best = layered(Duration::ZERO);
        let mut found = held(vec![best.clone()], NOW - HOUR, 5);
        let theirs = publication(&other, RENEWED, &[layered(Duration::from_millis(25))]);
        assert!(!found.refresh(&query(), Background::Fresh(theirs.clone()), NOW));
        // a 404 for a handle of another take says nothing about the one held
        assert!(!found.refresh(&other, Background::Gone, NOW));
        assert_eq!(found.hits, std::slice::from_ref(&best));
        assert_eq!((found.checked, found.changed), (NOW - HOUR, 5));

        // discovery drops sheets of another song and a revision for another take
        let mut empty = Found::default();
        let stranger = LyricsHit {
            title: "another song".to_owned(),
            ..hit("Kugou", lined())
        };
        let answer = Background::Discovery {
            stale: true,
            revision: Some(theirs),
            replies: replies(&[stranger]),
        };
        assert!(!empty.refresh(&query(), answer, NOW));
        assert!(empty.hits.is_empty() && empty.revision.is_none());
    }
}
