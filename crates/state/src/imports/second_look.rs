//! A second look at the entries the matcher could not decide from the list alone. Reading a list
//! costs only its own pages, so nothing is asked about a song before the matcher has tried it.
//! Only an entry it left undecided, for a reason more evidence can lift, is described more fully:
//! first by the source's own details of the song, such as its ISRC and guests, then by the
//! enrichment catalogs in their order, each step followed by one more match of that entry. An
//! entry gets at most one details request and one pass through the catalogs per matcher
//! version. A source or catalog that cannot be reached or is refusing for now ends the look, and
//! the entry waits with the job for the next try.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use logic::matching::{Import, Lookup, Outcome, Verdict};
use music::import::enrich::{EnrichError, Enriched, Enricher};
use music::import::{Details, RetrieveError, Source, SourceKey, SourceRecording};

/// How far a second look got.
#[derive(Debug, PartialEq)]
pub(super) enum Looked {
    /// It ran to its end. `described` is the source's fuller description when its details
    /// added any, boxed since a recording is large, and `verdict` the one to keep.
    Done {
        described: Option<Box<SourceRecording>>,
        verdict: Verdict,
    },
    /// A source or a catalog could not be reached, or is refusing for now. The entry is left
    /// pending, as are the others still waiting for a look, until the job tries again.
    Cut(Lookup),
    /// The listener stopped the job.
    Stopped,
}

/// The recordings a second look under this matcher already reached, by their keys: those an
/// earlier run reached, and those this run reached, with what each look found. A recording
/// reached once is never asked about again, so a song a list holds twice costs one look. A
/// recording the source names by id is known by that id alone, since two songs can share an
/// ISRC or a title, artist and length; only one with no id falls back on those.
pub(super) struct Reached {
    /// The keys of the recordings an earlier run reached.
    keys: HashSet<SourceKey>,
    /// What this run's looks found, by each key of the recording looked at.
    found: HashMap<SourceKey, Vec<Arc<Found>>>,
}

/// What one finished look found, with the recording it looked at.
#[derive(Debug)]
pub(super) struct Found {
    source: SourceRecording,
    pub verdict: Verdict,
    pub described: Option<Box<SourceRecording>>,
}

impl Reached {
    /// The recordings reached before this run, whose keys `keys` holds.
    pub fn new(keys: HashSet<SourceKey>) -> Self {
        Self {
            keys,
            found: HashMap::new(),
        }
    }

    /// Whether a look already reached `source`: one with its id, or for a recording with no id,
    /// one with no id sharing a key with it.
    pub fn contains(&self, source: &SourceRecording) -> bool {
        source.keys().iter().any(|key| {
            let earlier = match key {
                SourceKey::Id { .. } => true,
                // an earlier run's key says nothing of the id it came with
                SourceKey::Isrc(_) | SourceKey::Text { .. } => source.id.is_none(),
            } && self.keys.contains(key);
            earlier
                || self
                    .found
                    .get(key)
                    .is_some_and(|found| found.iter().any(|found| found.source.id == source.id))
        })
    }

    /// What this run's look at the very same recording found, at whatever place in the list.
    /// Only a recording the source describes alike in every field takes another's result,
    /// since a shared key alone can join two recordings the matcher would tell apart.
    pub fn found(&self, source: &SourceRecording) -> Option<Arc<Found>> {
        source
            .keys()
            .iter()
            .filter_map(|key| self.found.get(key))
            .flatten()
            .find(|found| same(&found.source, source))
            .cloned()
    }

    /// Keeps what a finished look at `source` found, so another copy of it is not looked at
    /// again.
    pub fn insert(
        &mut self,
        source: &SourceRecording,
        verdict: &Verdict,
        described: &Option<Box<SourceRecording>>,
    ) {
        let found = Arc::new(Found {
            source: source.clone(),
            verdict: verdict.clone(),
            described: described.clone(),
        });
        for key in source.keys() {
            self.found.entry(key).or_default().push(found.clone());
        }
    }
}

/// Whether `source`, which the matcher's first pass took to `outcome`, gets a second look:
/// it was searched for rather than played from its source, the outcome is one more evidence
/// could still make confident, and there is somewhere to ask for that evidence.
pub(super) fn wanted(
    source: &SourceRecording,
    outcome: &Outcome,
    details: bool,
    enrichers: bool,
) -> bool {
    source.native.is_none() && outcome.wants_evidence() && (details || enrichers)
}

/// The route to `source`'s fuller description, from the source that issued its id.
pub(super) fn details_of<'a>(
    sources: &'a [Arc<dyn Source>],
    source: &SourceRecording,
) -> Option<&'a dyn Details> {
    let kind = source.id.as_ref()?.kind;
    sources
        .iter()
        .find(|reader| reader.kind() == kind)?
        .details()
}

/// Looks at `source` once more, which the first pass took to `first`. `stop` is checked before
/// every request and after every answer, and handed to the source's details and every catalog
/// so they check it before each request and retry of their own, so a stopped job waits for no
/// more than the request under way. The matcher's searches check it through the catalog the
/// import was made with.
pub(super) async fn look(
    import: &Import<'_>,
    source: SourceRecording,
    first: Verdict,
    details: Option<&dyn Details>,
    enrichers: &[Arc<dyn Enricher>],
    stop: &AtomicBool,
) -> Looked {
    let stopped = || stop.load(Ordering::Relaxed);
    let mut verdict = first;
    let mut source = source;
    let mut described = None;
    if let Some(details) = details {
        if stopped() {
            return Looked::Stopped;
        }
        let mut fuller = source.clone();
        let answer = details.detail(&mut fuller, stop).await;
        if stopped() {
            return Looked::Stopped;
        }
        match answer {
            Ok(true) => {
                let again = import.again(&fuller, &Enriched::new(&fuller)).await;
                if stopped() {
                    return Looked::Stopped;
                }
                if let Err(why) = keep(&mut verdict, again.verdict) {
                    return Looked::Cut(why);
                }
                source = fuller.clone();
                described = Some(Box::new(fuller));
            }
            Ok(false) => {}
            Err(error) => match passing(error) {
                Some(why) => return Looked::Cut(why),
                None => log::info!("imports: no details for a song: {error}"),
            },
        }
        if settled(&verdict) {
            return Looked::Done { described, verdict };
        }
    }
    let names = match &verdict {
        Verdict::Decided(outcome) => outcome.wants_names(),
        Verdict::Deferred(_) => true,
    };
    let mut enriched = Enriched::new(&source);
    let mut learned = false;
    for enricher in enrichers {
        if stopped() {
            return Looked::Stopped;
        }
        let answer = enricher.enrich(&source, names, stop).await;
        if stopped() {
            return Looked::Stopped;
        }
        match answer {
            Ok(enrichment) => {
                enriched.fold(&enrichment);
                learned = true;
            }
            Err(EnrichError::NotFound) => {}
            Err(EnrichError::Offline) => return Looked::Cut(Lookup::Offline),
            Err(EnrichError::RateLimited { retry_after }) => {
                return Looked::Cut(Lookup::Throttled { retry_after });
            }
            Err(error) => log::info!(
                "imports: {} could not be asked about a song: {error}",
                enricher.catalog().key()
            ),
        }
    }
    if learned {
        let again = import.again(&source, &enriched).await;
        if stopped() {
            return Looked::Stopped;
        }
        if let Err(why) = keep(&mut verdict, again.verdict) {
            return Looked::Cut(why);
        }
    }
    Looked::Done { described, verdict }
}

/// Takes `again` in place of `verdict` when it is better: confident, or anything at all where
/// the earlier verdict found nothing. A worse second verdict, such as a no-match where the first
/// proposed the right song, leaves the first standing. A deferred match, whose lookup failed,
/// comes back as that failure.
fn keep(verdict: &mut Verdict, again: Verdict) -> Result<(), Lookup> {
    let found = match &again {
        Verdict::Decided(found) => found,
        Verdict::Deferred(why) => return Err(*why),
    };
    let nothing =
        matches!(verdict, Verdict::Decided(held) if matches!(**held, Outcome::NoMatch { .. }));
    if matches!(**found, Outcome::Confident { .. }) || nothing {
        *verdict = again;
    }
    Ok(())
}

/// Whether two rows describe the same recording in every field but their place in the list.
fn same(one: &SourceRecording, other: &SourceRecording) -> bool {
    let mut moved = other.clone();
    moved.position = one.position;
    *one == moved
}

/// Whether `verdict` is as far as more evidence can take it.
fn settled(verdict: &Verdict) -> bool {
    match verdict {
        Verdict::Decided(outcome) => !outcome.wants_evidence(),
        Verdict::Deferred(_) => false,
    }
}

/// The failure a source's refusal of a song's details stands for when it passes, so the look
/// ends and is tried again later; `None` for one that asking again would not change.
fn passing(error: RetrieveError) -> Option<Lookup> {
    match error {
        RetrieveError::Offline => Some(Lookup::Offline),
        RetrieveError::RateLimited { retry_after } => Some(Lookup::Throttled { retry_after }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use logic::matching::{Candidate, Catalog, Doubt, Memory, Policy};
    use music::import::enrich::{Catalog as Named, Enrichment, Found, How};
    use music::import::{Credit, RecordingId, SourceKind};
    use music::{Album, ItemId, Track, TrackId};

    use super::*;

    fn proposal(doubts: Vec<Doubt>) -> Outcome {
        Outcome::Ambiguous {
            best: Candidate::song(Track::default()),
            others: Vec::new(),
            doubts,
        }
    }

    fn nothing() -> Outcome {
        Outcome::NoMatch {
            nearest: Vec::new(),
        }
    }

    fn decided(outcome: Outcome) -> Verdict {
        Verdict::Decided(Box::new(outcome))
    }

    /// A playable catalog that knows no song, so every match again finds nothing, and counts
    /// the searches it was asked for.
    #[derive(Default)]
    struct Empty {
        searched: Mutex<u32>,
    }

    impl Empty {
        fn searched(&self) -> Result<(), Lookup> {
            *self.searched.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[async_trait]
    impl Catalog for Empty {
        fn has_soundcloud(&self) -> bool {
            false
        }
        async fn songs(&self, _: &str) -> Result<Vec<Candidate>, Lookup> {
            self.searched().map(|_| Vec::new())
        }
        async fn videos(&self, _: &str) -> Result<Vec<Candidate>, Lookup> {
            self.searched().map(|_| Vec::new())
        }
        async fn albums(&self, _: &str) -> Result<Vec<Album>, Lookup> {
            self.searched().map(|_| Vec::new())
        }
        async fn album_tracks(&self, _: &ItemId) -> Result<Vec<Candidate>, Lookup> {
            self.searched().map(|_| Vec::new())
        }
        async fn soundcloud(&self, _: &str) -> Result<Vec<Candidate>, Lookup> {
            self.searched().map(|_| Vec::new())
        }
        async fn tracks(&self, _: &[TrackId]) -> Result<Vec<Track>, Lookup> {
            self.searched().map(|_| Vec::new())
        }
    }

    /// A source's details that answer `answer`, and press Stop through the flag they are handed
    /// while they do when `stops`.
    struct Described {
        answer: Result<bool, RetrieveError>,
        stops: bool,
        asked: Mutex<u32>,
    }

    #[async_trait]
    impl Details for Described {
        async fn detail(
            &self,
            recording: &mut SourceRecording,
            stop: &AtomicBool,
        ) -> Result<bool, RetrieveError> {
            *self.asked.lock().unwrap() += 1;
            if self.stops {
                stop.store(true, Ordering::Relaxed);
            }
            if self.answer == Ok(true) {
                recording.duration = Some(Duration::from_secs(200));
            }
            self.answer
        }
    }

    fn described(answer: Result<bool, RetrieveError>) -> Described {
        Described {
            answer,
            stops: false,
            asked: Mutex::new(0),
        }
    }

    /// A catalog of enrichment that answers `answer` and counts what it was asked, and presses
    /// Stop through the flag it is handed while it answers when `stops`.
    struct Enriching {
        answer: Result<Enrichment, EnrichError>,
        stops: bool,
        asked: Mutex<Vec<bool>>,
    }

    #[async_trait]
    impl Enricher for Enriching {
        fn catalog(&self) -> Named {
            Named::Deezer
        }
        async fn enrich(
            &self,
            _: &SourceRecording,
            names: bool,
            stop: &AtomicBool,
        ) -> Result<Enrichment, EnrichError> {
            self.asked.lock().unwrap().push(names);
            if self.stops {
                stop.store(true, Ordering::Relaxed);
            }
            self.answer.clone()
        }
    }

    fn enriching(answer: Result<Enrichment, EnrichError>) -> Arc<Enriching> {
        Arc::new(Enriching {
            answer,
            stops: false,
            asked: Mutex::new(Vec::new()),
        })
    }

    fn length(seconds: u64) -> Enrichment {
        Enrichment {
            catalog: Named::Deezer,
            recording: Some(Found {
                how: How::Isrc,
                id: "1".to_owned(),
                duration: Some(Duration::from_secs(seconds)),
                isrc: None,
                album: None,
                year: None,
            }),
            artist: None,
        }
    }

    fn song() -> SourceRecording {
        let mut source = SourceRecording::new(0, "Song");
        source.id = Some(RecordingId::new(SourceKind::Deezer, "1"));
        source.artists = vec![Credit::primary("Artist")];
        source
    }

    fn run(
        first: Outcome,
        details: Option<&dyn Details>,
        enrichers: &[Arc<dyn Enricher>],
        stop: &AtomicBool,
    ) -> Looked {
        run_on(&Empty::default(), first, details, enrichers, stop)
    }

    fn run_on(
        catalog: &Empty,
        first: Outcome,
        details: Option<&dyn Details>,
        enrichers: &[Arc<dyn Enricher>],
        stop: &AtomicBool,
    ) -> Looked {
        let import = Import::new(catalog, Memory::default(), Policy::default());
        futures::executor::block_on(look(
            &import,
            song(),
            decided(first),
            details,
            enrichers,
            stop,
        ))
    }

    #[test]
    fn only_a_searched_entry_more_evidence_could_decide_gets_a_second_look() {
        let source = SourceRecording::new(0, "Song");
        let unsure = proposal(vec![Doubt::UnknownLength]);
        assert!(wanted(&source, &unsure, true, false));
        assert!(wanted(&source, &unsure, false, true));
        // nowhere to ask
        assert!(!wanted(&source, &unsure, false, false));
        // a version or a song another entry took is not a matter of evidence
        assert!(!wanted(
            &source,
            &proposal(vec![Doubt::SameSongTaken]),
            true,
            true
        ));
        let sure = Outcome::Confident {
            pick: Candidate::song(Track::default()),
        };
        assert!(!wanted(&source, &sure, true, true));
        // a song its own service plays is never searched for
        let mut native = source.clone();
        native.native = Some(TrackId::Provider("video".to_owned()));
        assert!(!wanted(&native, &nothing(), true, true));
        assert!(wanted(&source, &nothing(), true, true));
    }

    #[test]
    fn a_second_verdict_replaces_the_first_only_when_it_is_better() {
        let sure = decided(Outcome::Confident {
            pick: Candidate::song(Track::default()),
        });
        // a no-match never replaces a proposal of the right song
        let first = decided(proposal(vec![Doubt::NearTitle]));
        let mut verdict = first.clone();
        assert_eq!(keep(&mut verdict, decided(nothing())), Ok(()));
        assert_eq!(verdict, first);
        // nor does another proposal
        let other = decided(proposal(vec![Doubt::UnknownLength]));
        assert_eq!(keep(&mut verdict, other.clone()), Ok(()));
        assert_eq!(verdict, first);
        // a confident one does
        assert_eq!(keep(&mut verdict, sure.clone()), Ok(()));
        assert_eq!(verdict, sure);
        assert!(settled(&verdict));
        // after a no-match, any decided verdict is better
        let mut verdict = decided(nothing());
        assert_eq!(keep(&mut verdict, other.clone()), Ok(()));
        assert_eq!(verdict, other);
        // a failed match comes back as its failure and leaves the verdict standing
        assert_eq!(
            keep(&mut verdict, Verdict::Deferred(Lookup::Offline)),
            Err(Lookup::Offline)
        );
        assert_eq!(verdict, other);
    }

    #[test]
    fn a_worse_match_after_the_catalogs_keeps_the_first_proposal() {
        let first = proposal(vec![Doubt::UnknownLength]);
        let catalog = enriching(Ok(length(200)));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![catalog.clone()];
        let looked = run(first.clone(), None, &enrichers, &AtomicBool::new(false));
        assert_eq!(
            looked,
            Looked::Done {
                described: None,
                verdict: decided(first),
            }
        );
        // the artists did not hold it back, so no other names are asked for
        assert_eq!(*catalog.asked.lock().unwrap(), [false]);
    }

    #[test]
    fn an_offline_source_or_a_refusing_catalog_ends_the_look() {
        let first = proposal(vec![Doubt::UnknownLength]);
        let catalog = enriching(Ok(length(200)));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![catalog.clone()];
        let offline = described(Err(RetrieveError::Offline));
        let looked = run(
            first.clone(),
            Some(&offline),
            &enrichers,
            &AtomicBool::new(false),
        );
        assert_eq!(looked, Looked::Cut(Lookup::Offline));
        assert!(catalog.asked.lock().unwrap().is_empty());

        let busy = Some(Duration::from_secs(60));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![
            enriching(Err(EnrichError::RateLimited { retry_after: busy })),
            catalog.clone(),
        ];
        let looked = run(first.clone(), None, &enrichers, &AtomicBool::new(false));
        assert_eq!(looked, Looked::Cut(Lookup::Throttled { retry_after: busy }));
        assert!(catalog.asked.lock().unwrap().is_empty());

        // a refusal that asking again would not change is passed over
        let gone = described(Err(RetrieveError::NotFound));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![enriching(Err(EnrichError::Changed))];
        let looked = run(
            first.clone(),
            Some(&gone),
            &enrichers,
            &AtomicBool::new(false),
        );
        assert_eq!(
            looked,
            Looked::Done {
                described: None,
                verdict: decided(first),
            }
        );
    }

    #[test]
    fn stop_is_heard_between_requests() {
        let first = proposal(vec![Doubt::UnknownLength]);
        let catalog = enriching(Ok(length(200)));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![catalog.clone()];
        let details = described(Ok(false));
        let looked = run(
            first.clone(),
            Some(&details),
            &enrichers,
            &AtomicBool::new(true),
        );
        assert_eq!(looked, Looked::Stopped);
        assert_eq!(*details.asked.lock().unwrap(), 0);

        // Stop pressed while the details were asked for asks no catalog after them
        let stop = AtomicBool::new(false);
        let details = Described {
            stops: true,
            ..described(Ok(false))
        };
        let looked = run(first, Some(&details), &enrichers, &stop);
        assert_eq!(looked, Looked::Stopped);
        assert_eq!(*details.asked.lock().unwrap(), 1);
        assert!(catalog.asked.lock().unwrap().is_empty());
    }

    #[test]
    fn no_request_follows_a_stop_pressed_during_the_second_look() {
        let first = proposal(vec![Doubt::UnknownLength]);
        // details that added something are not matched again once Stop was pressed meanwhile
        let searches = Empty::default();
        let catalog = enriching(Ok(length(200)));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![catalog.clone()];
        let details = Described {
            stops: true,
            ..described(Ok(true))
        };
        let stop = AtomicBool::new(false);
        let looked = run_on(&searches, first.clone(), Some(&details), &enrichers, &stop);
        assert_eq!(looked, Looked::Stopped);
        assert_eq!(*searches.searched.lock().unwrap(), 0);
        assert!(catalog.asked.lock().unwrap().is_empty());

        // a catalog answering as Stop is pressed is followed by no other catalog nor search
        let searches = Empty::default();
        let stopping = Arc::new(Enriching {
            stops: true,
            ..Arc::into_inner(enriching(Ok(length(200)))).unwrap()
        });
        let after = enriching(Ok(length(200)));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![stopping.clone(), after.clone()];
        let stop = AtomicBool::new(false);
        let looked = run_on(&searches, first.clone(), None, &enrichers, &stop);
        assert_eq!(looked, Looked::Stopped);
        assert_eq!(stopping.asked.lock().unwrap().len(), 1);
        assert!(after.asked.lock().unwrap().is_empty());
        assert_eq!(*searches.searched.lock().unwrap(), 0);

        // without a stop the same look does search again, so the counts above are not vacuous
        let searches = Empty::default();
        let enrichers: Vec<Arc<dyn Enricher>> = vec![enriching(Ok(length(200)))];
        let looked = run_on(&searches, first, None, &enrichers, &AtomicBool::new(false));
        assert!(matches!(looked, Looked::Done { .. }), "{looked:?}");
        assert!(*searches.searched.lock().unwrap() > 0);
    }

    #[test]
    fn a_song_listed_twice_is_looked_at_once_and_its_copy_takes_the_result() {
        let mut reached = Reached::new(HashSet::new());
        let first = song();
        let mut copy = song();
        copy.position = 7;
        assert!(!reached.contains(&copy));
        // the first copy's look asks the details once and finds a proposal
        let details = described(Ok(true));
        let looked = run(
            proposal(vec![Doubt::UnknownLength]),
            Some(&details),
            &[],
            &AtomicBool::new(false),
        );
        let Looked::Done { described, verdict } = looked else {
            panic!("expected a finished look, got {looked:?}");
        };
        reached.insert(&first, &verdict, &described);
        assert_eq!(*details.asked.lock().unwrap(), 1);
        // the second copy is known as reached, and takes that result rather than asking again
        assert!(reached.contains(&copy));
        let found = reached
            .found(&copy)
            .expect("the copy takes the first look's result");
        assert_eq!(found.verdict, verdict);
        assert_eq!(found.described, described);
        // a row sharing only a key, described otherwise, is not looked at again but takes
        // nothing
        let mut other = song();
        other.album = Some("Another Album".to_owned());
        assert!(reached.contains(&other));
        assert!(reached.found(&other).is_none());
        // a different recording is neither
        let mut different = song();
        different.id = Some(RecordingId::new(SourceKind::Deezer, "2"));
        different.title = "Other".to_owned();
        assert!(!reached.contains(&different));
        // a recording an earlier run reached is known from its keys alone
        let earlier = Reached::new(song().keys().into_iter().collect());
        assert!(earlier.contains(&copy));
        assert!(earlier.found(&copy).is_none());
    }

    #[test]
    fn two_recordings_sharing_only_a_text_key_each_get_their_own_look() {
        let verdict = Verdict::Decided(Box::new(proposal(vec![Doubt::UnknownLength])));
        // two different songs of the source, alike in title, artist, length and flag
        let first = song();
        let mut second = song();
        second.id = Some(RecordingId::new(SourceKind::Deezer, "2"));
        second.position = 3;
        assert!(first.keys().iter().any(|key| second.keys().contains(key)));
        let mut reached = Reached::new(HashSet::new());
        reached.insert(&first, &verdict, &None);
        assert!(!reached.contains(&second));
        assert!(reached.found(&second).is_none());
        // nor does an earlier run's look at the first hold the second back
        let earlier = Reached::new(first.keys().into_iter().collect());
        assert!(!earlier.contains(&second));
        // once the second has had its own look, its copy takes that result
        reached.insert(&second, &verdict, &None);
        let mut copy = second.clone();
        copy.position = 9;
        assert!(reached.contains(&copy));
        assert!(reached.found(&copy).is_some());
        // a row naming no id falls back on the text key, and is held back only by another such
        // row, never by a song whose id it cannot share
        let mut unnamed = song();
        unnamed.id = None;
        assert!(!reached.contains(&unnamed));
        reached.insert(&unnamed, &verdict, &None);
        let mut again = unnamed.clone();
        again.position = 11;
        assert!(reached.contains(&again));
        assert!(reached.found(&again).is_some());
        assert!(earlier.contains(&unnamed));
    }

    #[test]
    fn a_no_match_asks_for_the_artist_s_other_names_and_keeps_the_description() {
        let catalog = enriching(Err(EnrichError::NotFound));
        let enrichers: Vec<Arc<dyn Enricher>> = vec![catalog.clone()];
        let details = described(Ok(true));
        let looked = run(
            nothing(),
            Some(&details),
            &enrichers,
            &AtomicBool::new(false),
        );
        let Looked::Done {
            described: Some(fuller),
            verdict,
        } = looked
        else {
            panic!("expected a finished look with a description, got {looked:?}");
        };
        assert_eq!(fuller.duration, Some(Duration::from_secs(200)));
        assert_eq!(verdict, decided(nothing()));
        assert_eq!(*catalog.asked.lock().unwrap(), [true]);
    }
}
