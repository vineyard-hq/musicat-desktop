//! The search ladder: progressively broader catalog lookups for one recording, each query asked
//! once per import, within a request budget, stopping at the first confident result.
//!
//! Several recordings are matched at once without changing what is decided. Each recording is
//! climbed twice. The first climb, the look, runs alongside the next few recordings' and only
//! gathers answers: it treats every query an earlier recording has not yet settled as its own,
//! so it never asks more than the decision will. The second climb, the decision, runs in source
//! order over those answers, asking the catalog only for what the look did not reach, and is
//! exactly the one-at-a-time ladder: the same outcome and the same requests counted against the
//! same budget, so the "same song twice" rule and the per-recording budget hold as they would
//! one recording at a time.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::channel::mpsc;
use futures::future::{self, BoxFuture, FutureExt as _, Shared};
use futures::{Stream, StreamExt as _, stream};
use music::import::enrich::Enriched;
use music::import::{Availability, SourceKey, SourceKind, SourceRecording};
use music::{SOUNDCLOUD, Track, TrackId};
use tokio::sync::Semaphore;

use super::catalog::{Answer, Candidate, Catalog, Lookup, Request, RequestKey, Upload};
use super::decide::{Outcome, judge};
use super::form::Form;
use super::memory::{Memory, Taken};
use super::policy::Policy;
use super::script;

/// One catalog answer, shared by every climb that asks for it, whether it has arrived or not.
type Asked<'a> = Shared<BoxFuture<'a, Result<Answer, Lookup>>>;

/// One import's matching: the catalog, the listener's earlier decisions, the answers every
/// query got so far and the songs already taken. Recordings are decided in list order, so the
/// "same song twice" rule sees the earlier ones, while [`Import::matches`] looks several up at
/// once.
pub struct Import<'a> {
    catalog: &'a dyn Catalog,
    memory: Memory,
    policy: Policy,
    /// Every answer of this import, asked or arrived, by endpoint and folded query, so a query
    /// goes to the catalog once. A failure stays for the rest of the import: a recording it
    /// deferred is matched again by the next import of the same list, which starts afresh.
    answers: Mutex<HashMap<RequestKey, Asked<'a>>>,
    /// What the recordings decided so far have settled.
    settled: Mutex<Settled>,
}

/// What the decisions so far leave for the next one: the queries they asked, whose answers come
/// free to every later recording, and the songs they took.
#[derive(Default)]
struct Settled {
    asked: HashSet<RequestKey>,
    taken: Taken,
}

/// Which climb of a recording is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// Gathers answers ahead of the decision, alongside other recordings, and decides nothing.
    Look,
    /// Decides, in source order, and settles what it asked and took.
    Decide,
}

/// One climb's own record: the queries it asked and the requests counted against its budget.
struct Climb {
    pass: Pass,
    budget: u32,
    asked: HashSet<RequestKey>,
    requests: Vec<Request>,
}

/// The result of matching one recording, with the requests it cost.
#[derive(Clone, Debug, PartialEq)]
pub struct Matched {
    pub verdict: Verdict,
    /// The catalog requests made for this recording, in order. Answers the import already had
    /// are not listed.
    pub requests: Vec<Request>,
}

/// Whether a recording was decided.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Boxed, since an outcome holds whole tracks and a deferral nothing.
    Decided(Box<Outcome>),
    /// A lookup failed before a confident result, so the recording is to be matched again
    /// later. Never a no-match.
    Deferred(Lookup),
}

/// A rung of the ladder, in the order they are tried. YouTube Music cannot be searched by ISRC,
/// so there is no identifier rung; enrichment adds the main artist's other names to
/// [`Tier::Romanised`] instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    /// The title and main artist as the source wrote them.
    Original,
    /// The core title with its versions, without credits and promotion.
    Core,
    /// The core title with the album.
    WithAlbum,
    /// The core title with every artist.
    Featured,
    /// The title and artist romanised, when either is not in the Latin script, and the title
    /// with each other name a catalog knows the main artist by.
    Romanised,
    /// An album search, then the track lists of its first hits.
    AlbumLookup,
    /// Videos, official and otherwise.
    Videos,
    /// SoundCloud.
    SoundCloud,
}

impl Matched {
    /// The outcome, unless the recording was deferred.
    pub fn outcome(&self) -> Option<&Outcome> {
        match &self.verdict {
            Verdict::Decided(outcome) => Some(outcome),
            Verdict::Deferred(_) => None,
        }
    }
}

impl Tier {
    const ALL: [Self; 8] = [
        Self::Original,
        Self::Core,
        Self::WithAlbum,
        Self::Featured,
        Self::Romanised,
        Self::AlbumLookup,
        Self::Videos,
        Self::SoundCloud,
    ];
}

impl<'a> Import<'a> {
    /// An import over `catalog`. Call [`Memory::check_playable`] on `memory` first, so a
    /// confirmed pick that no longer plays is searched for again.
    pub fn new(catalog: &'a dyn Catalog, memory: Memory, policy: Policy) -> Self {
        Self {
            catalog,
            memory,
            policy,
            answers: Mutex::default(),
            settled: Mutex::default(),
        }
    }

    /// Matches `sources` in their order, looking up to `in_flight` of them up at once, and
    /// yields each with its result in that same order. What is decided, and the requests each
    /// is charged, are the same as [`Import::recording`] one at a time would give.
    ///
    /// The looks run beside the decisions rather than in step with them, so a decision waiting
    /// on a request of its own never holds up the lookups ahead of it. The decisions still take
    /// the recordings one at a time, in order. The looks run only while the stream is polled,
    /// so a caller that awaits other requests between two results uses [`Import::ahead`].
    pub fn matches<'s>(
        &'s self,
        sources: impl IntoIterator<Item = SourceRecording> + 's,
        in_flight: usize,
    ) -> impl Stream<Item = (SourceRecording, Matched)> + 's {
        let (looks, decisions) = self.ahead(sources, in_flight);
        stream::select(looks.map(|()| None).into_stream(), decisions.map(Some))
            .filter_map(future::ready)
    }

    /// The two halves of [`Import::matches`]: the looks, as a future that ends once every
    /// recording was looked up, and the decisions, yielded in source order. A decision starts
    /// only when the stream is polled for it, so a caller may await anything between two of
    /// them, a second look included, as long as it keeps polling the looks all the while, for
    /// instance by joining them with its own work. A look under way holds one of its host's
    /// request slots; left unpolled it would hold it for good, and a request the caller made
    /// meanwhile could wait on it forever.
    ///
    /// A look starts at most `in_flight` recordings ahead of the decisions, and the looks never
    /// wait for the decisions to take what they found, so one that started is always polled
    /// to its end.
    pub fn ahead<'s>(
        &'s self,
        sources: impl IntoIterator<Item = SourceRecording> + 's,
        in_flight: usize,
    ) -> (
        impl Future<Output = ()> + 's,
        impl Stream<Item = (SourceRecording, Matched)> + 's,
    ) {
        let in_flight = in_flight.max(1);
        // a look may start while it is at most `in_flight` recordings past the decisions
        let room = Arc::new(Semaphore::new(in_flight + 1));
        let (looked, ready) = mpsc::unbounded::<SourceRecording>();
        let window = room.clone();
        let looks = stream::iter(sources)
            .map(move |source| {
                let window = window.clone();
                async move {
                    if let Ok(permit) = window.acquire().await {
                        permit.forget();
                    }
                    self.climb(&source, Form::source(&source), Pass::Look).await;
                    source
                }
            })
            .buffered(in_flight)
            .for_each(move |source| {
                // the decisions are dropped once nobody wants them, and the looks go on
                looked.unbounded_send(source).ok();
                future::ready(())
            });
        let decisions = ready.then(move |source| {
            room.add_permits(1);
            async move {
                let matched = self
                    .climb(&source, Form::source(&source), Pass::Decide)
                    .await;
                (source, matched)
            }
        });
        (looks, decisions)
    }

    /// Matches one recording, after every recording matched before it. A recording the source
    /// plays itself is decided without a search, as is one the listener confirmed before.
    pub async fn recording(&self, source: &SourceRecording) -> Matched {
        self.climb(source, Form::source(source), Pass::Decide).await
    }

    /// Matches once more a recording this import already matched without deciding it, now with
    /// what `enriched` adds: the gaps in its length, album and year filled, and its main
    /// artist's other names searched for and compared. The rules are the ones every recording
    /// is held to, an artist agreeing only by another name needs the proof a romanised one
    /// does, and an ISRC only a catalog gave counts for nothing. Answers it already has cost
    /// nothing again; new searches count against a budget of their own.
    pub async fn again(&self, source: &SourceRecording, enriched: &Enriched) -> Matched {
        self.climb(source, Form::enriched(source, enriched), Pass::Decide)
            .await
    }

    /// Climbs the ladder for `source` once. A look's result is thrown away: only the answers it
    /// gathered count.
    async fn climb(&self, source: &SourceRecording, form: Form, pass: Pass) -> Matched {
        let decide = pass == Pass::Decide;
        let mut climb = Climb {
            pass,
            budget: match self.catalog.has_soundcloud() {
                true => self.policy.budget_with_soundcloud,
                false => self.policy.budget,
            },
            asked: HashSet::new(),
            requests: Vec::new(),
        };
        let keys = source.keys();
        if let Some(id) = &source.native {
            let outcome = native(source, id);
            // a song the source plays is this recording's, so another recording landing on it
            // later is in doubt
            if decide
                && let Outcome::Confident { pick } = &outcome
                && let Some(id) = &pick.track.id
            {
                lock(&self.settled).taken.take(id.clone(), keys);
            }
            return Matched {
                verdict: Verdict::Decided(Box::new(outcome)),
                requests: climb.requests,
            };
        }
        if let Some(pick) = self.memory.confirmed(source).cloned() {
            if decide && let Some(id) = &pick.track.id {
                lock(&self.settled).taken.take(id.clone(), keys);
            }
            return Matched {
                verdict: Verdict::Decided(Box::new(Outcome::Confident { pick })),
                requests: climb.requests,
            };
        }
        let mut found: Vec<Candidate> = Vec::new();
        let mut outcome = Outcome::NoMatch {
            nearest: Vec::new(),
        };
        for tier in Tier::ALL {
            if !self.wanted(tier, &outcome) {
                continue;
            }
            let mut fresh = Vec::new();
            for request in queries(tier, source, &form) {
                match self.ask(request, &mut climb).await {
                    Ok(Some(Answer::Candidates(candidates))) => fresh.extend(candidates),
                    Ok(Some(Answer::Albums(albums))) => {
                        // the track lists of the first hits, each with its album's name
                        for album in albums.into_iter().take(self.policy.album_hits) {
                            let request = Request::AlbumTracks(album.id.clone());
                            match self.ask(request, &mut climb).await {
                                Ok(Some(Answer::Candidates(tracks))) => {
                                    fresh.extend(tracks.into_iter().map(|mut candidate| {
                                        if candidate.track.album.is_empty() {
                                            candidate.track.album = album.name.as_str().into();
                                        }
                                        candidate
                                    }));
                                }
                                Ok(_) => {}
                                Err(why) => return deferred(why, climb.requests),
                            }
                        }
                    }
                    Ok(Some(Answer::Tracks(_)) | None) => {}
                    Err(why) => return deferred(why, climb.requests),
                }
            }
            if !self.gather(&keys, &mut found, fresh) {
                continue;
            }
            outcome = {
                // a look sees only the songs recordings before it took so far, which can make
                // it confident too soon but never too late, so it stops no later than the
                // decision and asks nothing the decision would not
                let settled = lock(&self.settled);
                judge(&form, &found, &self.policy, &|id| {
                    settled.taken.by_other(id, &keys)
                })
            };
            if matches!(outcome, Outcome::Confident { .. }) {
                break;
            }
        }
        if decide
            && let Outcome::Confident { pick } = &outcome
            && let Some(id) = &pick.track.id
        {
            lock(&self.settled).taken.take(id.clone(), keys);
        }
        Matched {
            verdict: Verdict::Decided(Box::new(outcome)),
            requests: climb.requests,
        }
    }

    /// Whether `tier` can still help. A video is never confident, and SoundCloud only a fallback,
    /// so neither is asked once a song is proposed.
    fn wanted(&self, tier: Tier, outcome: &Outcome) -> bool {
        let song = matches!(
            outcome,
            Outcome::Ambiguous { best, .. } if best.upload == Upload::Song
        );
        match tier {
            Tier::Videos => self.policy.videos && !song,
            Tier::SoundCloud => self.catalog.has_soundcloud() && !song,
            _ => true,
        }
    }

    /// The answer to `request`: free when a recording decided before asked it, else counted
    /// against the climb's budget. `None` when this climb already asked it or the budget is
    /// spent. A look counts every query no earlier decision settled, so it never spends less
    /// of its budget than the decision will and never goes further.
    async fn ask(&self, request: Request, climb: &mut Climb) -> Result<Option<Answer>, Lookup> {
        let key = request.key();
        if !climb.asked.insert(key.clone()) {
            return Ok(None);
        }
        let settled = lock(&self.settled).asked.contains(&key);
        if settled {
            return self.answer(request, key).await.map(Some);
        }
        if climb.requests.len() >= climb.budget as usize {
            return Ok(None);
        }
        climb.requests.push(request.clone());
        let answer = self.answer(request, key.clone()).await?;
        if climb.pass == Pass::Decide {
            lock(&self.settled).asked.insert(key);
        }
        Ok(Some(answer))
    }

    /// The catalog's answer to `request`, sent once however many climbs ask for it.
    async fn answer(&self, request: Request, key: RequestKey) -> Result<Answer, Lookup> {
        let asked = lock(&self.answers)
            .entry(key)
            .or_insert_with(|| {
                let catalog = self.catalog;
                async move { request.send(catalog).await }.boxed().shared()
            })
            .clone();
        asked.await
    }

    /// Adds the candidates of `fresh` that play, are new and are not rejected to `found`, and
    /// fills the album of one already found when a later listing of the same song names it, as
    /// an album's track list does. Whether `found` changed.
    fn gather(
        &self,
        keys: &[SourceKey],
        found: &mut Vec<Candidate>,
        fresh: Vec<Candidate>,
    ) -> bool {
        let mut added = false;
        // a row that cannot be played is never proposed, so it must not hide one that can
        for candidate in fresh
            .into_iter()
            .filter(|candidate| candidate.track.playable)
        {
            let Some(id) = &candidate.track.id else {
                continue;
            };
            if self.memory.rejected_under(keys, id) {
                continue;
            }
            if let Some(seen) = found
                .iter_mut()
                .find(|seen| seen.track.id.as_ref() == Some(id))
            {
                if seen.track.album.is_empty() && !candidate.track.album.is_empty() {
                    seen.track.album = candidate.track.album.clone();
                    added = true;
                }
                continue;
            }
            found.push(candidate);
            added = true;
        }
        added
    }
}

/// Every search the ladder could make for `source`, in tier order and without repeats, whatever
/// the budget and however early a confident result would stop it. Album track lists are left
/// out, since which albums to open depends on the album search's answer. A benchmark records
/// the answers to all of these, so every policy is compared over the same inputs.
pub fn every_search(source: &SourceRecording) -> Vec<Request> {
    let form = Form::source(source);
    let mut seen = HashSet::new();
    Tier::ALL
        .into_iter()
        .flat_map(|tier| queries(tier, source, &form))
        .filter(|request| seen.insert(request.key()))
        .collect()
}

/// The requests of one tier for `source`, read as `form`.
fn queries(tier: Tier, source: &SourceRecording, form: &Form) -> Vec<Request> {
    let primary = form.primary.as_deref();
    let core = form.title.with_versions();
    let original = joined(&[Some(&source.title), primary]);
    let query = match tier {
        Tier::Original => Request::Songs(original),
        Tier::Core => Request::Songs(joined(&[Some(&core), primary])),
        Tier::WithAlbum => match &form.album_text {
            Some(album) => Request::Songs(joined(&[Some(&core), primary, Some(album)])),
            None => return Vec::new(),
        },
        Tier::Featured => {
            if form.guests.is_empty() {
                return Vec::new();
            }
            let mut parts = vec![Some(core.as_str()), primary];
            parts.extend(form.guests.iter().map(|(text, _)| Some(text.as_str())));
            Request::Songs(joined(&parts))
        }
        Tier::Romanised => {
            let foreign = script::non_latin(&core) || primary.is_some_and(script::non_latin);
            let romanised = foreign.then(|| {
                let artist = primary.map(script::latin);
                Request::Songs(joined(&[Some(&script::latin(&core)), artist.as_deref()]))
            });
            let aliases = form
                .aliases
                .iter()
                .map(|(alias, _)| Request::Songs(joined(&[Some(&core), Some(alias)])));
            return romanised.into_iter().chain(aliases).collect();
        }
        Tier::AlbumLookup => match &form.album_text {
            Some(album) => {
                let by = form.album_artist.as_deref().or(primary);
                Request::Albums(joined(&[Some(album), by]))
            }
            None => return Vec::new(),
        },
        Tier::Videos => Request::Videos(original),
        Tier::SoundCloud => Request::SoundCloud(original),
    };
    vec![query]
}

/// The non-empty parts joined by spaces.
fn joined(parts: &[Option<&str>]) -> String {
    parts
        .iter()
        .flatten()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Locks `mutex`, carrying on with what it holds if a panic poisoned it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A recording deferred by a failed lookup.
fn deferred(why: Lookup, requests: Vec<Request>) -> Matched {
    Matched {
        verdict: Verdict::Deferred(why),
        requests,
    }
}

/// The outcome for a recording the source plays itself: its own song, or no match when the
/// source says it is gone, kept in its place.
fn native(source: &SourceRecording, id: &TrackId) -> Outcome {
    if source.availability == Availability::Unavailable {
        return Outcome::NoMatch {
            nearest: Vec::new(),
        };
    }
    // a video the source names may be official or not; it is the listener's own pick either way
    let upload = match (id.service(), source.id.as_ref().map(|id| id.kind)) {
        (Some(SOUNDCLOUD), _) => Upload::SoundCloud,
        (_, Some(SourceKind::YouTube)) => Upload::FanVideo,
        _ => Upload::Song,
    };
    let track = Track {
        id: Some(id.clone()),
        name: source.title.clone(),
        playable: true,
        artists: source
            .artists
            .iter()
            .map(|credit| credit.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
            .into(),
        album: source.album.as_deref().unwrap_or_default().into(),
        duration: source.duration.unwrap_or_default(),
        explicit: source.explicit == music::import::Explicit::Yes,
        ..Track::default()
    };
    Outcome::Confident {
        pick: Candidate::new(track, upload),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use futures::executor::block_on;
    use music::import::{Credit, RecordingId};
    use music::{Album, ArtistRef, ItemId, text};

    use super::*;
    use crate::matching::{Doubt, Endpoint};

    /// A catalog that answers from a script and writes down every request.
    #[derive(Default)]
    struct Scripted {
        answers: HashMap<(Endpoint, String), Result<Vec<Candidate>, Lookup>>,
        /// What every songs query not in `answers` gets.
        songs: Vec<Candidate>,
        albums: Vec<Album>,
        playable: Vec<TrackId>,
        calls: Mutex<Vec<Request>>,
    }

    impl Scripted {
        fn answer(&self, request: Request) -> Result<Vec<Candidate>, Lookup> {
            let key = (request.endpoint(), text::key(&request.query()));
            self.calls.lock().unwrap().push(request.clone());
            match self.answers.get(&key) {
                Some(answer) => answer.clone(),
                None if request.endpoint() == Endpoint::Songs => Ok(self.songs.clone()),
                None => Ok(Vec::new()),
            }
        }

        fn with(mut self, request: Request, answer: Result<Vec<Candidate>, Lookup>) -> Self {
            let key = (request.endpoint(), text::key(&request.query()));
            self.answers.insert(key, answer);
            self
        }

        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl Catalog for Scripted {
        fn has_soundcloud(&self) -> bool {
            false
        }

        async fn songs(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
            self.answer(Request::Songs(query.to_owned()))
        }

        async fn videos(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
            self.answer(Request::Videos(query.to_owned()))
        }

        async fn albums(&self, query: &str) -> Result<Vec<Album>, Lookup> {
            self.calls
                .lock()
                .unwrap()
                .push(Request::Albums(query.to_owned()));
            Ok(self.albums.clone())
        }

        async fn album_tracks(&self, album: &ItemId) -> Result<Vec<Candidate>, Lookup> {
            self.answer(Request::AlbumTracks(album.clone()))
        }

        async fn soundcloud(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
            self.answer(Request::SoundCloud(query.to_owned()))
        }

        async fn tracks(&self, ids: &[TrackId]) -> Result<Vec<Track>, Lookup> {
            self.calls
                .lock()
                .unwrap()
                .push(Request::Tracks(ids.to_vec()));
            Ok(ids
                .iter()
                .map(|id| Track {
                    id: Some(id.clone()),
                    playable: self.playable.contains(id),
                    ..Track::default()
                })
                .collect())
        }
    }

    fn recording(title: &str, id: &str) -> SourceRecording {
        let mut source = SourceRecording::new(0, title);
        source.id = Some(RecordingId::new(SourceKind::Spotify, id));
        source.artists = vec![Credit::primary("Artist")];
        source.duration = Some(Duration::from_secs(200));
        source
    }

    fn song(id: &str, title: &str) -> Candidate {
        Candidate::song(Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: title.to_owned(),
            playable: true,
            artists: "Artist".into(),
            artist_refs: vec![ArtistRef {
                name: "Artist".to_owned(),
                ..ArtistRef::default()
            }]
            .into(),
            duration: Duration::from_secs(200),
            ..Track::default()
        })
    }

    fn picked(matched: &Matched) -> Option<&str> {
        match matched.outcome() {
            Some(Outcome::Confident { pick }) => pick.track.id.as_ref().and_then(TrackId::provider),
            _ => None,
        }
    }

    fn import(catalog: &Scripted, memory: Memory) -> Import<'_> {
        Import::new(catalog, memory, Policy::default())
    }

    #[test]
    fn the_ladder_stops_at_the_first_confident_result() {
        let catalog = Scripted {
            songs: vec![song("a", "Song")],
            ..Scripted::default()
        };
        let mut source = recording("Song", "s1");
        source.album = Some("Album".to_owned());
        let matched = block_on(import(&catalog, Memory::default()).recording(&source));
        assert_eq!(picked(&matched), Some("a"));
        assert_eq!(matched.requests, [Request::Songs("Song Artist".to_owned())]);
    }

    #[test]
    fn the_ladder_spends_no_more_than_its_budget() {
        let albums = (0..3)
            .map(|at| Album {
                id: ItemId::provider(format!("album{at}")),
                name: "Album".to_owned(),
                ..Album::default()
            })
            .collect();
        let catalog = Scripted {
            albums,
            ..Scripted::default()
        };
        let mut source = recording("Song (feat. Guest)", "s1");
        source.album = Some("Album".to_owned());
        let matched = block_on(import(&catalog, Memory::default()).recording(&source));
        assert_eq!(
            matched.outcome(),
            Some(&Outcome::NoMatch {
                nearest: Vec::new()
            })
        );
        assert_eq!(matched.requests.len(), Policy::default().budget as usize);
        assert_eq!(catalog.calls(), matched.requests.len());
        assert_eq!(
            matched.requests[..5],
            [
                Request::Songs("Song (feat. Guest) Artist".to_owned()),
                Request::Songs("Song Artist".to_owned()),
                Request::Songs("Song Artist Album".to_owned()),
                Request::Songs("Song Artist guest".to_owned()),
                Request::Albums("Album Artist".to_owned()),
            ]
        );
    }

    #[test]
    fn a_failed_lookup_defers_the_recording() {
        let catalog = Scripted::default().with(
            Request::Songs("Song Artist".to_owned()),
            Err(Lookup::Throttled { retry_after: None }),
        );
        let matched =
            block_on(import(&catalog, Memory::default()).recording(&recording("Song", "s1")));
        assert_eq!(
            matched.verdict,
            Verdict::Deferred(Lookup::Throttled { retry_after: None })
        );

        // a failure after a proposal was found still defers rather than settling for it
        let catalog = Scripted::default()
            .with(
                Request::Songs("Song (feat. Guest) Artist".to_owned()),
                Ok(vec![song("close", "Song")]),
            )
            .with(
                Request::Songs("Song Artist".to_owned()),
                Err(Lookup::Offline),
            );
        let mut source = recording("Song (feat. Guest)", "s1");
        source.duration = Some(Duration::from_secs(207));
        let matched = block_on(import(&catalog, Memory::default()).recording(&source));
        assert_eq!(matched.verdict, Verdict::Deferred(Lookup::Offline));
    }

    #[test]
    fn a_query_is_asked_once_per_import() {
        let catalog = Scripted {
            songs: vec![song("a", "Song")],
            ..Scripted::default()
        };
        let import = import(&catalog, Memory::default());
        let first = block_on(import.recording(&recording("Song", "s1")));
        let mut repeat = recording("Song", "s1");
        repeat.position = 1;
        let second = block_on(import.recording(&repeat));
        assert_eq!(picked(&first), Some("a"));
        assert_eq!(picked(&second), Some("a"));
        assert!(second.requests.is_empty());
        assert_eq!(catalog.calls(), 1);
    }

    #[test]
    fn a_confirmed_pick_skips_the_search() {
        let catalog = Scripted::default();
        let source = recording("Song", "s1");
        let mut memory = Memory::default();
        memory.confirm(source.keys()[0].clone(), song("mine", "Song"));
        let matched = block_on(import(&catalog, memory).recording(&source));
        assert_eq!(picked(&matched), Some("mine"));
        assert_eq!(catalog.calls(), 0);
    }

    #[test]
    fn a_confirmed_pick_that_no_longer_plays_is_forgotten() {
        let catalog = Scripted {
            playable: vec![TrackId::Provider("kept".to_owned())],
            ..Scripted::default()
        };
        let kept = recording("Song", "s1");
        let gone = recording("Other", "s2");
        let mut memory = Memory::default();
        memory.confirm(kept.keys()[0].clone(), song("kept", "Song"));
        memory.confirm(gone.keys()[0].clone(), song("gone", "Other"));
        block_on(memory.check_playable(&catalog)).unwrap();
        assert!(memory.confirmed(&kept).is_some());
        assert!(memory.confirmed(&gone).is_none());
        assert_eq!(catalog.calls(), 1);
    }

    #[test]
    fn a_rejected_song_never_comes_back() {
        let catalog = Scripted {
            songs: vec![song("wrong", "Song")],
            ..Scripted::default()
        };
        let source = recording("Song", "s1");
        let mut memory = Memory::default();
        memory.reject(
            source.keys()[0].clone(),
            TrackId::Provider("wrong".to_owned()),
        );
        let matched = block_on(import(&catalog, memory).recording(&source));
        assert_eq!(
            matched.outcome(),
            Some(&Outcome::NoMatch {
                nearest: Vec::new()
            })
        );
    }

    #[test]
    fn a_second_recording_on_a_taken_song_is_ambiguous_but_a_repeat_is_not() {
        let catalog = Scripted {
            songs: vec![song("a", "Song")],
            ..Scripted::default()
        };
        let import = import(&catalog, Memory::default());
        assert_eq!(
            picked(&block_on(import.recording(&recording("Song", "s1")))),
            Some("a")
        );
        assert_eq!(
            picked(&block_on(import.recording(&recording("Song", "s1")))),
            Some("a")
        );
        let other = block_on(import.recording(&recording("Song - Remastered", "s2")));
        let Some(Outcome::Ambiguous { doubts, .. }) = other.outcome() else {
            panic!("a different recording on a taken song is ambiguous");
        };
        assert_eq!(doubts, &[Doubt::SameSongTaken]);
    }

    #[test]
    fn a_recording_the_source_plays_is_kept_without_a_search() {
        let catalog = Scripted::default();
        let mut source = recording("Song", "s1");
        source.native = Some(TrackId::outside(music::YOUTUBE, "dQw4w9WgXcQ"));
        let import = import(&catalog, Memory::default());
        let matched = block_on(import.recording(&source));
        let Some(Outcome::Confident { pick }) = matched.outcome() else {
            panic!("a native recording is confident");
        };
        assert_eq!(pick.track.id, source.native);
        source.availability = Availability::Unavailable;
        let gone = block_on(import.recording(&source));
        assert_eq!(
            gone.outcome(),
            Some(&Outcome::NoMatch {
                nearest: Vec::new()
            })
        );
        assert_eq!(catalog.calls(), 0);
    }

    #[test]
    fn a_song_the_source_plays_is_taken_for_later_recordings() {
        let catalog = Scripted {
            songs: vec![song("a", "Song")],
            ..Scripted::default()
        };
        let matching = import(&catalog, Memory::default());
        let mut native = recording("Song", "s1");
        native.native = Some(TrackId::Provider("a".to_owned()));
        assert_eq!(picked(&block_on(matching.recording(&native))), Some("a"));
        let other = block_on(matching.recording(&recording("Song - Remastered", "s2")));
        let Some(Outcome::Ambiguous { doubts, .. }) = other.outcome() else {
            panic!("a different recording on a song the source plays is ambiguous");
        };
        assert_eq!(doubts, &[Doubt::SameSongTaken]);

        // a song the source says is gone takes nothing
        let matching = import(&catalog, Memory::default());
        native.availability = Availability::Unavailable;
        block_on(matching.recording(&native));
        let other = block_on(matching.recording(&recording("Song - Remastered", "s2")));
        assert_eq!(picked(&other), Some("a"));
    }

    #[test]
    fn an_unplayable_row_never_hides_a_playable_one() {
        let mut gone = song("a", "Song");
        gone.track.playable = false;
        for songs in [
            vec![gone.clone(), song("a", "Song")],
            vec![song("a", "Song"), gone],
        ] {
            let catalog = Scripted {
                songs,
                ..Scripted::default()
            };
            let matched =
                block_on(import(&catalog, Memory::default()).recording(&recording("Song", "s1")));
            assert_eq!(picked(&matched), Some("a"));
        }
    }

    #[test]
    fn an_album_listing_fills_the_album_a_search_left_out() {
        let mut bare = song("a", "Song");
        bare.track.duration = Duration::ZERO;
        // the ladder names a listed song's album after the album it opened
        let listed = bare.clone();
        let catalog = Scripted {
            songs: vec![bare],
            albums: vec![Album {
                id: ItemId::provider("album0"),
                name: "Album".to_owned(),
                ..Album::default()
            }],
            ..Scripted::default()
        }
        .with(
            Request::AlbumTracks(ItemId::provider("album0")),
            Ok(vec![listed]),
        );
        let mut source = recording("Song", "s1");
        source.album = Some("Album".to_owned());
        let matched = block_on(import(&catalog, Memory::default()).recording(&source));
        assert_eq!(picked(&matched), Some("a"));
    }

    /// A catalog whose answers take as many polls as `delay` says for their query, so lookups
    /// started later can finish first, and which notes how many were under way at once.
    struct Staggered {
        delay: fn(&str) -> usize,
        answer: Vec<Candidate>,
        calls: Mutex<Vec<String>>,
        running: Mutex<(usize, usize)>,
    }

    /// A future that is ready after `left` more polls, waking itself each time.
    struct Polls {
        left: usize,
    }

    impl std::future::Future for Polls {
        type Output = ();

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            if self.left == 0 {
                return std::task::Poll::Ready(());
            }
            self.left -= 1;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }

    #[async_trait]
    impl Catalog for Staggered {
        fn has_soundcloud(&self) -> bool {
            false
        }

        async fn songs(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
            self.calls.lock().unwrap().push(query.to_owned());
            {
                let mut running = self.running.lock().unwrap();
                running.0 += 1;
                running.1 = running.1.max(running.0);
            }
            Polls {
                left: (self.delay)(query),
            }
            .await;
            self.running.lock().unwrap().0 -= 1;
            Ok(self.answer.clone())
        }

        async fn videos(&self, _query: &str) -> Result<Vec<Candidate>, Lookup> {
            Ok(Vec::new())
        }

        async fn albums(&self, _query: &str) -> Result<Vec<Album>, Lookup> {
            Ok(Vec::new())
        }

        async fn album_tracks(&self, _album: &ItemId) -> Result<Vec<Candidate>, Lookup> {
            Ok(Vec::new())
        }

        async fn soundcloud(&self, _query: &str) -> Result<Vec<Candidate>, Lookup> {
            Ok(Vec::new())
        }

        async fn tracks(&self, _ids: &[TrackId]) -> Result<Vec<Track>, Lookup> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn looking_ahead_decides_in_source_order_as_one_at_a_time_would() {
        // the later recordings' lookups finish first, and two different recordings land on one
        // song, so only an ordered decision gives the first one the song
        let staggered = || Staggered {
            delay: |query| match query {
                "Song Artist" => 40,
                "Song - Remastered Artist" => 1,
                _ => 10,
            },
            answer: vec![song("a", "Song")],
            calls: Mutex::default(),
            running: Mutex::default(),
        };
        let mut sources = vec![
            recording("Song", "s1"),
            recording("Song - Remastered", "s2"),
            recording("Song", "s1"),
            recording("Other (feat. Guest)", "s3"),
        ];
        for (at, source) in sources.iter_mut().enumerate() {
            source.position = at as u32;
        }

        let alone = staggered();
        let import = Import::new(&alone, Memory::default(), Policy::default());
        let one_at_a_time: Vec<Matched> = sources
            .iter()
            .map(|source| block_on(import.recording(source)))
            .collect();

        let ahead = staggered();
        let import = Import::new(&ahead, Memory::default(), Policy::default());
        let looked_ahead: Vec<(SourceRecording, Matched)> =
            block_on(import.matches(sources.clone(), 4).collect());

        let positions: Vec<u32> = looked_ahead
            .iter()
            .map(|(source, _)| source.position)
            .collect();
        assert_eq!(positions, [0, 1, 2, 3]);
        let looked_ahead: Vec<Matched> = looked_ahead.into_iter().map(|(_, m)| m).collect();
        assert_eq!(looked_ahead, one_at_a_time);
        assert_eq!(picked(&looked_ahead[0]), Some("a"));
        let Some(Outcome::Ambiguous { doubts, .. }) = looked_ahead[1].outcome() else {
            panic!("the second recording on the song is ambiguous");
        };
        assert_eq!(doubts, &[Doubt::SameSongTaken]);
        assert_eq!(picked(&looked_ahead[2]), Some("a"));
        // the lookups ran side by side, and none went to the catalog twice or beyond what one
        // recording at a time asked
        assert!(ahead.running.lock().unwrap().1 > 1);
        let mut asked = ahead.calls.lock().unwrap().clone();
        let mut alone_asked = alone.calls.lock().unwrap().clone();
        asked.sort();
        alone_asked.sort();
        assert_eq!(asked, alone_asked);
    }

    #[test]
    fn looking_ahead_keeps_a_song_the_source_plays_taken() {
        let catalog = Scripted {
            songs: vec![song("a", "Song")],
            ..Scripted::default()
        };
        let mut native = recording("Song", "s1");
        native.native = Some(TrackId::Provider("a".to_owned()));
        let mut other = recording("Song - Remastered", "s2");
        other.position = 1;
        let import = import(&catalog, Memory::default());
        let matched: Vec<(SourceRecording, Matched)> =
            block_on(import.matches(vec![native, other], 4).collect());
        assert_eq!(picked(&matched[0].1), Some("a"));
        let Some(Outcome::Ambiguous { doubts, .. }) = matched[1].1.outcome() else {
            panic!("a different recording on a song the source plays is ambiguous");
        };
        assert_eq!(doubts, &[Doubt::SameSongTaken]);
    }

    /// What a catalog knows of an artist named `of`: one other name.
    fn known_as(of: &str, alias: &str) -> Enriched {
        use music::import::enrich::{Alias, AliasKind, Catalog, Fact, How, Names, Origin};
        Enriched {
            names: vec![Fact {
                value: Names {
                    of: of.to_owned(),
                    id: "mbid".to_owned(),
                    names: vec![Alias {
                        name: alias.to_owned(),
                        kind: AliasKind::Alias,
                        locale: None,
                    }],
                },
                from: Origin::Catalog {
                    catalog: Catalog::MusicBrainz,
                    how: How::Name,
                },
            }],
            ..Enriched::default()
        }
    }

    fn by(mut candidate: Candidate, artist: &str, album: &str) -> Candidate {
        candidate.track.artists = artist.into();
        candidate.track.artist_refs = vec![ArtistRef {
            name: artist.to_owned(),
            ..ArtistRef::default()
        }]
        .into();
        candidate.track.album = album.into();
        candidate
    }

    #[test]
    fn another_name_of_the_artist_is_searched_and_held_to_the_proof_of_a_romanised_one() {
        let mut source = recording("Song", "s1");
        source.artists = vec![Credit::primary("Ye")];
        source.album = Some("Album".to_owned());
        let catalog = Scripted::default()
            .with(
                Request::Songs("Song Kanye West".to_owned()),
                Ok(vec![by(song("same", "Song"), "Kanye West", "Album")]),
            )
            .with(
                Request::Songs("Other Kanye West".to_owned()),
                Ok(vec![by(song("elsewhere", "Other"), "Kanye West", "Single")]),
            );
        let import = import(&catalog, Memory::default());
        let first = block_on(import.recording(&source));
        assert!(matches!(first.outcome(), Some(Outcome::NoMatch { .. })));
        assert!(first.outcome().unwrap().wants_evidence());
        let again = block_on(import.again(&source, &known_as("Ye", "Kanye West")));
        assert_eq!(picked(&again), Some("same"), "{again:?}");

        // without the album to back it, another name alone proposes but does not decide
        let mut other = recording("Other", "s2");
        other.artists = vec![Credit::primary("Ye")];
        other.album = Some("Album".to_owned());
        let again = block_on(import.again(&other, &known_as("Ye", "Kanye West")));
        match again.outcome() {
            Some(Outcome::Ambiguous { doubts, .. }) => {
                assert!(doubts.contains(&Doubt::CrossScript))
            }
            other => panic!("expected a proposal, got {other:?}"),
        }
    }

    /// The reviewer's case: a source with no length, a studio and a live take of one song, and
    /// a text-search catalog hit that names only the live take's length. That length ranks the
    /// candidates but is not the source's word, so the live take is never taken on its own.
    #[test]
    fn a_length_only_a_text_search_gave_never_decides_on_its_own() {
        use music::import::enrich::{Catalog, Fact, How, Origin};
        let take = |id: &str, seconds: u64, album: &str| {
            let mut candidate = by(song(id, "One More Time"), "Artist", album);
            candidate.track.duration = Duration::from_secs(seconds);
            candidate
        };
        let catalog = Scripted {
            songs: vec![
                take("studio", 320, "Discovery"),
                take("live", 230, "Alive 2007"),
            ],
            ..Scripted::default()
        };
        let mut source = recording("One More Time", "s1");
        source.duration = None;
        let import = import(&catalog, Memory::default());
        let first = block_on(import.recording(&source));
        match first.outcome() {
            Some(Outcome::Ambiguous { doubts, .. }) => {
                assert!(doubts.contains(&Doubt::UnknownLength), "{doubts:?}")
            }
            other => panic!("expected a proposal, got {other:?}"),
        }
        let searched = Origin::Catalog {
            catalog: Catalog::Deezer,
            how: How::Search,
        };
        let enriched = Enriched {
            duration: Some(Fact {
                value: Duration::from_secs(230),
                from: searched,
            }),
            ..Enriched::default()
        };
        let again = block_on(import.again(&source, &enriched));
        match again.outcome() {
            Some(Outcome::Ambiguous { best, doubts, .. }) => {
                assert_eq!(best.track.id, Some(TrackId::Provider("live".to_owned())));
                assert!(doubts.contains(&Doubt::UnknownLength), "{doubts:?}");
            }
            other => panic!("a searched length decided on its own: {other:?}"),
        }
        // nor does an album only that search named
        let enriched = Enriched {
            album: Some(Fact {
                value: "Alive 2007".to_owned(),
                from: searched,
            }),
            ..enriched
        };
        let again = block_on(import.again(&source, &enriched));
        assert!(
            !matches!(again.outcome(), Some(Outcome::Confident { .. })),
            "{again:?}"
        );
    }

    /// The second reviewer's case: a source with an ISRC but no length or album, and a catalog
    /// that answered for that ISRC with a length. One ISRC can stand for takes of different
    /// lengths and a catalog may answer with any release, so a same-title candidate without an
    /// ISRC of that length is still only a proposal.
    #[test]
    fn a_length_a_catalog_gave_for_the_isrc_never_decides_on_its_own() {
        use music::import::Isrc;
        use music::import::enrich::{Catalog, Fact, How, Origin};
        let mut candidate = by(song("take", "Song"), "Artist", "Some Release");
        candidate.track.duration = Duration::from_secs(230);
        let catalog = Scripted {
            songs: vec![candidate],
            ..Scripted::default()
        };
        let mut source = recording("Song", "s1");
        source.duration = None;
        source.isrc = Isrc::new("USUM71703861");
        let by_isrc = Origin::Catalog {
            catalog: Catalog::Deezer,
            how: How::Isrc,
        };
        let enriched = Enriched {
            duration: Some(Fact {
                value: Duration::from_secs(230),
                from: by_isrc,
            }),
            ..Enriched::default()
        };
        let import = import(&catalog, Memory::default());
        let again = block_on(import.again(&source, &enriched));
        match again.outcome() {
            Some(Outcome::Ambiguous { best, doubts, .. }) => {
                assert_eq!(best.track.id, Some(TrackId::Provider("take".to_owned())));
                assert!(doubts.contains(&Doubt::UnknownLength), "{doubts:?}");
            }
            other => panic!("a catalog's length decided on its own: {other:?}"),
        }
        // nor does an album that catalog named
        let enriched = Enriched {
            album: Some(Fact {
                value: "Some Release".to_owned(),
                from: by_isrc,
            }),
            ..enriched
        };
        let again = block_on(import.again(&source, &enriched));
        assert!(
            !matches!(again.outcome(), Some(Outcome::Confident { .. })),
            "{again:?}"
        );
    }

    /// The third reviewer's case: a source saying only `Live`, with no album of its own, and a
    /// catalog's text search naming the album `Live at Wembley`. That album may be any concert's,
    /// so it never reconciles the source's `Live` with a candidate's `Live at Wembley`, even with
    /// the source's own tight length and an equal artist.
    #[test]
    fn an_album_a_catalog_gave_never_settles_which_concert() {
        use music::import::enrich::{Catalog, Fact, How, Origin};
        let catalog = Scripted {
            songs: vec![by(
                song("wembley", "Song - Live at Wembley"),
                "Artist",
                "Live at Wembley",
            )],
            ..Scripted::default()
        };
        let source = recording("Song (Live)", "s1");
        let import = import(&catalog, Memory::default());
        let first = block_on(import.recording(&source));
        assert!(
            !matches!(first.outcome(), Some(Outcome::Confident { .. })),
            "{first:?}"
        );
        let enriched = Enriched {
            album: Some(Fact {
                value: "Live at Wembley".to_owned(),
                from: Origin::Catalog {
                    catalog: Catalog::Deezer,
                    how: How::Search,
                },
            }),
            ..Enriched::default()
        };
        let again = block_on(import.again(&source, &enriched));
        match again.outcome() {
            Some(Outcome::Ambiguous { best, doubts, .. }) => {
                assert_eq!(best.track.id, Some(TrackId::Provider("wembley".to_owned())));
                assert!(
                    doubts.contains(&Doubt::Version(music::Version::Live)),
                    "{doubts:?}"
                );
            }
            other => panic!("a catalog's album named the concert: {other:?}"),
        }
    }

    #[test]
    fn enrichment_never_replaces_what_the_source_said_nor_trusts_a_found_isrc() {
        use music::import::Isrc;
        use music::import::enrich::{Catalog, Fact, How, Origin};
        let derived = Origin::Catalog {
            catalog: Catalog::Deezer,
            how: How::Search,
        };
        let mut source = recording("Song", "s1");
        source.album = Some("Album".to_owned());
        let enriched = Enriched {
            duration: Some(Fact {
                value: Duration::from_secs(260),
                from: derived,
            }),
            isrc: Some(Fact {
                value: Isrc::new("USUM71703861").unwrap(),
                from: derived,
            }),
            album: Some(Fact {
                value: "Another".to_owned(),
                from: derived,
            }),
            ..Enriched::default()
        };
        let form = Form::enriched(&source, &enriched);
        assert_eq!(form.duration, Some(Duration::from_secs(200)));
        assert_eq!(form.album_text.as_deref(), Some("Album"));
        assert_eq!(form.isrc, None);
        // a gap is filled
        source.duration = None;
        let form = Form::enriched(&source, &enriched);
        assert_eq!(form.duration, Some(Duration::from_secs(260)));
    }
}
