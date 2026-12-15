//! The search ladder: progressively broader catalog lookups for one recording, each query asked
//! once per import, within a request budget, stopping at the first confident result.

use std::collections::{HashMap, HashSet};

use music::import::{Availability, SourceKind, SourceRecording};
use music::{SOUNDCLOUD, Track, TrackId};

use super::catalog::{Answer, Candidate, Catalog, Lookup, Request, RequestKey, Upload};
use super::decide::{Outcome, judge};
use super::form::Form;
use super::memory::{Memory, Taken};
use super::policy::Policy;
use super::script;

/// One import's matching: the catalog, the listener's earlier decisions, the answers every
/// query got so far and the songs already taken. Recordings are matched one at a time, in list
/// order, so the "same song twice" rule sees the earlier ones.
pub struct Import<'a> {
    catalog: &'a dyn Catalog,
    memory: Memory,
    policy: Policy,
    /// Every answer of this import, by endpoint and folded query, so a query is asked once.
    memo: HashMap<RequestKey, Answer>,
    taken: Taken,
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

/// A rung of the ladder, in the order they are tried. Identifier search, between
/// [`Tier::Romanised`] and [`Tier::AlbumLookup`], arrives with enrichment, which also adds
/// aliases to [`Tier::Romanised`].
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
    /// The title and artist romanised, when either is not in the Latin script.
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
            memo: HashMap::new(),
            taken: Taken::default(),
        }
    }

    /// Matches one recording. A recording the source plays itself is decided without a search,
    /// as is one the listener confirmed before.
    pub async fn recording(&mut self, source: &SourceRecording) -> Matched {
        let mut requests = Vec::new();
        let keys = source.keys();
        if let Some(id) = &source.native {
            let outcome = native(source, id);
            // a song the source plays is this recording's, so another recording landing on it
            // later is in doubt
            if let Outcome::Confident { pick } = &outcome
                && let Some(id) = &pick.track.id
            {
                self.taken.take(id.clone(), keys);
            }
            return Matched {
                verdict: Verdict::Decided(Box::new(outcome)),
                requests,
            };
        }
        if let Some(pick) = self.memory.confirmed(source).cloned() {
            if let Some(id) = &pick.track.id {
                self.taken.take(id.clone(), keys);
            }
            return Matched {
                verdict: Verdict::Decided(Box::new(Outcome::Confident { pick })),
                requests,
            };
        }
        let form = Form::source(source);
        let budget = match self.catalog.has_soundcloud() {
            true => self.policy.budget_with_soundcloud,
            false => self.policy.budget,
        };
        let mut asked = HashSet::new();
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
                match self.ask(request, &mut asked, &mut requests, budget).await {
                    Ok(Some(Answer::Candidates(candidates))) => fresh.extend(candidates),
                    Ok(Some(Answer::Albums(albums))) => {
                        // the track lists of the first hits, each with its album's name
                        for album in albums.into_iter().take(self.policy.album_hits) {
                            let request = Request::AlbumTracks(album.id.clone());
                            match self.ask(request, &mut asked, &mut requests, budget).await {
                                Ok(Some(Answer::Candidates(tracks))) => {
                                    fresh.extend(tracks.into_iter().map(|mut candidate| {
                                        if candidate.track.album.is_empty() {
                                            candidate.track.album = album.name.as_str().into();
                                        }
                                        candidate
                                    }));
                                }
                                Ok(_) => {}
                                Err(why) => return deferred(why, requests),
                            }
                        }
                    }
                    Ok(Some(Answer::Tracks(_)) | None) => {}
                    Err(why) => return deferred(why, requests),
                }
            }
            if !self.gather(&keys, &mut found, fresh) {
                continue;
            }
            outcome = {
                let taken = &self.taken;
                judge(&form, &found, &self.policy, &|id| taken.by_other(id, &keys))
            };
            if matches!(outcome, Outcome::Confident { .. }) {
                break;
            }
        }
        if let Outcome::Confident { pick } = &outcome
            && let Some(id) = &pick.track.id
        {
            self.taken.take(id.clone(), keys);
        }
        Matched {
            verdict: Verdict::Decided(Box::new(outcome)),
            requests,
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

    /// The answer to `request`: from the memo when the import asked it before, else from the
    /// catalog when the budget allows. `None` when this recording already asked it or the
    /// budget is spent.
    async fn ask(
        &mut self,
        request: Request,
        asked: &mut HashSet<RequestKey>,
        requests: &mut Vec<Request>,
        budget: u32,
    ) -> Result<Option<Answer>, Lookup> {
        let key = request.key();
        if !asked.insert(key.clone()) {
            return Ok(None);
        }
        if let Some(answer) = self.memo.get(&key) {
            return Ok(Some(answer.clone()));
        }
        if requests.len() >= budget as usize {
            return Ok(None);
        }
        requests.push(request.clone());
        let answer = request.send(self.catalog).await?;
        self.memo.insert(key, answer.clone());
        Ok(Some(answer))
    }

    /// Adds the candidates of `fresh` that play, are new and are not rejected to `found`, and
    /// fills the album of one already found when a later listing of the same song names it, as
    /// an album's track list does. Whether `found` changed.
    fn gather(
        &self,
        keys: &[music::import::SourceKey],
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
            if !foreign {
                return Vec::new();
            }
            let artist = primary.map(script::latin);
            Request::Songs(joined(&[Some(&script::latin(&core)), artist.as_deref()]))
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
        let mut import = import(&catalog, Memory::default());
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
        let mut import = import(&catalog, Memory::default());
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
        let mut import = import(&catalog, Memory::default());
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
        let mut matching = import(&catalog, Memory::default());
        let mut native = recording("Song", "s1");
        native.native = Some(TrackId::Provider("a".to_owned()));
        assert_eq!(picked(&block_on(matching.recording(&native))), Some("a"));
        let other = block_on(matching.recording(&recording("Song - Remastered", "s2")));
        let Some(Outcome::Ambiguous { doubts, .. }) = other.outcome() else {
            panic!("a different recording on a song the source plays is ambiguous");
        };
        assert_eq!(doubts, &[Doubt::SameSongTaken]);

        // a song the source says is gone takes nothing
        let mut matching = import(&catalog, Memory::default());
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
            vec![song("a", "Song"), gone.clone()],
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
}
