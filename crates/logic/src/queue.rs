//! The play order around the current song: what was played, what plays now and what comes next.
//!
//! [`Order`] is the whole model. It knows where a hand-queued song goes, how shuffle mixes and
//! restores a collection, what a selection does to the songs it skips, and what is saved for the
//! next launch. It holds no UI state, so the desktop app wraps it in an entity and a phone can
//! drive it from another player.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use music::connect::{QueuedTrack, Shuffle};
use music::{ArtistRef, ItemId, ReleaseDate, Track, TrackId, TrackMeta};
use serde::{Deserialize, Serialize};

use crate::station::Station;

mod sections;
pub use sections::{QueuePosition, QueueSections, QueueSlot};

const PAST_LIMIT: usize = 500;
const KEPT_PAST: usize = 20;
const KEPT_UPCOMING: usize = 200;
/// How many more upcoming tracks, and how much of the collection's own order, a saved queue
/// keeps by id alone past the tracks it keeps whole, so a long queue survives a restart while an
/// absurd one stays small.
const KEPT_LATER: usize = 5_000;
/// How many of the collection's songs play between two of smart shuffle's recommendations.
const SMART_SPACING: usize = 3;
/// How far ahead smart shuffle's recommendations reach before no more are wanted, in songs.
const SMART_REACH: usize = 4 * SMART_SPACING;

/// A queue as it is saved for the next launch. `O` is how the app names the collection a track
/// was queued from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    default,
    bound(serialize = "O: Serialize", deserialize = "O: Deserialize<'de>")
)]
pub struct Resume<O> {
    pub provider: String,
    /// The account of the provider the queue belongs to. A queue saved before queues named
    /// their account has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub position: f32,
    /// The one origin older versions saved for the whole queue, read only to restore such a queue.
    #[serde(skip_serializing)]
    pub origin: Option<O>,
    /// The collections the saved tracks were queued from. Each stub points into this list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<O>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Stub>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub past: Vec<Stub>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub upcoming: Vec<Stub>,
    /// The upcoming tracks after `upcoming`, by id alone. A queue saved before these were kept
    /// has none, and ends where `upcoming` does.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub later: Vec<Mark>,
    /// The collection's own order around the current track, which turning shuffle off goes back
    /// to. Each mark shares its `occurrence` with the saved track it stands for, if one was saved.
    /// A queue saved without it rebuilds the order from the saved tracks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub source: Vec<Mark>,
    /// Where `source` starts in the collection when the collection is longer than the stretch
    /// kept, so the saved tracks outside it can be put back where they stood.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<usize>,
    /// Whether the saved history runs in the collection's own order up to where the queue is,
    /// missing only what the history cap or the save left out, so a restart offers no Reset
    /// for the shorter history while a row the listener took out still counts. A queue saved
    /// without it has its history taken as it comes back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_kept: Option<bool>,
    /// Legacy boundary, read only to migrate queues saved before per-song provenance.
    #[serde(skip_serializing)]
    pub manual: usize,
}

impl<O> Resume<O> {
    /// Forgets the collections `gone` names in a saved queue, as [`Order::forget_origins`] does
    /// in a live one, and reports whether it held any. They leave the list of origins too, so
    /// nothing of them stays in the file.
    pub fn forget_origins(&mut self, gone: impl Fn(&O) -> bool) -> bool {
        let legacy = self.origin.as_ref().is_some_and(&gone);
        if legacy {
            self.origin = None;
        }
        // where each origin stands once the forgotten ones are out
        let mut kept = 0;
        let places: Vec<Option<usize>> = self
            .origins
            .iter()
            .map(|origin| {
                (!gone(origin)).then(|| {
                    kept += 1;
                    kept - 1
                })
            })
            .collect();
        if kept == self.origins.len() {
            return legacy;
        }
        self.origins.retain(|origin| !gone(origin));
        let moved = |from: &mut Option<usize>| {
            *from = from.and_then(|index| places.get(index).copied().flatten());
        };
        for stub in self
            .current
            .iter_mut()
            .chain(&mut self.past)
            .chain(&mut self.upcoming)
        {
            moved(&mut stub.from);
        }
        for mark in self.later.iter_mut().chain(&mut self.source) {
            moved(&mut mark.from);
            if let Some(details) = mark.details.as_deref_mut() {
                moved(&mut details.from);
            }
        }
        true
    }
}

/// A track as a saved queue keeps it: what the queue and the player bar show of it, which is
/// enough to list it and to ask the provider for it again.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stub {
    #[serde(skip_serializing_if = "music::ContentKind::is_unspecified")]
    pub content_kind: music::ContentKind,
    pub id: TrackId,
    pub name: String,
    pub artists: Arc<str>,
    #[serde(skip_serializing_if = "<[ArtistRef]>::is_empty")]
    pub credited: Arc<[ArtistRef]>,
    pub album: Arc<str>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub album_artist: Arc<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_id: Option<ItemId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<Arc<str>>,
    pub seconds: f32,
    pub explicit: bool,
    /// Which of the resume's `origins` the track was queued from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<usize>,
    /// Provenance survives saving and replaying history.
    #[serde(skip_serializing_if = "QueueKind::is_context")]
    pub kind: QueueKind,
    /// Whether the listener added or promoted this entry by hand, even when saved in context.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub manual: bool,
    /// Whether the provider mixed the song in as a recommendation, as smart shuffle does.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub recommended: bool,
    /// Shared by shuffle replays of the same occurrence, even if validation removes other rows.
    /// Older saves and cross-device snapshots leave each row independent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<usize>,
    /// When the track came out, which Apple Music's AI marks need to tell an older band from a
    /// newer AI project filed under the same name.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "music::calendar::lenient"
    )]
    pub released: Option<ReleaseDate>,
    /// Whether the service marked the track as made by AI when it listed it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ai: bool,
    /// The recording's ISRC, which scrobbles and listen-together sessions match the track by
    /// after a restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// Whether the track was saved before it could be looked up, so it has no details yet and is
    /// looked up again once restored.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub bare: bool,
    /// Where the track stands in a collection longer than the resume's `source` keeps, for a
    /// collection song saved outside that stretch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<usize>,
}

/// A track of a saved queue kept by its id alone, with where it came from, so a long queue stays
/// small. It is looked up again once the queue is restored, unless it carries its `details`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mark {
    pub id: TrackId,
    /// Which of the resume's `origins` the track was queued from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<usize>,
    #[serde(skip_serializing_if = "QueueKind::is_context")]
    pub kind: QueueKind,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub manual: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub recommended: bool,
    /// Shared with the saved rows that are the same occurrence, as [`Stub::occurrence`] is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<usize>,
    /// What the track shows, kept for one the account cannot be asked about, such as a file
    /// outside the music folder or another service's song, so it never comes back unnamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<Stub>>,
    /// Where the track stands in a collection longer than the resume's `source` keeps, as
    /// [`Stub::ordinal`] is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<usize>,
}

impl Mark {
    /// The saved track as a whole row, for taking it up as the current one: its kept details
    /// when it has them, otherwise its id alone, bare until looked up.
    pub fn stub(&self) -> Stub {
        let details = self.details.as_deref().cloned();
        Stub {
            id: self.id.clone(),
            from: self.from,
            kind: self.kind,
            manual: self.manual,
            recommended: self.recommended,
            occurrence: self.occurrence,
            bare: details.is_none(),
            ordinal: self.ordinal,
            ..details.unwrap_or_default()
        }
    }
}

impl<O> Resume<O> {
    /// Leaves out every saved track `keep` turns down. A current track that goes takes its
    /// position with it.
    pub fn keep(&mut self, keep: impl Fn(&TrackId) -> bool) {
        self.past.retain(|stub| keep(&stub.id));
        self.upcoming.retain(|stub| keep(&stub.id));
        self.later.retain(|mark| keep(&mark.id));
        self.source.retain(|mark| keep(&mark.id));
        if self.current.as_ref().is_some_and(|stub| !keep(&stub.id)) {
            self.current = None;
            self.position = 0.;
        }
    }

    /// Every saved track, oldest first, for asking the provider about them.
    pub fn ids(&self) -> impl Iterator<Item = &TrackId> {
        self.past
            .iter()
            .chain(self.current.as_ref())
            .chain(self.upcoming.iter())
            .map(|stub| &stub.id)
            .chain(self.later.iter().map(|mark| &mark.id))
    }
}

impl<O> Default for Resume<O> {
    fn default() -> Self {
        Self {
            provider: String::new(),
            account: None,
            position: 0.,
            origin: None,
            origins: Vec::new(),
            current: None,
            past: Vec::new(),
            upcoming: Vec::new(),
            later: Vec::new(),
            source: Vec::new(),
            window: None,
            history_kept: None,
            manual: 0,
        }
    }
}

/// One occurrence with identity, collection and provenance independent of position.
/// Source and active orders share its immutable song metadata.
#[derive(Clone, Debug)]
struct Entry<O> {
    uid: String,
    /// A restored replay has its own row identity but belongs to an earlier source occurrence.
    replay_of: Option<String>,
    /// An independent source identity assigned when an original entry is promoted to manual
    /// playback without changing its row identity, keeping coexisting replays separate.
    source_id: Option<String>,
    /// The rebuild generation that materialized this row from `source`, or `0` for rows that
    /// were not regenerated from `source`.
    regenerated: u64,
    track: Arc<Track>,
    origin: Option<O>,
    kind: QueueKind,
    /// Whether the listener added or promoted this entry by hand, independent of its current
    /// section.
    manual: bool,
    /// Whether the provider mixed the song in as a recommendation, as smart shuffle does.
    recommended: bool,
    /// Whether this entry was filtered out of future playback while staying in history or current.
    filtered: bool,
    /// Whether the track was restored by id alone and is still to be looked up, so it has no
    /// name or length to show yet.
    bare: bool,
}

/// Borrowed view of a queue entry's track and provenance for filtering predicates.
pub struct QueueEntry<'a, O> {
    pub track: &'a Track,
    pub kind: QueueKind,
    pub origin: Option<&'a O>,
    /// Whether the listener added or promoted this entry by hand, even if its section later
    /// changed (for example after shuffle mixes hand-queued entries into context).
    pub manual: bool,
    /// Whether smart shuffle mixed the song in as a recommendation.
    pub recommended: bool,
}

impl<O: PartialEq> PartialEq for Entry<O> {
    fn eq(&self, other: &Self) -> bool {
        self.uid == other.uid
            && self.replay_of == other.replay_of
            && self.source_id == other.source_id
            && self.track == other.track
            && self.origin == other.origin
            && self.kind == other.kind
            && self.manual == other.manual
            && self.filtered == other.filtered
            && self.recommended == other.recommended
    }
}

/// Where fetched tracks go in the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuePlacement {
    /// Right after the current track.
    Next,
    /// After the tracks queued by hand, ahead of the rest of the source.
    End,
    /// After everything, once the source has run out.
    Last,
    /// After this many upcoming tracks; a gap past the end appends.
    Gap(usize),
}

impl QueuePlacement {
    /// The toast key for a placement worth announcing.
    pub fn toast(self, source: &str) -> Option<String> {
        match self {
            Self::Next => Some(format!("toast-next-{source}")),
            Self::End => Some(format!("toast-queued-{source}")),
            Self::Last => Some(format!("toast-last-{source}")),
            Self::Gap(_) => None,
        }
    }
}

/// How much of this app's queue a queue window from another device stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// An edit to the queue this app reported, which showed the last `past` and the first
    /// `upcoming` provider songs. Whatever the report did not show was never seen, so it stays.
    Reported { past: usize, upcoming: usize },
    /// Another device's own queue taking over, which carries only the start of what it plays.
    /// What the collection loaded for it holds beyond that window stays after it.
    Handed,
}

/// Why a song is in play order, independent of where it currently sits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueKind {
    #[default]
    Context,
    Queued,
    Suggested,
}

impl QueueKind {
    fn is_context(&self) -> bool {
        *self == Self::Context
    }

    pub fn heading(self) -> &'static str {
        match self {
            Self::Context => "queue-up-next",
            Self::Queued => "queue-next-in-queue",
            Self::Suggested => "queue-similar",
        }
    }

    /// Why another device lists `row` in its play order: queued by hand, picked by the provider
    /// to follow the collection, or part of the collection itself.
    pub fn of(row: &QueuedTrack) -> Self {
        match (row.queued, row.suggested) {
            (true, _) => Self::Queued,
            (false, true) => Self::Suggested,
            (false, false) => Self::Context,
        }
    }
}

impl<O> Entry<O> {
    fn new(track: Track, origin: Option<O>, kind: QueueKind) -> Self {
        Self::with_uid(queue_uid(), track, origin, kind)
    }

    fn with_uid(uid: String, track: Track, origin: Option<O>, kind: QueueKind) -> Self {
        Self {
            uid,
            replay_of: None,
            source_id: None,
            regenerated: 0,
            track: Arc::new(track),
            origin,
            kind,
            manual: kind == QueueKind::Queued,
            recommended: false,
            filtered: false,
            bare: false,
        }
    }

    fn view(&self) -> QueueEntry<'_, O> {
        QueueEntry {
            track: self.track.as_ref(),
            kind: self.kind,
            origin: self.origin.as_ref(),
            manual: self.manual || self.kind == QueueKind::Queued,
            recommended: self.recommended,
        }
    }

    /// Whether smart shuffle mixed the song in and the listener has not made it theirs since by
    /// queuing it by hand. Only such a song goes when the recommendations do.
    fn pick(&self) -> bool {
        self.recommended && !self.manual && self.kind != QueueKind::Queued
    }

    fn source_uid(&self) -> &str {
        match (&self.replay_of, &self.source_id) {
            (Some(uid), _) | (None, Some(uid)) => uid,
            (None, None) => &self.uid,
        }
    }

    /// Detaches a manually queued entry from its collection occurrence without changing its row
    /// identity, so coexisting replays remain linked to each other but not to this row.
    fn detach_from_source(&mut self) {
        if self.replay_of.take().is_none() && self.source_id.is_none() {
            self.source_id = Some(queue_uid());
        }
        self.regenerated = 0;
    }

    fn id(&self) -> Option<&TrackId> {
        self.track.id.as_ref()
    }

    /// Whether it is a file on this disk, which means nothing to anyone else.
    fn is_local(&self) -> bool {
        self.id().is_some_and(TrackId::is_local)
    }
}

/// A track removed from the queue on its own, and where it sat. Handing it back to
/// [`Order::put_back`] undoes the removal.
pub struct Removed<O> {
    entry: Entry<O>,
    index: usize,
    batch: u64,
    /// The rebuild generation when this removal happened, to distinguish later regenerated
    /// replays from distinct rows that already coexisted in the queue.
    generation: u64,
    /// Whether the track came out of the queue history rather than what is still to come.
    played: bool,
    /// How many times recommendations had been mixed in when this removal happened, so one of
    /// them is not put back once others were mixed in after it and may stand in its place.
    mixed: u64,
    /// The row that was playing when this removal happened, so a recommendation is not put back
    /// once the queue has moved on.
    playing: Option<String>,
}

impl<O> Removed<O> {
    /// The name of the removed track.
    pub fn name(&self) -> &str {
        &self.entry.track.name
    }
}

/// A station detached by clearing the queue, with the queue's station era so Undo never attaches
/// it after the queue was replaced, finished, or moved into radio suggestions.
struct TakenStation<O> {
    station: Station<O>,
    era: u64,
}

/// What was taken out of the queue: songs, and any station a clear let go of. Handing it back
/// to [`Order::put_back`] undoes that.
pub struct Taken<O> {
    songs: Vec<Removed<O>>,
    station: Option<TakenStation<O>>,
}

impl<O> Taken<O> {
    /// A single removed song with no station.
    pub fn one(song: Removed<O>) -> Self {
        Self {
            songs: vec![song],
            station: None,
        }
    }

    /// Adds a song removed after this, so both go back together.
    pub fn push(&mut self, song: Removed<O>) {
        self.songs.push(song);
    }

    /// Whether there is nothing to put back.
    pub fn is_empty(&self) -> bool {
        self.songs.is_empty() && self.station.is_none()
    }

    /// Whether at least one removed song is held.
    pub fn has_songs(&self) -> bool {
        !self.songs.is_empty()
    }

    /// How many songs it holds.
    pub fn len(&self) -> usize {
        self.songs.len()
    }

    /// The name of the only song it holds, when it holds exactly one.
    pub fn only_name(&self) -> Option<&str> {
        match self.songs.as_slice() {
            [only] => Some(only.name()),
            _ => None,
        }
    }
}

impl<O> From<Vec<Removed<O>>> for Taken<O> {
    fn from(songs: Vec<Removed<O>>) -> Self {
        Self {
            songs,
            station: None,
        }
    }
}

fn stub(track: &Track) -> Option<Stub> {
    Some(Stub {
        id: track.id.clone()?,
        content_kind: track.content_kind,
        name: track.name.clone(),
        artists: track.artists.clone(),
        credited: track.artist_refs.clone(),
        album: track.album.clone(),
        album_artist: track.album_artist.clone(),
        album_id: track.album_id.clone(),
        cover: track.cover.clone(),
        seconds: track.duration.as_secs_f32(),
        explicit: track.explicit,
        from: None,
        kind: QueueKind::Context,
        manual: false,
        recommended: false,
        occurrence: None,
        released: track.release_date,
        ai: track.meta.ai,
        isrc: track.meta.isrc.clone(),
        bare: false,
        ordinal: None,
    })
}

fn hydrate(stub: Stub) -> Track {
    Track {
        id: Some(stub.id),
        content_kind: stub.content_kind,
        name: stub.name,
        playable: true,
        artists: stub.artists,
        artist_refs: stub.credited,
        album: stub.album,
        album_artist: stub.album_artist,
        album_id: stub.album_id,
        cover: stub.cover,
        duration: Duration::from_secs_f32(stub.seconds.max(0.)),
        release_date: stub.released,
        explicit: stub.explicit,
        meta: TrackMeta {
            ai: stub.ai,
            isrc: stub.isrc,
            ..TrackMeta::default()
        }
        .into(),
        ..Default::default()
    }
}

/// Snapshots provenance and collection metadata for the next launch, omitting suggestions. The
/// nearest tracks are kept whole and the rest of the queue and of `source` by id alone.
fn record<'a, O: Clone + PartialEq + 'a>(
    provider: &str,
    past: &'a [Entry<O>],
    current: Option<&'a Entry<O>>,
    upcoming: impl Iterator<Item = &'a Entry<O>>,
    source: &'a [Entry<O>],
) -> Resume<O> {
    // the stretch of the collection around the song playing, which is what unshuffling resumes
    let at = current
        .and_then(|playing| {
            source
                .iter()
                .position(|entry| entry.uid == playing.source_uid())
        })
        .unwrap_or(0);
    let start = at
        .saturating_sub(KEPT_LATER / 2)
        .min(source.len().saturating_sub(KEPT_LATER));
    let end = (start + KEPT_LATER).min(source.len());
    // a collection song saved outside that stretch keeps where it stood
    let outside: HashMap<&'a str, usize> = match source.len() > KEPT_LATER {
        true => source
            .iter()
            .enumerate()
            .filter(|(index, _)| *index < start || *index >= end)
            .map(|(index, entry)| (entry.uid.as_str(), index))
            .collect(),
        false => HashMap::new(),
    };
    let mut origins: Vec<O> = Vec::new();
    let mut seen: HashMap<&'a str, usize> = HashMap::new();
    let mut mark = |entry: &'a Entry<O>| {
        let next = seen.len();
        let occurrence = Some(*seen.entry(entry.source_uid()).or_insert(next));
        let from = entry.origin.as_ref().map(|origin| {
            match origins.iter().position(|known| known == origin) {
                Some(index) => index,
                None => {
                    origins.push(origin.clone());
                    origins.len() - 1
                }
            }
        });
        Some(Mark {
            id: entry.track.id.clone()?,
            from,
            kind: entry.kind,
            manual: entry.manual || entry.kind == QueueKind::Queued,
            recommended: entry.recommended,
            occurrence,
            details: None,
            ordinal: outside.get(entry.source_uid()).copied(),
        })
    };
    // a track no lookup can name keeps what it shows, unless it was never named itself
    let marked = |entry: &'a Entry<O>, mark: Mark| Mark {
        details: entry
            .id()
            .filter(|id| id.provider().is_none() && !entry.bare)
            .and_then(|_| stub(&entry.track))
            .map(Box::new),
        ..mark
    };
    let mut save = |entry: &'a Entry<O>| {
        let mut stub = stub(&entry.track)?;
        let mark = mark(entry)?;
        stub.kind = mark.kind;
        stub.manual = mark.manual;
        stub.recommended = mark.recommended;
        stub.occurrence = mark.occurrence;
        stub.from = mark.from;
        stub.bare = entry.bare;
        stub.ordinal = mark.ordinal;
        Some(stub)
    };
    let past = past[past.len().saturating_sub(KEPT_PAST)..]
        .iter()
        .filter_map(&mut save)
        .collect();
    let playing = current.and_then(&mut save);
    let mut upcoming = upcoming.filter(|entry| entry.kind != QueueKind::Suggested);
    let near = upcoming
        .by_ref()
        .take(KEPT_UPCOMING)
        .filter_map(&mut save)
        .collect();
    drop(save);
    let later = upcoming
        .take(KEPT_LATER)
        .filter_map(|entry| Some(marked(entry, mark(entry)?)))
        .collect();
    let window = (source.len() > KEPT_LATER).then_some(start);
    let source = source[start..end]
        .iter()
        .filter_map(|entry| Some(marked(entry, mark(entry)?)))
        .collect();
    Resume {
        provider: provider.to_owned(),
        account: None,
        position: 0.,
        origin: None,
        origins,
        current: playing,
        past,
        upcoming: near,
        later,
        source,
        window,
        history_kept: None,
        manual: 0,
    }
}

/// Only a file on this disk can stay in the queue without the streaming account.
fn local(track: &Track) -> bool {
    track.id.as_ref().is_some_and(TrackId::is_local)
}

fn sift<T>(
    past: &mut Vec<T>,
    current: &mut Option<T>,
    upcoming: &mut VecDeque<T>,
    source: &mut Vec<T>,
    keep: impl Fn(&T) -> bool,
) -> bool {
    let tally = |past: &Vec<T>, current: &Option<T>, upcoming: &VecDeque<T>, source: &Vec<T>| {
        past.len() + usize::from(current.is_some()) + upcoming.len() + source.len()
    };

    let before = tally(past, current, upcoming, source);
    past.retain(&keep);
    if current.as_ref().is_some_and(|item| !keep(item)) {
        *current = None;
    }
    upcoming.retain(&keep);
    source.retain(&keep);
    before != tally(past, current, upcoming, source)
}

fn scramble<O: Clone>(
    upcoming: &mut VecDeque<Entry<O>>,
    source: &[Entry<O>],
    current: Option<&Entry<O>>,
    generation: u64,
) {
    let mut entries = unknown(upcoming, source);
    entries.extend(
        source
            .iter()
            .filter(|entry| current.is_none_or(|playing| entry.uid != playing.source_uid()))
            .cloned()
            .map(|entry| Entry {
                regenerated: generation,
                ..entry
            }),
    );

    fastrand::shuffle(&mut entries);
    *upcoming = entries.into();
}

fn restore<O: Clone>(
    upcoming: &mut VecDeque<Entry<O>>,
    source: &[Entry<O>],
    current: Option<&Entry<O>>,
    generation: u64,
) {
    let extra = unknown(upcoming, source);
    let at = current.and_then(|playing| {
        source
            .iter()
            .position(|entry| entry.uid == playing.source_uid())
    });
    let tail = match at {
        Some(at) => &source[at + 1..],
        None => source,
    };

    *upcoming = tail
        .iter()
        .cloned()
        .map(|entry| Entry {
            regenerated: generation,
            ..entry
        })
        .chain(extra)
        .collect();
}

fn move_item<T>(items: &mut VecDeque<T>, from: usize, to: usize) -> bool {
    if from >= items.len() || to >= items.len() || from == to {
        return false;
    }
    let Some(item) = items.remove(from) else {
        return false;
    };
    items.insert(to, item);
    true
}

fn select_past<T>(
    past: &mut Vec<T>,
    current: &mut Option<T>,
    upcoming: &mut VecDeque<T>,
    index: usize,
) -> bool {
    if index >= past.len() {
        return false;
    }

    let mut replay = VecDeque::from(past.split_off(index));
    let selected = replay.pop_front().expect("past index was checked");
    if let Some(playing) = current.replace(selected) {
        replay.push_back(playing);
    }
    replay.append(upcoming);
    *upcoming = replay;
    true
}

fn select_upcoming<T>(
    past: &mut Vec<T>,
    current: &mut Option<T>,
    upcoming: &mut VecDeque<T>,
    index: usize,
    preserve: impl Fn(&T) -> bool,
) -> bool {
    let Some(selected) = upcoming.remove(index) else {
        return false;
    };

    past.extend(current.replace(selected));
    let mut kept = VecDeque::new();
    for entry in upcoming.drain(..index) {
        match preserve(&entry) {
            true => kept.push_back(entry),
            false => past.push(entry),
        }
    }
    kept.append(upcoming);
    *upcoming = kept;
    true
}

fn trim<T>(past: &mut Vec<T>, limit: usize) {
    past.drain(..past.len().saturating_sub(limit));
}

fn in_order<'a, T: PartialEq + 'a>(sequence: impl Iterator<Item = &'a T>, source: &[T]) -> bool {
    sequence.eq(source.iter())
}

/// The index a song at `from` ends up at when it is dropped into `gap` of a list of `len`, the gap
/// `n` being the one in front of the song at `n`. Taking the song out first moves every gap
/// behind it down by one.
pub fn gap_target(from: usize, gap: usize, len: usize) -> usize {
    let gap = gap.min(len);
    if gap > from { gap - 1 } else { gap }
}

/// Pairs each track with the collection it was queued from.
fn tagged<O: Clone>(
    tracks: impl IntoIterator<Item = Track>,
    origin: Option<O>,
    kind: QueueKind,
) -> impl Iterator<Item = Entry<O>> {
    tracks
        .into_iter()
        .map(move |track| Entry::new(track, origin.clone(), kind))
}

/// The collection order a play order keeps for reset and unshuffle.
fn source_of<O>(entries: impl IntoIterator<Item = Entry<O>>) -> Vec<Entry<O>> {
    entries
        .into_iter()
        .filter(|entry| entry.kind == QueueKind::Context && !entry.recommended)
        .collect()
}

/// The entries `upcoming` holds that are not occurrences from `source`, such as a song added by
/// hand that the collection also has.
fn unknown<O>(upcoming: &mut VecDeque<Entry<O>>, source: &[Entry<O>]) -> Vec<Entry<O>> {
    let known: HashSet<&str> = source.iter().map(|entry| entry.uid.as_str()).collect();
    upcoming
        .drain(..)
        .filter(|entry| !known.contains(entry.source_uid()))
        .collect()
}

/// Why an order takes none of smart shuffle's recommendations for now, whatever its shuffle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    /// A listen together session plays through it, and the room hears what is ahead.
    Session,
    /// Playback is on another device or on its way to one, which is handed what is ahead.
    Device,
}

/// One play order around the current song. Entries retain their provenance when moved;
/// `source` keeps only the original collection order for reset and unshuffle. Every edit that
/// changes the order moves [`Order::revision`] on, which is how an owner learns to redraw and
/// save.
#[derive(Clone)]
pub struct Order<O> {
    past: Vec<Entry<O>>,
    current: Option<Entry<O>>,
    upcoming: VecDeque<Entry<O>>,
    source: Vec<Entry<O>>,
    /// Derived runs are rebuilt on edits, so playback-clock redraws never scan the playlist.
    pub sections: QueueSections,
    shuffle: Shuffle,
    revision: u64,
    /// Monotonic counter incremented on replacements, shuffles, clears and destructive edits.
    generation: u64,
    station_generation: u64,
    /// Invalidates explicit radio starts in flight on every whole-queue change that main's
    /// `station_generation` covered, except Clear and natural finish.
    start_generation: u64,
    /// Counts the times the suggestions were replaced or dropped.
    suggested: u64,
    /// Counts the times the whole queue was replaced, emptied or restored, so an answer asked
    /// about one queue is never applied to the next.
    replaced: u64,
    /// Counts the times upcoming was rebuilt from `source`, so Undo only deduplicates
    /// replacements created by a later rebuild rather than distinct rows from one snapshot.
    rebuild: u64,
    /// The highest rebuild generation of a source entry that was moved from upcoming to current
    /// or past, so Undo rejects replacements regenerated after removal without rejecting
    /// coexisting rows that already existed.
    consumed: HashMap<String, u64>,
    /// How many of the collection's songs before the history left it without the listener
    /// taking them out, by the history cap or a restart, so Reset tells those from a deleted
    /// row. Unknown for a queue restored from an older save or shared by a listen together host.
    dropped: Option<usize>,
    /// The row Reset rebuilt the song playing as, and the occurrence it was playing as before,
    /// so the play under way keeps one identity across the rebuild.
    carried: Option<(String, String)>,
    /// Counts the times smart shuffle's recommendations were mixed in.
    mixed: u64,
    /// Whether the order is closed to recommendations because a listen together session plays
    /// through it, whatever its shuffle. See [`Closed`].
    shared: bool,
    /// Whether the order is closed to recommendations because playback is on another device.
    away: bool,
    /// Whether mixing waits though the order mixes, because an Undo is still on offer for rows
    /// taken out of it. A recommendation mixed in meanwhile would stand where Undo is about to
    /// put a row back. Unlike closing, the wait takes nothing out of what is ahead.
    paused: bool,
    /// The station keeping the queue going, while the provider has more of it.
    station: Option<Station<O>>,
    /// Moves on whenever a station ends for good (queue replaced, finished, moved into radio
    /// suggestions, or left), so a Clear Undo from before cannot reattach an old station.
    station_era: u64,
}

impl<O: Clone + PartialEq> Order<O> {
    /// An empty order that shuffles what it is given the way `shuffle` says.
    pub fn new(shuffle: impl Into<Shuffle>) -> Self {
        Self {
            past: Vec::new(),
            current: None,
            upcoming: VecDeque::new(),
            source: Vec::new(),
            sections: QueueSections::new(0, false, []),
            shuffle: shuffle.into(),
            revision: 0,
            generation: 0,
            station_generation: 0,
            start_generation: 0,
            suggested: 0,
            replaced: 0,
            rebuild: 0,
            consumed: HashMap::new(),
            dropped: None,
            carried: None,
            mixed: 0,
            shared: false,
            away: false,
            paused: false,
            station: None,
            station_era: 0,
        }
    }

    /// Whether what is ahead is shuffled, smartly or not.
    pub fn shuffle(&self) -> bool {
        self.shuffle.shuffles()
    }

    pub fn shuffle_mode(&self) -> Shuffle {
        self.shuffle
    }

    /// Turns shuffle on or off. An order that already shuffles keeps the way it does, so a
    /// control that knows no smart shuffle never ends it by asking for shuffle.
    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle() != on {
            self.set_shuffle_mode(on.into());
        }
    }

    /// Switches how the order shuffles and reorders what is ahead when it starts or stops
    /// shuffling. Plain and smart shuffle share one order, so moving between them only drops
    /// the recommendations. A finished queue keeps its history as it is, since starting it over
    /// applies the new order.
    pub fn set_shuffle_mode(&mut self, mode: Shuffle) {
        if self.shuffle == mode {
            return;
        }
        let reorders = self.shuffle() != mode.shuffles();
        self.shuffle = mode;
        // before the reorder, which would take a recommendation for a song queued by hand
        self.keep_to_mode();
        if reorders && (self.current.is_some() || self.past.is_empty()) {
            self.reorder();
            // A history row and the copy shuffle lined up again must be selectable separately.
            let heard: HashSet<_> = self.past.iter().map(|entry| entry.uid.as_str()).collect();
            for entry in &mut self.upcoming {
                if heard.contains(entry.uid.as_str()) {
                    entry.replay_of = Some(std::mem::replace(&mut entry.uid, queue_uid()));
                }
            }
        }
        self.bump_entries();
        self.changed();
    }

    /// Whether smart shuffle's recommendations may be ahead in this order: it shuffles smartly
    /// and is open to them.
    fn mixes(&self) -> bool {
        self.shuffle == Shuffle::Smart && !self.shared && !self.away
    }

    /// Takes smart shuffle's recommendations out of what is ahead unless the order mixes, and
    /// says whether any went. Every edit ends with it, in [`Self::changed`], so whichever way
    /// a recommendation gets ahead, as back from the history, from a saved queue, from another
    /// device or from an order put aside, none stays there in an order that does not mix.
    fn keep_to_mode(&mut self) -> bool {
        !self.mixes() && self.drop_picks()
    }

    /// Takes smart shuffle's recommendations out of what is ahead and says whether any went. One
    /// the listener queued by hand is theirs and stays, and so do the ones already played.
    fn drop_picks(&mut self) -> bool {
        let before = self.upcoming.len();
        self.upcoming.retain(|entry| !entry.pick());
        before != self.upcoming.len()
    }

    /// Closes the order to smart shuffle's recommendations for the reason `why`, or opens it to
    /// them as far as that reason goes, leaving the mode as it is. Closing takes the ones ahead
    /// out, and none gets ahead again while any reason stands: none is mixed in, put back by
    /// Undo or replayed from the history. Either way the listener is not the only one who is
    /// given what is ahead, and a recommendation was picked for them alone.
    pub fn set_closed(&mut self, why: Closed, closed: bool) {
        let flag = match why {
            Closed::Session => &mut self.shared,
            Closed::Device => &mut self.away,
        };
        if *flag == closed {
            return;
        }
        *flag = closed;
        // only what it takes out is an edit: opening the order changes nothing it holds
        if self.keep_to_mode() {
            self.bump_entries();
            self.changed();
        }
    }

    /// Makes mixing wait, or lets it go on, and says whether that changed anything. While it
    /// waits no recommendation is wanted and none is taken, and the ones ahead stay where they
    /// are. Whoever offers an Undo of rows taken out of the order holds it for as long as the
    /// offer stands, so nothing is mixed in between a removal and its Undo.
    pub fn set_paused(&mut self, paused: bool) -> bool {
        let changed = self.paused != paused;
        self.paused = paused;
        changed
    }

    /// Rebuilds collection order while keeping additions and recommendations out of the source.
    /// Shuffling mixes the hand-queued songs in with the collection, so turning shuffle off and
    /// on again reshuffles the whole queue. Unshuffling queues every song the collection lacks
    /// by hand again, ahead of the collection.
    fn reorder(&mut self) {
        self.rebuild += 1;
        let shuffle = self.shuffle();
        let known: HashSet<&str> = self.source.iter().map(|entry| entry.uid.as_str()).collect();
        let mut suggested = VecDeque::new();
        let mut manual = VecDeque::new();
        self.upcoming.retain(|entry| match entry.kind {
            _ if entry.filtered => false,
            QueueKind::Context if shuffle || known.contains(entry.source_uid()) => true,
            QueueKind::Queued if shuffle => true,
            QueueKind::Context | QueueKind::Queued => {
                manual.push_back(Entry {
                    kind: QueueKind::Queued,
                    ..entry.clone()
                });
                false
            }
            QueueKind::Suggested => {
                suggested.push_back(entry.clone());
                false
            }
        });
        match shuffle {
            true => {
                scramble(
                    &mut self.upcoming,
                    &self.source,
                    self.current.as_ref(),
                    self.rebuild,
                );
                for entry in &mut self.upcoming {
                    entry.kind = QueueKind::Context;
                }
            }
            false => {
                // A manual song has no collection position. Resume the collection after the
                // last context song instead of replaying history when shuffle is turned off.
                // A recommendation playing has none either.
                let anchor = match &self.current {
                    Some(entry)
                        if (entry.manual || entry.recommended)
                            && !known.contains(entry.source_uid()) =>
                    {
                        self.past
                            .iter()
                            .rev()
                            .find(|row| known.contains(row.source_uid()))
                    }
                    current => current.as_ref(),
                };
                restore(&mut self.upcoming, &self.source, anchor, self.rebuild);
            }
        }
        manual.append(&mut self.upcoming);
        self.upcoming = manual;
        self.upcoming.append(&mut suggested);
    }

    /// An edit confined to existing entries leaves the station's unheard page valid.
    fn bump_entries(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn bump_station_generation(&mut self) {
        self.station_generation = self.station_generation.wrapping_add(1);
    }

    fn bump_generation(&mut self) {
        self.bump_entries();
        self.bump_station_generation();
        self.start_generation = self.start_generation.wrapping_add(1);
    }

    fn changed(&mut self) {
        self.keep_to_mode();
        if let Some(dropped) = self.dropped.as_mut() {
            *dropped += self.past.len().saturating_sub(PAST_LIMIT);
        }
        trim(&mut self.past, PAST_LIMIT);
        self.sections = QueueSections::new(
            self.past.len(),
            self.current.is_some(),
            self.upcoming.iter().map(|entry| entry.kind),
        );
        self.revision = self.revision.wrapping_add(1);
    }

    fn blank(&self) -> bool {
        self.past.is_empty() && self.current.is_none() && self.upcoming.is_empty()
    }

    /// What to save of this order for the next launch of `provider`, or nothing when it is empty.
    pub fn record(&self, provider: &str) -> Option<Resume<O>> {
        (!self.blank()).then(|| Resume {
            history_kept: self
                .dropped
                .map(|dropped| self.history_gap().is_some_and(|missing| missing <= dropped)),
            ..record(
                provider,
                &self.past,
                self.current.as_ref(),
                self.upcoming.iter(),
                &self.source,
            )
        })
    }

    /// Restores a saved queue. A queue saved by an older version has one origin for all of it,
    /// which goes to every track except the ones queued by hand. Tracks saved by id alone come
    /// back bare, for [`Order::bare`] to name until they are looked up.
    pub fn revive(&mut self, resume: Resume<O>) -> Option<Track> {
        let origins = resume.origins;
        // the first row of each saved occurrence, which its replays and the source point to
        let mut firsts: HashMap<usize, Entry<O>> = HashMap::new();
        // where each saved collection song outside the kept stretch stood, by row
        let mut ordinals: HashMap<String, usize> = HashMap::new();
        let mut place = |mut entry: Entry<O>, occurrence: Option<usize>| {
            if let Some(key) = occurrence {
                let first = firsts.entry(key).or_insert_with(|| entry.clone());
                if first.uid != entry.uid {
                    entry.replay_of = Some(first.uid.clone());
                }
            }
            entry
        };
        let mut entry = |stub: Stub| {
            let kind = stub.kind;
            let manual = stub.manual || kind == QueueKind::Queued;
            let recommended = stub.recommended;
            let origin = stub.from.and_then(|index| origins.get(index).cloned());
            let occurrence = stub.occurrence;
            let bare = stub.bare;
            let ordinal = stub.ordinal;
            let entry = Entry {
                manual,
                recommended,
                bare,
                ..Entry::new(hydrate(stub), origin, kind)
            };
            if let Some(ordinal) = ordinal {
                ordinals.insert(entry.uid.clone(), ordinal);
            }
            place(entry, occurrence)
        };
        self.past = resume.past.into_iter().map(&mut entry).collect();
        self.current = resume.current.map(&mut entry);
        self.upcoming = resume.upcoming.into_iter().map(&mut entry).collect();
        drop(entry);
        let bare = |mark: Mark| Entry {
            manual: mark.manual || mark.kind == QueueKind::Queued,
            recommended: mark.recommended,
            bare: mark.details.is_none(),
            ..Entry::new(
                match mark.details {
                    Some(details) => hydrate(*details),
                    None => Track {
                        id: Some(mark.id),
                        playable: true,
                        ..Track::default()
                    },
                },
                mark.from.and_then(|index| origins.get(index).cloned()),
                mark.kind,
            )
        };
        for mark in resume.later {
            let occurrence = mark.occurrence;
            let ordinal = mark.ordinal;
            let entry = place(bare(mark), occurrence);
            if let Some(ordinal) = ordinal {
                ordinals.insert(entry.uid.clone(), ordinal);
            }
            self.upcoming.push_back(entry);
        }
        for entry in self.upcoming.iter_mut().take(resume.manual) {
            entry.kind = QueueKind::Queued;
            entry.manual = true;
        }
        self.suggested += 1;
        self.rebuild += 1;
        self.consumed.clear();
        if let Some(origin) = resume.origin {
            self.past
                .iter_mut()
                .chain(self.current.as_mut())
                .chain(self.upcoming.iter_mut())
                .filter(|entry| entry.kind == QueueKind::Context)
                .for_each(|entry| entry.origin = Some(origin.clone()));
        }
        self.source = match resume.source.is_empty() {
            // a song of the collection that was not saved on its own comes back bare
            false => resume
                .source
                .into_iter()
                .map(
                    |mark| match mark.occurrence.and_then(|key| firsts.get(&key)) {
                        Some(first) => first.clone(),
                        None => bare(mark),
                    },
                )
                .collect(),
            true => source_of(
                self.past
                    .iter()
                    .chain(self.current.as_ref())
                    .chain(self.upcoming.iter())
                    .filter(|entry| entry.replay_of.is_none())
                    .cloned(),
            ),
        };
        if let Some(window) = resume.window {
            self.widen_source(&ordinals, window);
        }
        // what the save left out of the history is no edit of the listener's, unlike what was
        // already missing from it when it was saved; a queue saved without saying is taken as
        // it comes back, so a row deleted from it later still counts, and one that comes back
        // with no history had nothing cut from it
        let heard = self.heard().next().is_some();
        self.dropped = Some(match resume.history_kept {
            Some(false) => 0,
            None if !heard => 0,
            Some(true) | None => self.history_gap().unwrap_or(0),
        });
        self.replaced = self.replaced.wrapping_add(1);
        self.end_station();
        self.bump_generation();
        self.changed();
        self.current().cloned()
    }

    /// Puts back into `source` the collection songs the queue holds that the kept stretch of it,
    /// starting at `window`, left out, each where it stood by `ordinals`, so turning shuffle off
    /// keeps them in the collection rather than queuing them by hand. A row saved without its
    /// place, as an older queue's is, stays out of the collection order rather than be guessed in.
    fn widen_source(&mut self, ordinals: &HashMap<String, usize>, window: usize) {
        let known: HashSet<&str> = self.source.iter().map(|entry| entry.uid.as_str()).collect();
        let mut missing: Vec<(usize, Entry<O>)> = self
            .past
            .iter()
            .chain(self.current.as_ref())
            .chain(self.upcoming.iter())
            .filter(|entry| entry.replay_of.is_none() && !known.contains(entry.source_uid()))
            .filter_map(|entry| Some((*ordinals.get(&entry.uid)?, entry.clone())))
            .collect();
        missing.sort_by_key(|(ordinal, _)| *ordinal);
        let split = missing.partition_point(|(ordinal, _)| *ordinal < window);
        let after = missing.split_off(split);
        self.source
            .splice(0..0, missing.into_iter().map(|(_, entry)| entry));
        self.source
            .extend(after.into_iter().map(|(_, entry)| entry));
    }

    /// The ids of up to `limit` tracks that came back bare from a saved queue and that `wanted`
    /// accepts, the current one and the soonest to play first, then the history from its most
    /// recent, which Reset or a jump past a pending batch can leave bare, for the owner to look up.
    pub fn bare(&self, limit: usize, wanted: impl Fn(&TrackId) -> bool) -> Vec<TrackId> {
        let mut seen = HashSet::new();
        self.current
            .iter()
            .chain(self.upcoming.iter())
            .chain(self.past.iter().rev())
            .filter(|entry| entry.bare)
            .filter_map(Entry::id)
            .filter(|id| wanted(id) && seen.insert(*id))
            .take(limit)
            .cloned()
            .collect()
    }

    /// Whether the current track came back bare and has not been looked up yet.
    pub fn current_bare(&self) -> bool {
        self.current.as_ref().is_some_and(|entry| entry.bare)
    }

    /// Whether `id` is still to be looked up somewhere ahead, so it is not handed to an engine.
    pub fn is_bare(&self, id: &TrackId) -> bool {
        self.current
            .iter()
            .chain(self.upcoming.iter())
            .any(|entry| entry.bare && entry.id() == Some(id))
    }

    /// Whether `id` is still to be looked up in the history, which repeat all plays again, so it
    /// is not handed to an engine ahead of time either.
    pub fn heard_bare(&self, id: &TrackId) -> bool {
        self.past
            .iter()
            .any(|entry| entry.bare && entry.id() == Some(id))
    }

    /// How many upcoming tracks in a row, from the next one, have their details, which is how
    /// far an engine may line up.
    pub fn settled_ahead(&self) -> usize {
        self.upcoming.iter().take_while(|entry| !entry.bare).count()
    }

    /// Drops the recommendations, saying whether there were any.
    fn drop_suggested(&mut self) -> bool {
        let before = self.upcoming.len();
        self.upcoming
            .retain(|entry| entry.kind != QueueKind::Suggested);
        before != self.upcoming.len()
    }

    /// Puts `held`, an earlier copy of this order, back whole: history, suggestions and every
    /// upcoming song, beyond what a saved queue keeps. Shuffle stays as it is set now, unless
    /// `held` shuffled smartly: its recommendations are part of it, and whoever played through
    /// the order meanwhile, as a listen together session does, mixed nothing and unshuffles for
    /// reasons of its own, so smart shuffle comes back with the queue it was mixing into. The
    /// counters move on from this order's, so whoever watches them sees the change.
    pub fn take_back(&mut self, held: Self) {
        let shuffle = match held.shuffle {
            Shuffle::Smart => Shuffle::Smart,
            Shuffle::Off | Shuffle::On => self.shuffle,
        };
        let revision = self.revision;
        let generation = self.generation;
        let station_generation = self.station_generation;
        let start_generation = self.start_generation;
        let suggested = self.suggested;
        let replaced = self.replaced;
        let station_era = self.station_era;
        let (shared, away, paused) = (self.shared, self.away, self.paused);
        *self = held;
        self.shuffle = shuffle;
        self.shared = shared;
        self.away = away;
        self.paused = paused;
        self.revision = revision;
        self.generation = generation;
        self.station_generation = station_generation;
        self.start_generation = start_generation;
        self.suggested = suggested.wrapping_add(1);
        self.replaced = replaced.wrapping_add(1);
        self.station = None;
        self.station_era = station_era.wrapping_add(1);
        self.bump_generation();
        self.changed();
    }

    /// Clear the entire queue when switching accounts.
    pub fn empty(&mut self) {
        self.suggested += 1;
        self.replaced = self.replaced.wrapping_add(1);
        self.bump_generation();
        self.rebuild += 1;
        self.consumed.clear();
        let station = self.end_station();
        if sift(
            &mut self.past,
            &mut self.current,
            &mut self.upcoming,
            &mut self.source,
            |_| false,
        ) || station
        {
            self.changed();
        }
    }

    /// Keep only local files when the streaming account becomes unavailable.
    pub fn purge(&mut self) {
        let station = self.end_station();
        let suggested = self.drop_suggested();
        self.suggested += 1;
        self.replaced = self.replaced.wrapping_add(1);
        self.bump_generation();
        let sifted = sift(
            &mut self.past,
            &mut self.current,
            &mut self.upcoming,
            &mut self.source,
            |entry| local(&entry.track),
        );
        if station || suggested || sifted {
            self.changed();
        }
    }

    /// Updates tracks in place without changing their order, kind or origin, and reports whether any
    /// entry changed. Entries that shared a track continue to share its replacement.
    pub fn refresh<'a>(&mut self, fresh: impl Fn(&TrackId) -> Option<&'a Track>) -> bool {
        let mut copies: HashMap<_, Arc<Track>> = HashMap::new();
        let mut changed = false;
        for entry in self
            .past
            .iter_mut()
            .chain(self.current.iter_mut())
            .chain(self.upcoming.iter_mut())
            .chain(self.source.iter_mut())
        {
            let Some(track) = entry.track.id.as_ref().and_then(&fresh) else {
                continue;
            };
            if entry.track.as_ref() != track {
                let copy = copies
                    .entry((std::ptr::from_ref(track), entry.track.content_kind))
                    .or_insert_with(|| {
                        let mut updated = track.clone();
                        // An entry saved before tracks were classified stays unspecified, so
                        // a restore keeps it as it was admitted rather than filtering it out.
                        let keep = match updated.content_kind {
                            music::ContentKind::Unknown => true,
                            music::ContentKind::Unspecified => {
                                !entry.track.content_kind.is_unspecified()
                            }
                            _ => false,
                        };
                        if keep {
                            updated.content_kind = entry.track.content_kind;
                        }
                        Arc::new(updated)
                    });
                // keeping the saved kind may leave the entry exactly as it was
                if entry.track != *copy {
                    entry.track = Arc::clone(copy);
                    changed = true;
                }
                entry.bare = false;
            }
        }
        if changed {
            self.changed();
        }
        changed
    }

    /// Forgets the collection of every song queued from one `gone` names, and reports whether
    /// any was. The songs stay where they are and go on playing: they are only no longer that
    /// collection's, so nothing takes the queue for it, as when the collection's id has come to
    /// name something else.
    pub fn forget_origins(&mut self, gone: impl Fn(&O) -> bool) -> bool {
        let mut changed = false;
        for entry in self
            .past
            .iter_mut()
            .chain(self.current.iter_mut())
            .chain(self.upcoming.iter_mut())
            .chain(self.source.iter_mut())
        {
            if entry.origin.as_ref().is_some_and(&gone) {
                entry.origin = None;
                changed = true;
            }
        }
        if self
            .station
            .as_ref()
            .is_some_and(|station| gone(&station.origin))
        {
            self.station = None;
            changed = true;
        }
        if changed {
            self.station_era = self.station_era.wrapping_add(1);
            self.changed();
        }
        changed
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Moves on whenever the whole queue is replaced, emptied or restored, but not for an edit
    /// of the queue on show, so work asked about one queue can tell it is gone.
    pub fn replacements(&self) -> u64 {
        self.replaced
    }

    /// Monotonic counter incremented on replacements, shuffles, clears and destructive edits, so
    /// async work such as delayed classification can discard stale results.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Reordering or filtering existing entries keeps the station's unheard page
    /// valid. Clearing the queue or replacing its source invalidates the page.
    pub fn station_generation(&self) -> u64 {
        self.station_generation
    }

    /// Invalidates pending explicit radio starts on every whole-queue change (start, reset,
    /// rewind, restore, session/remote edit, removal of the current track) while surviving Clear
    /// and a natural finish.
    pub fn start_generation(&self) -> u64 {
        self.start_generation
    }

    /// Counts the times what is ahead was laid out afresh from the collection: by a start, a
    /// reset, a new loop, a restore, or shuffle switching on or off. Smart shuffle mixes into one
    /// layout, so each of them starts its recommendations over.
    pub fn layouts(&self) -> u64 {
        self.rebuild
    }

    pub fn past(&self) -> impl ExactSizeIterator<Item = &Track> {
        self.past.iter().map(|entry| entry.track.as_ref())
    }

    /// The row identities of the played songs, in the same order as `past`.
    pub fn past_uids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.past.iter().map(|entry| entry.uid.as_str())
    }

    pub fn current(&self) -> Option<&Track> {
        self.current.as_ref().map(|entry| entry.track.as_ref())
    }

    /// The collection the current track was queued from. `None` while nothing plays or when the
    /// user added the current track on its own.
    pub fn origin(&self) -> Option<&O> {
        self.current.as_ref()?.origin.as_ref()
    }

    /// The occurrence identity of the song playing, independent of its queue position.
    pub fn current_uid(&self) -> Option<&str> {
        self.current.as_ref().map(|entry| entry.uid.as_str())
    }

    /// The occurrence the song playing has played as since it started, which outlasts Reset
    /// rebuilding its row, so one uninterrupted play counts once.
    pub fn play_uid(&self) -> Option<&str> {
        let current = self.current.as_ref()?;
        match &self.carried {
            Some((rebuilt, playing)) if *rebuilt == current.uid => Some(playing),
            _ => Some(&current.uid),
        }
    }

    pub fn connect_current(&self) -> Option<QueuedTrack> {
        connect_entry(self.current.as_ref()?)
    }

    /// Recent provider tracks with identities that survive a move from current to past.
    pub fn connect_previous(&self) -> impl DoubleEndedIterator<Item = QueuedTrack> + '_ {
        self.past.iter().filter_map(connect_entry)
    }

    /// The upcoming play order reported to other clients, the suggestions with it, so another
    /// device shows what plays on here once the collection runs out. Local files stay out.
    pub fn connect_upcoming(&self) -> impl Iterator<Item = QueuedTrack> + '_ {
        self.upcoming.iter().filter_map(connect_entry)
    }

    /// The upcoming play order as other devices are told it: [`Self::connect_upcoming`] without
    /// smart shuffle's recommendations. A device that takes playback is handed what it was told,
    /// and a recommendation was picked for playback here, so none ahead is ever named to one,
    /// whatever let it get there.
    pub fn reported_upcoming(&self) -> impl Iterator<Item = QueuedTrack> + '_ {
        self.upcoming
            .iter()
            .filter(|entry| reported_ahead(entry))
            .filter_map(connect_entry)
    }

    /// Every track the queue holds, for reading a remote queue without asking the provider
    /// again for what is already here.
    pub fn tracks(&self) -> impl Iterator<Item = &Track> {
        self.past
            .iter()
            .chain(self.current.as_ref())
            .chain(self.upcoming.iter())
            .map(|entry| entry.track.as_ref())
    }

    /// Compare the original collection, including repeated songs, independently of shuffle
    /// and hand-queued tracks. Skip preview slots just as `start` does.
    pub fn matches_listing<'a>(&self, tracks: impl Iterator<Item = &'a Track>) -> bool {
        self.source.iter().map(|entry| &entry.track.id).eq(tracks
            .filter(|track| track.playable || track.id.is_some())
            .map(|track| &track.id))
    }

    /// The underlying collection, retained while a hand-queued track is playing.
    pub fn context_origin(&self) -> Option<&O> {
        self.source.iter().find_map(|entry| entry.origin.as_ref())
    }

    /// The collection's own songs in its order, without what was queued by hand, suggested or
    /// recommended.
    pub fn collection(&self) -> impl Iterator<Item = &Track> {
        self.source.iter().map(|entry| entry.track.as_ref())
    }

    /// Where the current track sits in the collection the queue was started from. `None` when it
    /// is not in that collection, as for a track queued by hand.
    pub fn place(&self) -> Option<usize> {
        let current = self.current.as_ref()?;
        self.source
            .iter()
            .position(|entry| entry.uid == current.source_uid())
    }

    /// The song playing and what is lined up after it, without the suggestions at the end:
    /// what a playlist made from the queue holds.
    pub fn lined_up(&self) -> impl Iterator<Item = &Track> {
        self.current
            .iter()
            .chain(
                self.upcoming
                    .iter()
                    .filter(|entry| entry.kind != QueueKind::Suggested),
            )
            .map(|entry| entry.track.as_ref())
    }

    /// The full upcoming play order, including recommendations.
    pub fn upcoming(&self) -> impl ExactSizeIterator<Item = &Track> {
        self.upcoming.iter().map(|entry| entry.track.as_ref())
    }

    /// The row identities of the upcoming play order, in the same order as `upcoming`.
    pub fn upcoming_uids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.upcoming.iter().map(|entry| entry.uid.as_str())
    }

    /// How many playable songs are left before the recommendations. Songs that cannot play are
    /// skipped on the way, so a queue whose rest is all unavailable has nothing ahead.
    pub fn ahead(&self) -> usize {
        self.upcoming
            .iter()
            .filter(|entry| entry.kind != QueueKind::Suggested && entry.track.playable)
            .count()
    }

    pub fn similar(&self) -> impl Iterator<Item = &Track> {
        self.upcoming
            .iter()
            .filter(|entry| entry.kind == QueueKind::Suggested)
            .map(|entry| entry.track.as_ref())
    }

    pub fn kind(&self, position: QueuePosition) -> Option<QueueKind> {
        self.entry(position).map(|entry| entry.kind)
    }

    /// Whether the provider mixed the song at `position` in as a recommendation.
    pub fn recommended(&self, position: QueuePosition) -> bool {
        self.entry(position).is_some_and(|entry| entry.recommended)
    }

    fn entry(&self, position: QueuePosition) -> Option<&Entry<O>> {
        match position {
            QueuePosition::Past(at) => self.past.get(at),
            QueuePosition::Current => self.current.as_ref(),
            QueuePosition::Upcoming(at) => self.upcoming.get(at),
        }
    }

    /// Resolves an occurrence identity without depending on a previously rendered index.
    pub fn position(&self, uid: &str) -> Option<QueuePosition> {
        if self.current_uid() == Some(uid) {
            return Some(QueuePosition::Current);
        }
        self.past
            .iter()
            .position(|entry| entry.uid == uid)
            .map(QueuePosition::Past)
            .or_else(|| {
                self.upcoming
                    .iter()
                    .position(|entry| entry.uid == uid)
                    .map(QueuePosition::Upcoming)
            })
    }

    pub fn uid(&self, position: QueuePosition) -> Option<&str> {
        self.entry(position).map(|entry| entry.uid.as_str())
    }

    /// Replaces the suggestions with `tracks` from the radio `origin`.
    pub fn suggest(&mut self, tracks: Vec<Track>, origin: O) {
        self.drop_suggested();
        self.suggested += 1;
        let tracks = self.unrecommended(tracks);
        self.upcoming
            .extend(tagged(tracks, Some(origin), QueueKind::Suggested));
        self.changed();
    }

    /// Adds suggestions after the ones already there, for a station topped up before the queue
    /// has played through it.
    pub fn extend_similar(&mut self, tracks: Vec<Track>, origin: O) {
        let tracks = self.unrecommended(tracks);
        if tracks.is_empty() {
            return;
        }
        self.upcoming
            .extend(tagged(tracks, Some(origin), QueueKind::Suggested));
        self.changed();
    }

    /// `tracks` without the songs the order holds as smart shuffle's recommendations. Whoever
    /// suggests asked the radio before, with the songs held then left out, and a recommendation
    /// mixed in since is one it could not know of, so it is looked for as the suggestions go in.
    fn unrecommended(&self, mut tracks: Vec<Track>) -> Vec<Track> {
        let recommended: HashSet<&TrackId> = self
            .past
            .iter()
            .chain(self.current.as_ref())
            .chain(self.upcoming.iter())
            .filter(|entry| entry.recommended)
            .filter_map(Entry::id)
            .collect();
        if !recommended.is_empty() {
            tracks.retain(|track| track.id.as_ref().is_none_or(|id| !recommended.contains(id)));
        }
        tracks
    }

    pub fn clear_similar(&mut self) {
        if !self.drop_suggested() {
            return;
        }
        self.suggested += 1;
        self.changed();
    }

    pub fn ids(&self) -> HashSet<TrackId> {
        self.past
            .iter()
            .chain(self.current.as_ref())
            .chain(self.upcoming.iter())
            .filter_map(|entry| entry.track.id.clone())
            .collect()
    }

    /// The ids of the tracks whose details are known, leaving out the ones a saved queue brought
    /// back bare, which are looked up on their own.
    pub fn known_ids(&self) -> HashSet<TrackId> {
        self.past
            .iter()
            .chain(self.current.as_ref())
            .chain(self.upcoming.iter())
            .filter(|entry| !entry.bare)
            .filter_map(|entry| entry.track.id.clone())
            .collect()
    }

    /// Drops every occurrence of `ids` that is still to come, keeping the current track and what
    /// already played, so the rest of the queue leaves a song out without its history changing.
    pub fn remove_upcoming(&mut self, ids: &[TrackId]) {
        if ids.is_empty() {
            return;
        }
        self.remove_matching(|entry| entry.track.id.as_ref().is_some_and(|id| ids.contains(id)));
    }

    /// Removes matching occurrences from the remaining play order and its shuffle source.
    /// The same track can be queued by hand and recommended independently.
    pub fn remove_matching(&mut self, remove: impl Fn(QueueEntry<'_, O>) -> bool) {
        // a replay row sits under its own uid, but its source entry is keyed by the occurrence
        let heard: HashSet<String> = self
            .past
            .iter()
            .chain(self.current.as_ref())
            .flat_map(|entry| [entry.uid.clone(), entry.source_uid().to_owned()])
            .collect();
        let marked = |entry: &Entry<O>| remove(entry.view());
        let before = self.upcoming.len() + self.source.len();
        // shuffle lines up played songs again under their own uid, so upcoming is sifted alone
        self.upcoming.retain(|entry| !marked(entry));
        self.source
            .retain(|entry| heard.contains(&entry.uid) || !marked(entry));
        if before != self.upcoming.len() + self.source.len() {
            self.bump_entries();
            self.changed();
        }
    }

    /// Removes matching occurrences from what is still to come and from the shuffle and reset
    /// source, and marks matching occurrences already in history or currently playing so repeat
    /// will not replay them. History and the current track stay intact.
    pub fn filter_matching(&mut self, remove: impl Fn(QueueEntry<'_, O>) -> bool) {
        let marked = |entry: &Entry<O>| remove(entry.view());
        let before = self.upcoming.len() + self.source.len();
        self.upcoming.retain(|entry| !marked(entry));
        self.source.retain(|entry| !marked(entry));
        let mut retired = false;
        for entry in self.past.iter_mut().chain(self.current.iter_mut()) {
            if !entry.filtered && marked(entry) {
                entry.filtered = true;
                retired = true;
            }
        }
        if before != self.upcoming.len() + self.source.len() || retired {
            self.bump_entries();
            self.changed();
        }
    }

    pub fn remove_tracks(&mut self, ids: &[TrackId]) -> bool {
        if ids.is_empty() {
            return false;
        }
        let matches = |entry: &Entry<O>| entry.track.id.as_ref().is_some_and(|id| ids.contains(id));
        let current_removed = self.current.as_ref().is_some_and(matches);
        if sift(
            &mut self.past,
            &mut self.current,
            &mut self.upcoming,
            &mut self.source,
            |entry| !matches(entry),
        ) {
            if current_removed {
                self.bump_generation();
            } else {
                self.bump_entries();
            }
            self.changed();
        }
        current_removed
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_none() && self.upcoming.is_empty()
    }

    pub fn has_next(&self) -> bool {
        !self.upcoming.is_empty()
    }

    /// Whether the track `next` would hand back is a radio suggestion rather than one the queue
    /// was started with.
    pub fn next_is_suggested(&self) -> bool {
        self.upcoming
            .front()
            .is_some_and(|entry| entry.kind == QueueKind::Suggested)
    }

    /// The kind of the first playable upcoming song, if any.
    pub fn next_playable_kind(&self) -> Option<QueueKind> {
        self.upcoming
            .iter()
            .find(|entry| entry.track.playable)
            .map(|entry| entry.kind)
    }

    pub fn has_previous(&self) -> bool {
        !self.past.is_empty()
    }

    /// The station keeping the queue going, while the provider has more of it.
    pub fn station(&self) -> Option<&Station<O>> {
        self.station.as_ref()
    }

    /// Follows `station` from here on, which is the one the queue was started from. A queue that
    /// holds another collection by now stays as it is.
    pub fn follow(&mut self, station: Station<O>) {
        if self.context_origin().or_else(|| self.origin()) != Some(&station.origin) {
            return;
        }
        if self.station.as_ref() == Some(&station) {
            return;
        }
        self.station = Some(station);
        self.changed();
    }

    /// Advances the followed station from `asked` to `next`, or lets go of it when `next` is
    /// `None`. Returns `false` if the queue no longer follows `asked`, so a late refill never
    /// overwrites or resurrects a detached station, while an active station still progresses even
    /// if the collection origin changed underneath it.
    pub fn advance_station(&mut self, asked: &Station<O>, next: Option<Station<O>>) -> bool {
        if self.station.as_ref() != Some(asked) {
            return false;
        }
        match next {
            Some(next) => {
                if self.station.as_ref() != Some(&next) {
                    self.station = Some(next);
                    self.changed();
                }
            }
            None => {
                self.end_station();
                self.changed();
            }
        }
        true
    }

    /// Drops any station the queue follows and invalidates earlier Clear Undo station snapshots.
    fn end_station(&mut self) -> bool {
        self.station_era = self.station_era.wrapping_add(1);
        self.station.take().is_some()
    }

    /// Lets go of the station keeping the queue going so no further stretch is fetched.
    pub fn leave_station(&mut self) {
        if self.end_station() {
            self.changed();
        }
    }

    /// Whether [`Order::clear_upcoming`] has a song to drop or a station to let go of.
    pub fn can_clear(&self) -> bool {
        self.station.is_some()
            || self
                .upcoming
                .iter()
                .any(|entry| entry.kind != QueueKind::Suggested)
    }

    /// Drops everything queued and lets go of the station that would fill the queue again,
    /// keeping the radio suggestions. Answers what it dropped so the owner can offer to put it
    /// back.
    pub fn clear_upcoming(&mut self) -> Taken<O> {
        let mut songs = Vec::new();
        let mut kept = 0;
        let batch = self.suggested;
        let generation = self.rebuild;
        let mixed = self.mixed;
        let playing = self.current_uid().map(str::to_owned);
        self.upcoming.retain(|entry| {
            if entry.kind == QueueKind::Suggested {
                kept += 1;
                return true;
            }
            songs.push(Removed {
                entry: entry.clone(),
                index: kept,
                batch,
                generation,
                played: false,
                mixed,
                playing: playing.clone(),
            });
            false
        });
        let station = self.station.take().map(|station| TakenStation {
            station,
            era: self.station_era,
        });
        self.bump_entries();
        self.bump_station_generation();
        if !songs.is_empty() || station.is_some() {
            self.changed();
        }
        Taken { songs, station }
    }

    /// Whether the play order differs from the collection's, which is what Reset undoes. A
    /// finished queue answers false, since nothing is playing that Reset could keep.
    pub fn reordered(&self) -> bool {
        if self.current.is_none() || self.source.is_empty() {
            return false;
        }
        // what is still to come has to be the rest of the collection, exactly
        let Some(end) = self.source.len().checked_sub(self.upcoming.len()) else {
            return true;
        };
        if !in_order(self.upcoming.iter(), &self.source[end..]) {
            return true;
        }
        // what was heard has to run in the collection's order up to where the rest begins
        let Some(missing) = self.history_gap() else {
            return true;
        };
        if missing + self.heard().count() != end {
            return true;
        }
        // and lack only what the history cap or a restart left out of it
        match self.dropped {
            Some(dropped) => missing > dropped,
            // unknown, as a listen together host's, the history may have been kept short
            // anywhere but at its very start
            None => missing == end && end > 0,
        }
    }

    /// The history and the song playing when it stands in the collection, oldest first.
    fn heard(&self) -> impl Iterator<Item = &Entry<O>> {
        let current = self.current.as_ref().filter(|_| self.place().is_some());
        self.past.iter().chain(current)
    }

    /// How many of the collection's songs come before the history, when the history is a run of
    /// the collection in its own order, so the songs it lacks are only ones before it. With no
    /// history, the run ends where what is still to come begins.
    fn history_gap(&self) -> Option<usize> {
        let at = |entry: &Entry<O>| {
            self.source
                .iter()
                .position(|known| known.uid == entry.source_uid())
        };
        let heard: Vec<&Entry<O>> = self.heard().collect();
        let end = match heard.last() {
            Some(last) => at(last)? + 1,
            None => self.upcoming.front().and_then(at).unwrap_or(0),
        };
        let start = end.checked_sub(heard.len())?;
        in_order(heard.into_iter(), &self.source[start..end]).then_some(start)
    }

    /// Puts the collection back in its own order and drops what was queued by hand or
    /// suggested. The playing song stays current even when the collection lacks it.
    pub fn reset(&mut self) -> Option<Track> {
        if self.source.is_empty() {
            return None;
        }

        let source = self.source.clone();
        let playing = self.play_uid().map(str::to_owned);
        let track = match self.place() {
            Some(index) => self.fill(source, index),
            None if self.current.is_some() => self.fill_around(source),
            None => self.fill(source, 0),
        };
        // a replay playing comes back as the collection's own row, still the same play
        if let (Some(playing), Some(current)) = (playing, self.current.as_ref())
            && playing != current.uid
        {
            self.carried = Some((current.uid.clone(), playing));
        }
        track
    }

    /// Plays the track at `index` and queues the collection from `origin`, leaving out preview slots.
    pub fn start(&mut self, tracks: Vec<Track>, index: usize, origin: Option<O>) -> Option<Track> {
        let included = |track: &Track| track.playable || track.id.is_some();
        if !included(tracks.get(index)?) {
            return None;
        }
        let index = tracks[..index]
            .iter()
            .filter(|track| included(track))
            .count();
        let tracks = tracks.into_iter().filter(included);
        self.consumed.clear();
        self.end_station();
        // a new collection replaces the queue, where Reset and a repeat rebuild the same one
        self.replaced = self.replaced.wrapping_add(1);
        self.fill(tagged(tracks, origin, QueueKind::Context).collect(), index)
    }

    /// Rebuilds play order while retaining only collection entries for reset and unshuffle.
    fn fill(&mut self, entries: Vec<Entry<O>>, index: usize) -> Option<Track> {
        if index >= entries.len() {
            return None;
        }

        self.source = source_of(entries.iter().cloned());
        let mut past = entries;
        self.upcoming = past.split_off(index + 1).into();
        self.suggested += 1;
        self.rebuild += 1;
        for entry in &mut self.upcoming {
            entry.regenerated = self.rebuild;
        }
        self.current = past.pop();
        let listening =
            crate::live::ListenMode::of(self.current.as_ref().map(|entry| entry.track.as_ref()));
        if self.shuffle() && listening.reorders() {
            self.reorder();
            past.clear();
        }
        self.past = past;
        self.dropped = Some(0);
        self.bump_generation();
        self.changed();
        self.current().cloned()
    }

    /// Rebuilds the collection order around a current song the collection does not hold, such
    /// as one queued by hand. The collection picks up after the last of its songs that played.
    fn fill_around(&mut self, source: Vec<Entry<O>>) -> Option<Track> {
        let played: HashSet<&str> = self.past.iter().map(Entry::source_uid).collect();
        let split = source
            .iter()
            .rposition(|entry| played.contains(entry.uid.as_str()))
            .map_or(0, |index| index + 1);
        let mut past = source;
        self.upcoming = past.split_off(split).into();
        self.suggested += 1;
        self.rebuild += 1;
        for entry in &mut self.upcoming {
            entry.regenerated = self.rebuild;
        }
        if self.shuffle() {
            self.reorder();
            past.clear();
        }
        self.past = past;
        self.dropped = Some(0);
        self.bump_generation();
        self.changed();
        self.current().cloned()
    }

    /// Applies a remote queue window while keeping the current entry and playback position.
    /// `reach` says how much of this queue the window stands for, so what lies beyond it stays.
    /// The suggestions are reported like any other song, so one the window no longer names is
    /// gone like any other too.
    pub fn replace_remote(
        &mut self,
        past: Vec<(Track, QueuedTrack)>,
        current: Option<QueuedTrack>,
        upcoming: Vec<(Track, QueuedTrack)>,
        reach: Reach,
    ) {
        let origin = self.origin().or_else(|| self.context_origin()).cloned();
        let old_past = std::mem::take(&mut self.past);
        let old_upcoming: Vec<_> = self.upcoming.drain(..).collect();
        let (earlier, left_past, mut known, left_upcoming, beyond) = match reach {
            Reach::Reported {
                past: shown_past,
                upcoming: shown_upcoming,
            } => {
                let mut seen_past = old_past;
                let earlier = seen_past
                    .drain(..seen_start(&seen_past, shown_past))
                    .collect();
                let mut seen_upcoming = old_upcoming;
                let beyond = seen_upcoming.split_off(seen_end(&seen_upcoming, shown_upcoming));
                // what the report left out, such as a local file, stays where it was
                let (left_past, seen_past): (Vec<_>, Vec<_>) =
                    seen_past.into_iter().partition(|entry| !reported(entry));
                let (left_upcoming, seen_upcoming): (Vec<_>, Vec<_>) = seen_upcoming
                    .into_iter()
                    .partition(|entry| !reported_ahead(entry));
                let known: Vec<_> = seen_past.into_iter().chain(seen_upcoming).collect();
                (earlier, left_past, known, left_upcoming, beyond)
            }
            // the collection loaded for a handover may hold the window's history ahead, as it
            // does when it was shuffled, so both halves are looked for across all of it
            Reach::Handed => {
                let split = old_past.len();
                let pool: Vec<_> = old_past.into_iter().chain(old_upcoming).collect();
                let named = named(&pool, past.iter().chain(&upcoming).map(|(track, _)| track));
                let mut known = Vec::new();
                let mut earlier = Vec::new();
                let mut beyond = Vec::new();
                for (index, (entry, named)) in pool.into_iter().zip(named).enumerate() {
                    match (named, index < split) {
                        (true, _) => known.push(entry),
                        (false, true) => earlier.push(entry),
                        (false, false) => beyond.push(entry),
                    }
                }
                (earlier, Vec::new(), known, Vec::new(), beyond)
            }
        };
        // Match exact row UIDs before falling back to track IDs for providers that omit them.
        let past_len = past.len();
        let items: Vec<_> = past.into_iter().chain(upcoming).collect();
        let mut matched: Vec<Option<Entry<O>>> = vec![None; items.len()];
        for (slot, (track, listed)) in matched.iter_mut().zip(&items) {
            if !listed.uid.is_empty()
                && let Some(index) = known
                    .iter()
                    .position(|entry| entry.uid == listed.uid && entry.track.id == track.id)
            {
                *slot = Some(known.remove(index));
            }
        }
        for (slot, (track, _)) in matched.iter_mut().zip(&items) {
            if slot.is_none()
                && let Some(index) = known.iter().position(|entry| entry.track.id == track.id)
            {
                *slot = Some(known.remove(index));
            }
        }
        let mut entries: Vec<_> = items
            .into_iter()
            .zip(matched)
            .map(|((track, listed), before)| {
                let kind = QueueKind::of(&listed);
                let from = match kind {
                    QueueKind::Queued => None,
                    QueueKind::Context => origin.clone(),
                    // a suggestion keeps the radio it came from, which the collection that
                    // plays is not
                    QueueKind::Suggested => before
                        .as_ref()
                        .filter(|before| before.kind == QueueKind::Suggested)
                        .and_then(|before| before.origin.clone())
                        .or_else(|| origin.clone()),
                };
                let manual = kind == QueueKind::Queued
                    || before.as_ref().is_some_and(|before| before.manual);
                let (uid, replay_of, source_id, regenerated) = match before {
                    Some(before) => (
                        before.uid,
                        before.replay_of,
                        before.source_id,
                        before.regenerated,
                    ),
                    None => (queue_uid(), None, None, 0),
                };
                Entry {
                    replay_of,
                    source_id,
                    regenerated,
                    manual,
                    recommended: listed.recommended,
                    ..Entry::with_uid(uid, track, from, kind)
                }
            })
            .collect();
        let window: Vec<_> = entries.split_off(past_len);
        // a host's history says nothing of what it left out
        self.dropped = None;
        self.past = earlier
            .into_iter()
            .chain(left_past)
            .chain(entries)
            .collect();
        self.upcoming = window
            .into_iter()
            .chain(left_upcoming)
            .chain(beyond)
            .collect();
        if let Some(entry) = self.current.as_mut() {
            entry.kind = current.as_ref().map_or(QueueKind::Context, QueueKind::of);
            entry.manual |= entry.kind == QueueKind::Queued;
            entry.recommended = current.is_some_and(|listed| listed.recommended);
        }
        // only the collection's own songs belong in its order, or a shuffle would deal a queued,
        // a suggested or a recommended one in a second time
        let apart: HashSet<String> = self
            .past
            .iter()
            .chain(&self.current)
            .chain(&self.upcoming)
            .filter(|entry| entry.kind != QueueKind::Context || entry.recommended)
            .map(|entry| entry.source_uid().to_owned())
            .collect();
        self.source.retain(|entry| !apart.contains(&entry.uid));
        for entry in self
            .past
            .iter_mut()
            .chain(self.current.as_mut())
            .chain(self.upcoming.iter_mut())
            .filter(|entry| entry.kind == QueueKind::Queued)
        {
            entry.detach_from_source();
        }
        self.suggested += 1;
        self.replaced = self.replaced.wrapping_add(1);
        match reach {
            Reach::Handed => {
                self.end_station();
            }
            Reach::Reported { .. } => {
                self.station_era = self.station_era.wrapping_add(1);
            }
        }
        self.bump_generation();
        self.changed();
    }

    /// The upcoming tracks the listener or a collection put there, without the suggestions and
    /// without smart shuffle's recommendations, which this app picked itself too.
    pub fn chosen_upcoming(&self) -> impl Iterator<Item = &Track> {
        self.upcoming
            .iter()
            .filter(|entry| entry.kind != QueueKind::Suggested && !entry.pick())
            .map(|entry| entry.track.as_ref())
    }

    /// What a listen-together session sees of the upcoming tracks, in play order: every one queued by hand
    /// and the next `window` of the collection's, each with whether it was queued by hand. Local
    /// files, suggestions and smart shuffle's recommendations are never shared.
    pub fn shared_upcoming(&self, window: usize) -> impl Iterator<Item = (&Track, bool)> {
        self.shared_upcoming_rows(window)
            .map(|(_, track, queued)| (track, queued))
    }

    /// [`Self::shared_upcoming`] with the uid of each row, so a session can take out one row
    /// without naming its song, which a collection or another hand-queued row may hold too. One
    /// of smart shuffle's recommendations is never shared either, whatever let it get ahead: it
    /// was picked for the listener alone.
    pub fn shared_upcoming_rows(
        &self,
        window: usize,
    ) -> impl Iterator<Item = (&str, &Track, bool)> {
        let mut left = window;
        self.upcoming
            .iter()
            .filter(|entry| {
                entry.kind != QueueKind::Suggested && !entry.is_local() && !entry.pick()
            })
            .filter(move |entry| match entry.kind {
                QueueKind::Queued => true,
                _ if left == 0 => false,
                _ => {
                    left -= 1;
                    true
                }
            })
            .map(|entry| {
                (
                    entry.uid.as_str(),
                    entry.track.as_ref(),
                    entry.kind == QueueKind::Queued,
                )
            })
    }

    /// Drops the upcoming rows whose uid `rows` names and nothing else, so every other row, its
    /// kind, origin and place kept, stays as it was.
    pub fn remove_upcoming_rows(&mut self, rows: &HashSet<&str>) {
        let before = self.upcoming.len();
        self.upcoming
            .retain(|entry| !rows.contains(entry.uid.as_str()));
        if before != self.upcoming.len() {
            self.bump_entries();
            self.changed();
        }
    }

    /// Makes `tracks` what plays after the current track, as a listen-together session shares it, each
    /// with whether it was queued by hand. The session only sees the start of the collection, so
    /// the songs here past the last one it names play on after them. Local files and suggestions
    /// are never shared, so the ones here stay last.
    pub fn share_upcoming(&mut self, tracks: Vec<(Track, bool)>) {
        let origin = self.origin().cloned();
        let last = tracks
            .iter()
            .rev()
            .find(|(_, queued)| !queued)
            .and_then(|(track, _)| track.id.clone());
        let mut beyond = last.is_none();
        let mut tail = Vec::new();
        let mut kept = Vec::new();
        for entry in self.upcoming.drain(..) {
            if entry.kind == QueueKind::Suggested || entry.is_local() {
                kept.push(entry);
                continue;
            }
            let named = last.is_some() && entry.id() == last.as_ref();
            if beyond && entry.kind == QueueKind::Context {
                tail.push(entry);
            }
            beyond |= named;
        }
        let shared = tracks.into_iter().map(|(track, queued)| {
            let kind = match queued {
                true => QueueKind::Queued,
                false => QueueKind::Context,
            };
            Entry::new(track, origin.clone(), kind)
        });
        self.upcoming = shared.chain(tail).chain(kept).collect();
        self.suggested += 1;
        self.replaced = self.replaced.wrapping_add(1);
        self.station_era = self.station_era.wrapping_add(1);
        self.bump_generation();
        self.changed();
    }

    /// Where the first upcoming occurrence of the track `id` sits, for a listen-together session moving on
    /// to a track this queue already has.
    pub fn upcoming_index(&self, id: &TrackId) -> Option<usize> {
        self.upcoming
            .iter()
            .position(|entry| entry.id() == Some(id))
    }

    /// Inserts hand-queued tracks at `placement`, keeping their order and provenance.
    pub fn insert(
        &mut self,
        tracks: impl IntoIterator<Item = Track>,
        origin: Option<O>,
        placement: QueuePlacement,
    ) {
        let (at, kind) = match placement {
            QueuePlacement::Next => (0, QueueKind::Queued),
            QueuePlacement::End => (self.manual_end(), QueueKind::Queued),
            // what plays once the collection has run out is not part of the hand-queued run
            QueuePlacement::Last => (self.context_end(), QueueKind::Context),
            QueuePlacement::Gap(gap) => {
                // a song dropped among the suggestions lands at the end of the queue instead
                let at = gap.min(self.context_end());
                let kind = match joins_manual(self.upcoming.iter(), at) {
                    true => QueueKind::Queued,
                    false => QueueKind::Context,
                };
                (at, kind)
            }
        };
        let entries = tagged(tracks, origin, kind).map(|mut entry| {
            entry.manual = true;
            entry
        });
        self.insert_entries(at, entries);
        self.changed();
    }

    /// The gap right after the hand-queued run, where Add to queue puts a song. Hand-queued
    /// songs only ever sit in that run, which songs replayed from the history may precede.
    pub fn manual_end(&self) -> usize {
        self.upcoming
            .iter()
            .rposition(|entry| entry.kind == QueueKind::Queued)
            .map_or(0, |at| at + 1)
    }

    /// Adds the next stretch of the station the queue was started from, both to the source and
    /// after what is queued.
    pub fn extend_context(&mut self, tracks: Vec<Track>, origin: O) {
        let at = self.context_end();
        let entries: Vec<Entry<O>> = tagged(tracks, Some(origin), QueueKind::Context).collect();
        self.source.extend(entries.iter().cloned());
        self.insert_entries(at, entries);
        self.changed();
    }

    /// Whether smart shuffle needs more recommendations: the ones ahead reach fewer than
    /// [`SMART_REACH`] songs, and enough of the collection follows them to take another. None
    /// are wanted while mixing waits for an Undo on offer.
    pub fn wants_recommendations(&self) -> bool {
        self.mixes()
            && !self.paused
            && self.mixed_end() < SMART_REACH
            && self.unmixed() >= SMART_SPACING
    }

    /// Mixes `tracks` into what is ahead as smart shuffle's recommendations from `origin`, one
    /// after every [`SMART_SPACING`] of the collection's songs, carrying on after the ones mixed
    /// in before, and says how many went in. Only an order that mixes takes them, and none while
    /// mixing waits for an Undo on offer. What does not fit before the suggestions is dropped. A song that cannot play, one the order holds
    /// already, played, playing or ahead, and one the collection has are no recommendation for
    /// it, so no song is ever ahead twice by this. The collection's own order stays as it is.
    pub fn recommend(&mut self, tracks: Vec<Track>, origin: O) -> usize {
        if !self.mixes() || self.paused {
            return 0;
        }
        let mut held = self.ids();
        held.extend(self.source.iter().filter_map(|entry| entry.id().cloned()));
        let mut tracks = tracks.into_iter().filter(|track| {
            track.playable && track.id.as_ref().is_some_and(|id| held.insert(id.clone()))
        });
        let mut at = self.mixed_end();
        let mut end = self.context_end();
        let mut counted = 0;
        let mut mixed = 0;
        let known: HashSet<&str> = self.source.iter().map(|entry| entry.uid.as_str()).collect();
        while at < end {
            let song = spaces(&known, &self.upcoming[at]);
            at += 1;
            if !song {
                continue;
            }
            counted += 1;
            if counted < SMART_SPACING {
                continue;
            }
            counted = 0;
            let Some(track) = tracks.next() else {
                break;
            };
            let mut entry = Entry::new(track, Some(origin.clone()), QueueKind::Context);
            entry.recommended = true;
            self.upcoming.insert(at, entry);
            at += 1;
            end += 1;
            mixed += 1;
        }
        if mixed > 0 {
            self.mixed = self.mixed.wrapping_add(1);
            self.changed();
        }
        mixed
    }

    /// How many of the collection's songs are ahead after the last recommendation smart shuffle
    /// mixed in, which is how far its recommendations still have to reach. Songs added by hand
    /// are not the collection's and unavailable ones are skipped, so neither counts.
    fn unmixed(&self) -> usize {
        let known: HashSet<&str> = self.source.iter().map(|entry| entry.uid.as_str()).collect();
        self.upcoming
            .range(self.mixed_end()..self.context_end())
            .filter(|entry| spaces(&known, entry))
            .count()
    }

    /// The gap right after the last recommendation ahead, or the start when there is none, which
    /// says how far ahead smart shuffle's recommendations reach.
    fn mixed_end(&self) -> usize {
        self.upcoming
            .iter()
            .rposition(Entry::pick)
            .map_or(0, |at| at + 1)
    }

    /// Inserts `entries` at `at`, keeping their order.
    fn insert_entries(&mut self, at: usize, entries: impl IntoIterator<Item = Entry<O>>) {
        let entries: Vec<Entry<O>> = entries.into_iter().collect();
        if entries.is_empty() {
            return;
        }
        let at = at.min(self.upcoming.len());
        self.upcoming.reserve(entries.len());
        if at == self.upcoming.len() {
            self.upcoming.extend(entries);
        } else if at <= self.upcoming.len() - at {
            let head: Vec<Entry<O>> = self.upcoming.drain(..at).collect();
            for entry in entries.into_iter().rev() {
                self.upcoming.push_front(entry);
            }
            for entry in head.into_iter().rev() {
                self.upcoming.push_front(entry);
            }
        } else {
            let mut tail = self.upcoming.split_off(at);
            self.upcoming.extend(entries);
            self.upcoming.append(&mut tail);
        }
    }

    /// The gap before trailing recommendations, even after earlier recommendations were replayed.
    fn context_end(&self) -> usize {
        self.upcoming
            .iter()
            .rposition(|entry| entry.kind != QueueKind::Suggested)
            .map_or(0, |at| at + 1)
    }

    /// Moves a song to `gap`. Landing inside or right after the hand-queued run joins it and
    /// leaving that run leaves it, and a suggestion dragged ahead of the queue's end becomes part
    /// of the queue, so the next radio refill keeps it.
    pub fn move_upcoming_to_gap(&mut self, from: usize, gap: usize) {
        // only a suggestion moves among the suggestions, anything else stops at the queue's end
        let gap = match self.upcoming.get(from).map(|entry| entry.kind) {
            Some(QueueKind::Suggested) | None => gap,
            Some(_) => gap.min(self.context_end()),
        };
        let to = gap_target(from, gap, self.upcoming.len());
        if !move_item(&mut self.upcoming, from, to) {
            return;
        }
        let others = self
            .upcoming
            .iter()
            .enumerate()
            .filter(|(at, _)| *at != to)
            .map(|(_, entry)| entry);
        let joins = joins_manual(others, to);
        let in_body = self
            .upcoming
            .iter()
            .skip(to + 1)
            .any(|entry| entry.kind != QueueKind::Suggested);
        if let Some(entry) = self.upcoming.get_mut(to) {
            let promoted = joins || (entry.kind == QueueKind::Suggested && in_body);
            entry.kind = match (joins, entry.kind) {
                (true, _) => QueueKind::Queued,
                (false, QueueKind::Queued) => QueueKind::Context,
                (false, QueueKind::Suggested) if in_body => QueueKind::Context,
                (false, kind) => kind,
            };
            entry.manual |= promoted;
            // a hand-queued song is no longer the collection's, or a reshuffle would bring it
            // back from the collection a second time; sever any source link without changing its
            // row uid so repeat all and saves keep it distinct from coexisting replays
            if entry.kind == QueueKind::Queued {
                self.source.retain(|kept| kept.uid != entry.source_uid());
                entry.detach_from_source();
            }
        }
        self.changed();
    }

    /// Moves the songs at `rows` together to `gap`, keeping their order, under the rules of one
    /// move: a run landing inside or right after the hand-queued run joins it, one dragged out of
    /// it leaves it, and suggestions dragged ahead of the queue's end become part of the queue. A
    /// run holding anything but suggestions stops at the queue's end.
    pub fn move_upcoming_to_gap_many(&mut self, rows: &[usize], gap: usize) {
        let mut rows = rows.to_vec();
        rows.retain(|&row| row < self.upcoming.len());
        rows.sort_unstable();
        rows.dedup();
        if rows.is_empty() {
            return;
        }
        let suggestions = rows
            .iter()
            .all(|&row| self.upcoming[row].kind == QueueKind::Suggested);
        let gap = match suggestions {
            true => gap,
            false => gap.min(self.context_end()),
        };
        let gap = gap.min(self.upcoming.len());
        let at = gap - rows.iter().filter(|&&row| row < gap).count();
        if rows.iter().copied().eq(at..at + rows.len()) {
            return;
        }
        let moved: Vec<Entry<O>> = rows
            .iter()
            .rev()
            .filter_map(|&row| self.upcoming.remove(row))
            .collect();
        for (offset, entry) in moved.into_iter().rev().enumerate() {
            self.upcoming.insert(at + offset, entry);
        }
        let run = at..at + rows.len();
        // the run lands in one gap, so the rows around that gap decide its kind for all of it,
        // as they do for a single move
        let others = self
            .upcoming
            .iter()
            .enumerate()
            .filter(|(index, _)| !run.contains(index))
            .map(|(_, entry)| entry);
        let joins = joins_manual(others, at);
        for position in run {
            let in_body = self
                .upcoming
                .iter()
                .skip(position + 1)
                .any(|entry| entry.kind != QueueKind::Suggested);
            let Some(entry) = self.upcoming.get_mut(position) else {
                continue;
            };
            let promoted = joins || (entry.kind == QueueKind::Suggested && in_body);
            entry.kind = match (joins, entry.kind) {
                (true, _) => QueueKind::Queued,
                (false, QueueKind::Queued) => QueueKind::Context,
                (false, QueueKind::Suggested) if in_body => QueueKind::Context,
                (false, kind) => kind,
            };
            entry.manual |= promoted;
            // as for a single move, a hand-queued song leaves the collection so a reshuffle
            // never brings it back a second time
            if entry.kind == QueueKind::Queued {
                self.source.retain(|kept| kept.uid != entry.source_uid());
                entry.detach_from_source();
            }
        }
        self.changed();
    }

    /// Removes a played or upcoming song or suggestion and answers it with its position, for
    /// Undo. The current song cannot be removed this way.
    pub fn remove(&mut self, position: QueuePosition) -> Option<Removed<O>> {
        let (entry, index, played) = match position {
            QueuePosition::Past(index) if index < self.past.len() => {
                (self.past.remove(index), index, true)
            }
            QueuePosition::Upcoming(index) => (self.upcoming.remove(index)?, index, false),
            QueuePosition::Past(_) | QueuePosition::Current => return None,
        };
        self.bump_entries();
        self.changed();
        Some(Removed {
            entry,
            index,
            batch: self.suggested,
            generation: self.rebuild,
            played,
            mixed: self.mixed,
            playing: self.current_uid().map(str::to_owned),
        })
    }

    /// Whether Undo puts the recommendation `taken` back, asked of the order as it stands: it
    /// mixes, it has not been laid out afresh since the removal, nothing was mixed in since,
    /// which mixing waiting for the Undo already rules out and this guards, the row that played
    /// then still plays, and its song is
    /// neither playing nor ahead in any way, as a recommendation, a suggestion, a song queued by
    /// hand or one of the collection.
    ///
    /// Once the queue has moved on, an old index no longer says where the recommendation stood
    /// among the collection's songs, so it could land beside another one. An Undo that late
    /// loses only a recommendation, and smart shuffle mixes another in.
    fn takes_back(&self, taken: &Removed<O>) -> bool {
        let held = |entry: &Entry<O>| entry.id() == taken.entry.id();
        self.mixes()
            && taken.generation == self.rebuild
            && taken.mixed == self.mixed
            && taken.playing.as_deref() == self.current_uid()
            && !self.current.iter().chain(self.upcoming.iter()).any(held)
    }

    /// Whether an upcoming removal can still be put back without duplicating an occurrence that
    /// was already consumed after it was removed.
    fn can_restore_upcoming(&self, taken: &Removed<O>, heard: &HashSet<&str>) -> bool {
        if taken.played
            || (taken.entry.kind == QueueKind::Suggested && taken.batch != self.suggested)
        {
            return false;
        }
        if taken.entry.pick() && !self.takes_back(taken) {
            return false;
        }
        let source_uid = taken.entry.source_uid();
        if self
            .consumed
            .get(source_uid)
            .is_some_and(|&regenerated| regenerated > taken.generation)
        {
            return false;
        }
        !heard.contains(taken.entry.uid.as_str())
    }

    /// Restores removals newest first, clamping positions to today's queue. Occurrences already
    /// played and recommendations from a replaced batch are not restored, and neither is one of
    /// smart shuffle's that [`Self::takes_back`] turns down. A song taken from the history goes
    /// back there unless the queue holds that occurrence again by then. A station detached by a
    /// clear is followed again unless the queue was replaced, finished, or already follows one.
    pub fn put_back(&mut self, removed: impl Into<Taken<O>>) {
        self.put_back_excluding(removed, |_| false);
    }

    /// Whether the detached station snapshot `taken` can still be reattached to this order.
    fn accepts_station(&self, taken: &TakenStation<O>) -> bool {
        self.station.is_none() && self.station_era == taken.era && self.current.is_some()
    }

    /// Whether the station snapshot in `taken` can still be reattached to this order.
    pub fn can_restore_station(&self, taken: &Taken<O>) -> bool {
        taken
            .station
            .as_ref()
            .is_some_and(|taken| self.accepts_station(taken))
    }

    /// Restores removals newest first while excluding upcoming entries that match `exclude`, and
    /// marking matching history entries as filtered so they cannot reappear in future playback.
    pub fn put_back_excluding(
        &mut self,
        removed: impl Into<Taken<O>>,
        exclude: impl Fn(QueueEntry<'_, O>) -> bool,
    ) {
        let Taken {
            songs: removed,
            station,
        } = removed.into();
        let before_upcoming = self.upcoming.len();
        let heard: HashSet<&str> = self
            .past
            .iter()
            .chain(&self.current)
            .map(|entry| entry.uid.as_str())
            .collect();
        // Prefer a later regeneration for each source, keeping distinct rows that already
        // coexisted. A history selection can line up both an original and its replay.
        let mut sources: HashMap<&str, (u64, u64)> = HashMap::with_capacity(removed.len());
        let mut restoring = HashSet::with_capacity(removed.len());
        let mut eligible = vec![false; removed.len()];
        for (taken, ok) in removed.iter().zip(&mut eligible).rev() {
            if !self.can_restore_upcoming(taken, &heard) || exclude(taken.entry.view()) {
                continue;
            }
            let source_uid = taken.entry.source_uid();
            if sources
                .get(source_uid)
                .is_some_and(|&(rebuilt, _)| rebuilt > taken.generation)
            {
                continue;
            }
            if !restoring.insert(taken.entry.uid.as_str()) {
                continue;
            }
            *ok = true;
            sources
                .entry(source_uid)
                .and_modify(|(rebuilt, removed_at)| {
                    *rebuilt = (*rebuilt).max(taken.entry.regenerated);
                    *removed_at = (*removed_at).min(taken.generation);
                })
                .or_insert((taken.entry.regenerated, taken.generation));
        }
        // Only a later rebuild of that source row can recreate a removed occurrence under a fresh
        // row UID; surviving coexisting rows keep their own UID alongside the restored entry.
        self.upcoming.retain(|entry| {
            !restoring.contains(entry.uid.as_str())
                && sources
                    .get(entry.source_uid())
                    .is_none_or(|&(_, removed_at)| entry.regenerated <= removed_at)
        });
        self.upcoming.reserve(restoring.len());
        let mut changed = self.upcoming.len() != before_upcoming;
        // a recommendation that stays out still stood in the queue when the rows taken out
        // before it were, so it holds its place until they are back and leaves again after
        let mut left_out = HashSet::new();
        for (
            Removed {
                mut entry,
                index,
                played,
                ..
            },
            ok,
        ) in removed.into_iter().zip(eligible).rev()
        {
            if played {
                if exclude(entry.view()) {
                    entry.filtered = true;
                }
                if self.position(&entry.uid).is_none() {
                    self.past.insert(index.min(self.past.len()), entry);
                    changed = true;
                }
                continue;
            }
            if !ok && !entry.pick() {
                continue;
            }
            if !ok {
                left_out.insert(entry.uid.clone());
            }
            changed |= ok;
            self.upcoming.insert(index.min(self.upcoming.len()), entry);
        }
        if !left_out.is_empty() {
            self.upcoming.retain(|entry| !left_out.contains(&entry.uid));
        }
        if let Some(taken) = station
            && self.accepts_station(&taken)
        {
            self.station = Some(taken.station);
            changed = true;
        }
        if changed {
            self.changed();
        }
    }

    /// Moves on to the next song and answers it, or nothing when the queue has run out.
    pub fn advance(&mut self) -> Option<Track> {
        let next = self.upcoming.pop_front()?;
        if next.kind == QueueKind::Suggested {
            self.end_station();
        }
        if let Some(played) = self.current.replace(next) {
            self.past.push(played);
        }
        self.changed();
        if let Some(current) = self.current.as_ref() {
            mark_consumed(
                &mut self.consumed,
                current.source_uid(),
                current.regenerated,
            );
        }
        self.current().cloned()
    }

    /// Ends a queue that has run out. Its last song moves to the queue history.
    pub fn finish(&mut self) {
        let station = self.end_station();
        let Some(last) = self.current.take() else {
            if station {
                self.bump_station_generation();
                self.changed();
            }
            return;
        };
        self.past.push(last);
        self.bump_station_generation();
        self.changed();
    }

    /// Entries eligible for [`Self::rewind`], in the order it replays them.
    fn rewind_entries(&self) -> impl Iterator<Item = &Entry<O>> {
        self.past
            .iter()
            .chain(self.current.as_ref())
            .chain(
                self.upcoming
                    .iter()
                    .filter(|entry| entry.kind != QueueKind::Suggested),
            )
            .filter(|entry| !entry.filtered && !entry.recommended)
    }

    /// Tracks eligible to play when [`Self::rewind`] restarts the queue, in rewind order.
    pub fn rewind_tracks(&self) -> impl Iterator<Item = &Track> {
        self.rewind_entries().map(|entry| entry.track.as_ref())
    }

    /// Starts the queue over from its first song, for repeat all. What was queued by hand joins
    /// the collection it played in, so the next loop has no stale hand-queued run. Smart
    /// shuffle's recommendations would be shuffled in as the collection's songs, so every one of
    /// them goes, played or not, and the next loop is mixed afresh.
    pub fn rewind(&mut self) -> Option<Track> {
        self.rewind_entries().next()?;
        self.drop_suggested();
        let mut entries = std::mem::take(&mut self.past);
        entries.extend(self.current.take());
        entries.extend(self.upcoming.drain(..));
        entries.retain(|entry| !entry.filtered && !entry.recommended);
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(entry.source_uid().to_owned()));
        let first_source = entries.first().map(|entry| entry.source_uid().to_owned());
        for entry in &mut entries {
            entry.replay_of = None;
            // A promoted row keeps its detached identity in the new cycle so removed replays
            // referencing its old row UID stay separate.
            if let Some(source_id) = entry.source_id.take() {
                entry.uid = source_id;
            }
            entry.kind = QueueKind::Context;
        }
        let result = self.fill(entries, 0);
        if let Some(current) = self.current.as_ref() {
            mark_consumed(&mut self.consumed, current.source_uid(), self.rebuild);
            if let Some(source_uid) = first_source
                && source_uid != current.source_uid()
            {
                mark_consumed(&mut self.consumed, &source_uid, self.rebuild);
            }
        }
        result
    }

    pub fn previous(&mut self) -> Option<Track> {
        let index = self.past.iter().rposition(|entry| entry.track.playable)?;
        self.select(QueuePosition::Past(index))
    }

    /// Selects a song in play order. Replaying history queues the interrupted songs first;
    /// selecting the collection preserves manual additions, while selecting a suggestion skips them.
    pub fn select(&mut self, position: QueuePosition) -> Option<Track> {
        match position {
            QueuePosition::Past(index) => {
                if !select_past(&mut self.past, &mut self.current, &mut self.upcoming, index) {
                    return None;
                }
                // The chosen history entry is explicit. Its former followers are not.
                self.upcoming.retain(|entry| !entry.filtered);
            }
            QueuePosition::Upcoming(index) => {
                let kind = self.upcoming.get(index)?.kind;
                let preserve = kind == QueueKind::Context;
                if kind == QueueKind::Suggested {
                    self.end_station();
                }
                let skipped_start = self.past.len() + usize::from(self.current.is_some());
                select_upcoming(
                    &mut self.past,
                    &mut self.current,
                    &mut self.upcoming,
                    index,
                    |entry| preserve && entry.kind == QueueKind::Queued,
                );
                for entry in self.current.iter().chain(&self.past[skipped_start..]) {
                    mark_consumed(&mut self.consumed, entry.source_uid(), entry.regenerated);
                }
            }
            _ => return None,
        }
        self.changed();
        self.current().cloned()
    }
}

/// Whether a song put at `at` joins the hand-queued run in `upcoming`: inside it or right after
/// it, or at the very top when there is no run.
fn joins_manual<'a, O: 'a>(upcoming: impl Iterator<Item = &'a Entry<O>>, at: usize) -> bool {
    let run = upcoming
        .enumerate()
        .filter(|(_, entry)| entry.kind == QueueKind::Queued)
        .fold(None, |run, (index, _)| match run {
            None => Some((index, index)),
            Some((first, _)) => Some((first, index)),
        });
    match run {
        Some((first, last)) => (first..=last + 1).contains(&at),
        None => at == 0,
    }
}

/// Whether a report to other devices carries `entry`, which it does for a provider song.
fn reported<O>(entry: &Entry<O>) -> bool {
    entry.id().is_some_and(|id| !id.is_local())
}

/// Whether a report to other devices carries `entry` as a song still ahead. One of smart
/// shuffle's recommendations is left out of what is ahead, as a file is.
fn reported_ahead<O>(entry: &Entry<O>) -> bool {
    reported(entry) && !entry.pick()
}

/// Where the last `shown` reported songs of `past` begin, the part of the history a report
/// carried.
fn seen_start<O>(past: &[Entry<O>], shown: usize) -> usize {
    let mut left = shown;
    for (index, entry) in past.iter().enumerate().rev() {
        if left == 0 {
            return index + 1;
        }
        left -= usize::from(reported(entry));
    }
    0
}

/// Where the first `shown` reported songs of `upcoming` end, the part of the queue a report
/// carried.
fn seen_end<O>(upcoming: &[Entry<O>], shown: usize) -> usize {
    let mut left = shown;
    for (index, entry) in upcoming.iter().enumerate() {
        if left == 0 {
            return index;
        }
        left -= usize::from(reported_ahead(entry));
    }
    upcoming.len()
}

/// Which of `entries` a remote window names, in their order. A song the window names twice
/// takes two occurrences.
fn named<'a, O>(entries: &[Entry<O>], window: impl Iterator<Item = &'a Track>) -> Vec<bool> {
    let mut wanted: HashMap<&TrackId, usize> = HashMap::new();
    for id in window.filter_map(|track| track.id.as_ref()) {
        *wanted.entry(id).or_default() += 1;
    }
    entries
        .iter()
        .map(|entry| {
            let Some(count) = entry.id().and_then(|id| wanted.get_mut(id)) else {
                return false;
            };
            let named = *count > 0;
            *count = count.saturating_sub(1);
            named
        })
        .collect()
}

/// Records the highest rebuild generation consumed for `source_uid`.
fn mark_consumed(consumed: &mut HashMap<String, u64>, source_uid: &str, regenerated: u64) {
    consumed
        .entry(source_uid.to_owned())
        .and_modify(|max| *max = (*max).max(regenerated))
        .or_insert(regenerated);
}

/// Makes a fresh identity for a newly queued occurrence, never for a change of position.
fn queue_uid() -> String {
    format!("musicat-{:016x}", fastrand::u64(..))
}

/// Excludes local files and stations from the provider's queue report while retaining
/// occurrence identities.
fn connect_entry<O>(entry: &Entry<O>) -> Option<QueuedTrack> {
    let id = entry.id()?.provider()?;
    Some(QueuedTrack {
        id: id.to_owned(),
        uid: entry.uid.clone(),
        queued: entry.kind == QueueKind::Queued,
        suggested: entry.kind == QueueKind::Suggested,
        recommended: entry.recommended,
        added_by: entry
            .track
            .meta
            .added_by
            .as_ref()
            .map(|person| person.id.clone()),
    })
}

/// Whether `entry` counts toward smart shuffle's spacing: a playable song of the collection,
/// whose occurrence ids are `known`. One that cannot play is skipped, so it spaces nothing.
fn spaces<O>(known: &HashSet<&str>, entry: &Entry<O>) -> bool {
    entry.track.playable && !entry.filtered && known.contains(entry.source_uid())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::Duration;

    use music::connect::Shuffle;
    use music::{ArtistRef, ItemId, Track, TrackId};

    use super::{
        Entry, gap_target, hydrate, in_order, local, move_item, record, restore, scramble,
        select_past, select_upcoming, sift, stub, trim,
    };

    fn track(id: &str) -> Track {
        Track {
            id: Some(TrackId::from(id)),
            name: id.to_owned(),
            playable: true,
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    #[test]
    fn a_filtered_listing_only_resumes_its_own_collection() {
        let mut order = super::Order::new(false);
        let favorites = [track("a"), track("a"), track("c")];
        order.start(vec![track("a"), track("b"), track("c")], 0, Some("album"));
        assert!(!order.matches_listing(favorites.iter()));
        order.start(favorites.to_vec(), 1, Some("album"));
        assert!(order.matches_listing(favorites.iter()));
        assert!(!order.matches_listing(favorites[1..].iter()));
        assert!(!order.matches_listing(favorites.iter().rev()));
    }

    /// An order taken back is the one held whole, past what a saved queue keeps, and reads as a
    /// change to whoever watches the one it replaces.
    #[test]
    fn an_order_taken_back_is_whole() {
        let mut order = super::Order::new(false);
        let tracks: Vec<Track> = (0..240).map(|n| track(&format!("t{n}"))).collect();
        order.start(tracks, 30, Some("album"));
        order.suggest(vec![track("s1"), track("s2")], "radio");
        let held = order.clone();
        order.empty();
        let (revision, generation) = (order.revision(), order.generation());
        order.take_back(held);
        assert_eq!(order.past().len(), 30);
        assert_eq!(order.current().unwrap().name, "t30");
        assert_eq!(order.upcoming().len(), 209 + 2);
        assert_eq!(order.similar().count(), 2);
        assert!(order.revision() != revision && order.generation() != generation);
    }

    #[test]
    fn automatic_queue_filter_preserves_manual_duplicate_after_restore_and_shuffle() {
        let mut order = super::Order::new(false);
        let mut video = track("clip");
        video.content_kind = music::ContentKind::Video;
        order.start(
            vec![video.clone(), video.clone(), track("audio")],
            0,
            Some("radio"),
        );
        order.insert([video], None, super::QueuePlacement::Next);
        let mut restored = super::Order::new(false);
        restored.revive(order.record("test").unwrap());
        restored.remove_matching(|entry| {
            !entry.manual && !crate::station::automatic(entry.track, false)
        });
        restored.set_shuffle(true);
        restored.set_shuffle(false);
        assert_eq!(
            restored.current().unwrap().content_kind,
            music::ContentKind::Video
        );
        assert_eq!(restored.upcoming().filter(|t| t.name == "clip").count(), 1);
        assert_eq!(restored.upcoming().filter(|t| t.name == "audio").count(), 1);
    }

    /// A collection's id can come to name something else, as the Liked Music of one connected
    /// channel does when another channel is connected. The songs queued from it go on playing
    /// in the order they were in, and stop being that collection's, live and as saved.
    #[test]
    fn a_forgotten_origin_leaves_its_songs_playing_as_nobodys() {
        let mut order = super::Order::new(false);
        order.start(vec![track("a"), track("b"), track("c")], 1, Some("liked"));
        order.insert([track("d")], Some("album"), super::QueuePlacement::End);
        let names = |order: &super::Order<&str>| {
            order
                .tracks()
                .map(|track| track.name.clone())
                .collect::<Vec<_>>()
        };
        let before = names(&order);
        let revision = order.revision();
        assert_eq!(order.origin(), Some(&"liked"));
        assert_eq!(order.context_origin(), Some(&"liked"));

        // nothing of another collection is touched
        assert!(!order.forget_origins(|origin| *origin == "radio"));
        assert_eq!(order.revision(), revision);

        assert!(order.forget_origins(|origin| *origin == "liked"));
        assert_eq!(order.origin(), None);
        assert_eq!(order.context_origin(), None);
        assert_eq!(names(&order), before);
        assert_eq!(order.current().map(|track| track.name.as_str()), Some("b"));
        assert_ne!(order.revision(), revision);
        // and a queue saved now names the collection nowhere
        let saved = order.record("provider").unwrap();
        assert_eq!(saved.origins, ["album"]);
        assert!(!order.forget_origins(|origin| *origin == "liked"));

        // a queue saved before the change forgets it the same way
        let mut order = super::Order::new(false);
        order.start(vec![track("a"), track("b"), track("c")], 1, Some("liked"));
        order.insert([track("d")], Some("album"), super::QueuePlacement::End);
        let mut saved = order.record("provider").unwrap();
        assert_eq!(saved.origins, ["liked", "album"]);
        assert!(saved.forget_origins(|origin| *origin == "liked"));
        assert_eq!(saved.origins, ["album"]);
        let mut revived = super::Order::new(false);
        revived.revive(saved.clone());
        assert_eq!(revived.origin(), None);
        assert_eq!(names(&revived), before);
        // the song queued from the album is still the album's
        let from_album = revived
            .upcoming
            .iter()
            .find(|entry| entry.track.name == "d")
            .and_then(|entry| entry.origin);
        assert_eq!(from_album, Some("album"));
        assert!(!saved.forget_origins(|origin| *origin == "liked"));
    }

    /// Taking out one hand-queued row keeps the collection whole, even when the row holds a
    /// song the collection holds too, and leaves the other copies where they were.
    #[test]
    fn removing_a_row_keeps_the_collection_and_other_copies() {
        let mut order = super::Order::new(false);
        order.start(vec![track("a"), track("b"), track("c")], 0, Some("album"));
        order.insert([track("c"), track("b")], None, super::QueuePlacement::End);
        let rows: Vec<(String, String, bool)> = order
            .shared_upcoming_rows(20)
            .map(|(uid, track, queued)| (uid.to_owned(), track.name.clone(), queued))
            .collect();
        let names = |order: &super::Order<&str>| {
            order
                .shared_upcoming(20)
                .map(|(track, queued)| (track.name.clone(), queued))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&order),
            [
                ("c".to_owned(), true),
                ("b".to_owned(), true),
                ("b".to_owned(), false),
                ("c".to_owned(), false)
            ]
        );
        let row = rows[1].0.as_str();
        order.remove_upcoming_rows(&[row].into_iter().collect());
        assert_eq!(
            names(&order),
            [
                ("c".to_owned(), true),
                ("b".to_owned(), false),
                ("c".to_owned(), false)
            ]
        );
        assert_eq!(order.origin(), Some(&"album"));
    }

    #[test]
    fn removing_a_song_keeps_the_source_entry_of_a_replay_now_playing() {
        let mut order = super::Order::<()>::new(true);
        order.source = vec![entry("a"), entry("b")];
        let mut replay = entry("a");
        replay.uid = "test-replay".to_owned();
        replay.replay_of = Some("test-a".to_owned());
        order.current = Some(replay);
        order.upcoming = VecDeque::from(vec![entry("b")]);

        order.remove_matching(|entry| entry.track.name == "a");

        assert_eq!(ids(&order.source.iter().cloned().collect()), ["a", "b"]);
    }

    #[test]
    fn refresh_keeps_an_unclassified_saved_entry_playable_as_saved() {
        let mut order = super::Order::new(false);
        order.start(vec![track("saved")], 0, Some("radio"));
        let mut fresh = track("saved");
        fresh.name = "renamed".to_owned();
        fresh.content_kind = music::ContentKind::Unknown;
        assert!(order.refresh(|_| Some(&fresh)));
        let current = order.current().unwrap();
        assert_eq!(current.name, "renamed");
        assert_eq!(current.content_kind, music::ContentKind::Unspecified);
        // the same answer again changes nothing, so no revision or redraw follows
        assert!(!order.refresh(|_| Some(&fresh)));
    }

    fn entry(id: &str) -> Entry<()> {
        Entry {
            uid: format!("test-{id}"),
            replay_of: None,
            source_id: None,
            regenerated: 0,
            track: Arc::new(track(id)),
            origin: None,
            kind: super::QueueKind::Context,
            manual: false,
            recommended: false,
            filtered: false,
            bare: false,
        }
    }

    fn ids(entries: &VecDeque<Entry<()>>) -> Vec<String> {
        entries
            .iter()
            .map(|entry| entry.track.name.clone())
            .collect::<Vec<_>>()
    }

    fn listing(count: usize) -> Vec<Entry<()>> {
        (0..count).map(|index| entry(&index.to_string())).collect()
    }

    #[test]
    fn scrambling_keeps_every_track() {
        let source = listing(20);
        let mut upcoming = VecDeque::new();

        scramble(&mut upcoming, &source, None, 1);

        let mut seen = ids(&upcoming);
        let mut expected = ids(&source.iter().cloned().collect());
        seen.sort();
        expected.sort();
        assert_eq!(seen, expected);
    }

    #[test]
    fn restoring_returns_the_source_order() {
        let source = listing(20);
        let mut upcoming: VecDeque<Entry<()>> = source.iter().cloned().collect();

        scramble(&mut upcoming, &source, None, 1);
        restore(&mut upcoming, &source, None, 2);

        assert_eq!(ids(&upcoming), ids(&source.iter().cloned().collect()));
    }

    #[test]
    fn restoring_puts_unknown_tracks_last() {
        let source = vec![entry("a"), entry("b"), entry("c")];
        let mut upcoming = VecDeque::from(vec![
            entry("queued-one"),
            entry("c"),
            entry("queued-two"),
            entry("a"),
        ]);

        restore(&mut upcoming, &source, None, 1);

        assert_eq!(ids(&upcoming), ["a", "b", "c", "queued-one", "queued-two"]);
    }

    #[test]
    fn restoring_keeps_both_copies_of_a_repeated_track() {
        let copy = |uid: &str| Entry {
            uid: uid.to_owned(),
            ..entry("a")
        };
        let source = vec![copy("first"), entry("b"), copy("second")];
        let mut upcoming = VecDeque::from(vec![copy("second"), copy("first"), entry("b")]);

        restore(&mut upcoming, &source, None, 1);

        let uids: Vec<_> = upcoming.iter().map(|entry| entry.uid.as_str()).collect();
        assert_eq!(uids, ["first", "test-b", "second"]);
    }

    #[test]
    fn restoring_continues_after_the_current_track() {
        let source = listing(12);
        let mut upcoming: VecDeque<Entry<()>> = source.iter().cloned().collect();

        scramble(&mut upcoming, &source, Some(&source[8]), 1);
        restore(&mut upcoming, &source, Some(&source[8]), 2);

        assert_eq!(ids(&upcoming), ids(&source[9..].iter().cloned().collect()));
    }

    #[test]
    fn spots_a_reordered_queue() {
        let source = [1, 2, 3, 4];

        assert!(in_order([1, 2, 3, 4].iter(), &source));
        assert!(!in_order([1, 3, 2, 4].iter(), &source));
        assert!(!in_order([1, 2, 3].iter(), &source));
        assert!(!in_order([1, 2, 3, 4, 5].iter(), &source));
    }

    #[test]
    fn moves_items_in_both_directions() {
        let mut items = VecDeque::from([1, 2, 3, 4]);

        assert!(move_item(&mut items, 0, 2));
        assert_eq!(items, [2, 3, 1, 4]);
        assert!(move_item(&mut items, 3, 1));
        assert_eq!(items, [2, 4, 3, 1]);
    }

    #[test]
    fn ignores_invalid_moves() {
        let mut items = VecDeque::from([1, 2, 3]);

        assert!(!move_item(&mut items, 1, 1));
        assert!(!move_item(&mut items, 3, 0));
        assert!(!move_item(&mut items, 0, 3));
        assert_eq!(items, [1, 2, 3]);
    }

    #[test]
    fn selecting_past_rebuilds_the_queue_from_that_track() {
        let mut past = vec![entry("1"), entry("2"), entry("3")];
        let mut current = Some(entry("4"));
        let mut queued = entry("5");
        queued.kind = super::QueueKind::Queued;
        let mut upcoming = VecDeque::from([queued, entry("6")]);

        assert!(select_past(&mut past, &mut current, &mut upcoming, 1));
        assert_eq!(past, [entry("1")]);
        assert_eq!(current, Some(entry("2")));
        assert_eq!(ids(&upcoming), ["3", "4", "5", "6"]);
        assert_eq!(
            upcoming.iter().map(|entry| entry.kind).collect::<Vec<_>>(),
            [
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Queued,
                super::QueueKind::Context
            ]
        );
    }

    #[test]
    fn selecting_invalid_past_track_keeps_the_queue() {
        let mut past = vec![1, 2];
        let mut current = Some(3);
        let mut upcoming = VecDeque::from([4, 5]);

        assert!(!select_past(&mut past, &mut current, &mut upcoming, 2));
        assert_eq!(past, [1, 2]);
        assert_eq!(current, Some(3));
        assert_eq!(upcoming, [4, 5]);
    }

    #[test]
    fn selecting_upcoming_moves_skipped_tracks_to_the_past() {
        let mut past = vec![1];
        let mut current = Some(2);
        let mut upcoming = VecDeque::from([3, 4, 5]);

        assert!(select_upcoming(
            &mut past,
            &mut current,
            &mut upcoming,
            1,
            |_| false
        ));
        assert_eq!(past, [1, 2, 3]);
        assert_eq!(current, Some(4));
        assert_eq!(upcoming, [5]);

        // Selecting collection playback keeps explicit additions available afterwards.
        let mut past = vec![1];
        let mut current = Some(2);
        let mut upcoming = VecDeque::from([3, 4, 5, 6]);
        assert!(select_upcoming(
            &mut past,
            &mut current,
            &mut upcoming,
            2,
            |entry| *entry == 3
        ));
        assert_eq!(past, [1, 2, 4]);
        assert_eq!(current, Some(5));
        assert_eq!(upcoming, [3, 6]);
    }

    #[test]
    fn selecting_invalid_upcoming_track_keeps_the_queue() {
        let mut past = vec![1];
        let mut current = Some(2);
        let mut upcoming = VecDeque::from([3, 4]);

        assert!(!select_upcoming(
            &mut past,
            &mut current,
            &mut upcoming,
            2,
            |_| false
        ));
        assert_eq!(past, [1]);
        assert_eq!(current, Some(2));
        assert_eq!(upcoming, [3, 4]);
    }

    #[test]
    fn converts_gaps_to_insertion_indices() {
        assert_eq!(gap_target(0, 3, 4), 2);
        assert_eq!(gap_target(0, 4, 4), 3);
        assert_eq!(gap_target(3, 1, 4), 1);
        assert_eq!(gap_target(2, 0, 4), 0);
        assert_eq!(gap_target(1, 1, 4), 1);
        assert_eq!(gap_target(1, 2, 4), 1);
        assert_eq!(gap_target(0, 10, 4), 3);
    }

    #[test]
    fn gap_moves_match_visual_positions() {
        let mut items = VecDeque::from([1, 2, 3, 4]);

        let to = gap_target(0, 3, items.len());
        assert!(move_item(&mut items, 0, to));
        assert_eq!(items, [2, 3, 1, 4]);

        let to = gap_target(3, 0, items.len());
        assert!(move_item(&mut items, 3, to));
        assert_eq!(items, [4, 2, 3, 1]);

        let to = gap_target(1, 2, items.len());
        assert!(!move_item(&mut items, 1, to));
        assert_eq!(items, [4, 2, 3, 1]);
    }

    #[test]
    fn a_saved_track_keeps_what_the_player_bar_shows() {
        let mut source = track("abc");
        source.artists = "One, Two".into();
        source.artist_refs = Arc::from([
            ArtistRef {
                name: "One".to_owned(),
                id: Some(ItemId::provider("a1")),
                channel: false,
            },
            ArtistRef {
                name: "Two".to_owned(),
                id: None,
                channel: false,
            },
        ]);
        source.album = "Album".into();
        source.album_id = Some(ItemId::provider("al"));
        source.cover = Some("https://cover".into());
        source.explicit = true;

        let saved = stub(&source).expect("a track with an id");
        let json = serde_json::to_string(&saved).expect("a serializable stub");
        let restored = hydrate(serde_json::from_str(&json).expect("a readable stub"));

        assert_eq!(restored.id, source.id);
        assert_eq!(restored.name, source.name);
        assert_eq!(restored.artists, source.artists);
        assert_eq!(restored.artist_refs, source.artist_refs);
        assert_eq!(restored.album, source.album);
        assert_eq!(restored.album_id, source.album_id);
        assert_eq!(restored.cover, source.cover);
        assert_eq!(restored.duration, source.duration);
        assert!(restored.explicit);
        assert!(restored.playable);
    }

    #[test]
    fn a_saved_track_keeps_its_isrc() {
        let mut source = track("abc");
        source
            .meta
            .edit(|meta| meta.isrc = Some("USQW18300001".to_owned()));

        let saved = stub(&source).expect("a track with an id");
        let json = serde_json::to_string(&saved).expect("a serializable stub");
        let restored = hydrate(serde_json::from_str(&json).expect("a readable stub"));
        assert_eq!(restored.meta.isrc.as_deref(), Some("USQW18300001"));

        // a track without one writes no field, and a queue saved before the field reads as none
        let plain = stub(&track("abc")).expect("a track with an id");
        let json = serde_json::to_string(&plain).expect("a serializable stub");
        assert!(!json.contains("isrc"));
        let restored = hydrate(serde_json::from_str(&json).expect("a readable stub"));
        assert_eq!(restored.meta.isrc, None);
    }

    #[test]
    fn a_track_without_an_id_is_never_saved() {
        let mut orphan = track("abc");
        orphan.id = None;

        assert!(stub(&orphan).is_none());
    }

    #[test]
    fn a_record_caps_the_history_and_the_queue() {
        let past = listing(60);
        let mut upcoming = listing(300);
        upcoming[1].kind = super::QueueKind::Queued;
        let current = entry("now");

        let resume = record("spotify", &past, Some(&current), upcoming.iter(), &[]);

        assert_eq!(resume.provider, "spotify");
        assert_eq!(resume.position, 0.);
        assert_eq!(
            resume.current.map(|stub| stub.id),
            Some(TrackId::from("now"))
        );
        assert_eq!(resume.past.len(), 20);
        assert_eq!(
            resume
                .past
                .first()
                .map(|stub| stub.id.to_string())
                .as_deref(),
            Some("40")
        );
        assert_eq!(resume.upcoming.len(), 200);
        assert_eq!(resume.upcoming[0].kind, super::QueueKind::Context);
        assert_eq!(resume.upcoming[1].kind, super::QueueKind::Queued);
        assert_eq!(resume.manual, 0);
        assert_eq!(
            resume
                .upcoming
                .first()
                .map(|stub| stub.id.to_string())
                .as_deref(),
            Some("0")
        );
    }

    #[test]
    fn sifting_keeps_only_what_is_wanted() {
        let mut past = vec![1, 2, 3];
        let mut current = Some(4);
        let mut upcoming = VecDeque::from([5, 6]);
        let mut source = vec![1, 2, 3, 4, 5, 6];

        assert!(sift(
            &mut past,
            &mut current,
            &mut upcoming,
            &mut source,
            |item| item % 2 == 0
        ));
        assert_eq!(past, [2]);
        assert_eq!(current, Some(4));
        assert_eq!(upcoming, [6]);
        assert_eq!(source, [2, 4, 6]);
    }

    #[test]
    fn sifting_reports_an_untouched_queue() {
        let mut past = vec![1];
        let mut current = Some(2);
        let mut upcoming = VecDeque::from([3]);
        let mut source = vec![1, 2, 3];

        assert!(!sift(
            &mut past,
            &mut current,
            &mut upcoming,
            &mut source,
            |_| true
        ));
        assert_eq!(past, [1]);
        assert_eq!(current, Some(2));
        assert_eq!(upcoming, [3]);
    }

    #[test]
    fn signing_out_leaves_only_imported_tracks() {
        let imported = format!("{}song.flac", music::LOCAL_TRACK_PREFIX);
        let station = Track {
            id: Some(TrackId::Station("https://radio.example/old".into())),
            ..track("legacy station")
        };
        let mut past = vec![track("streamed"), station, track(&imported)];
        let mut current = Some(track("playing"));
        let mut upcoming = VecDeque::from([track("next"), track(&imported)]);
        let mut source = vec![track("streamed"), track(&imported)];

        assert!(sift(
            &mut past,
            &mut current,
            &mut upcoming,
            &mut source,
            local
        ));
        assert_eq!(past.len(), 1);
        assert!(current.is_none());
        assert_eq!(upcoming.len(), 1);
        assert_eq!(source.len(), 1);
        assert!(past.iter().chain(&source).all(local));
    }

    #[test]
    fn an_imported_track_outlives_the_session() {
        let imported = format!("{}song.flac", music::LOCAL_TRACK_PREFIX);
        let mut past = Vec::new();
        let mut current = Some(track(&imported));
        let mut upcoming = VecDeque::new();
        let mut source = Vec::new();

        assert!(!sift(
            &mut past,
            &mut current,
            &mut upcoming,
            &mut source,
            local
        ));
        assert!(current.is_some());
    }

    #[test]
    fn removed_history_comes_back_in_place() {
        let mut order = super::Order::<()>::new(false);
        let tracks = ["a", "b", "c", "d"].map(track).to_vec();
        order.start(tracks, 3, None);

        let first = order.remove(super::QueuePosition::Past(1)).unwrap();
        let second = order.remove(super::QueuePosition::Past(1)).unwrap();
        let names = |order: &super::Order<()>| {
            order
                .past()
                .map(|track| track.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&order), ["a"]);
        assert!(order.remove(super::QueuePosition::Past(1)).is_none());

        order.put_back(vec![first, second]);
        assert_eq!(names(&order), ["a", "b", "c"]);
        assert_eq!(order.current().unwrap().name, "d");
    }

    #[test]
    fn trimming_drops_the_oldest_history() {
        let mut past = vec![1, 2, 3, 4, 5];

        trim(&mut past, 3);
        assert_eq!(past, [3, 4, 5]);

        trim(&mut past, 3);
        assert_eq!(past, [3, 4, 5]);

        trim(&mut past, 0);
        assert!(past.is_empty());
    }

    #[test]
    fn a_playlist_from_the_queue_starts_at_the_song_playing_and_leaves_suggestions_out() {
        let mut order = super::Order::new(false);
        order.start(vec![track("a"), track("b"), track("c")], 1, Some(()));
        order.suggest(vec![track("similar")], ());

        let names: Vec<_> = order.lined_up().map(|track| track.name.clone()).collect();

        assert_eq!(names, ["b", "c"]);
    }

    #[test]
    fn a_saved_queue_drops_what_the_account_turned_down() {
        let stub = |id: &str| super::Stub {
            id: id.into(),
            ..Default::default()
        };
        let mut resume = super::Resume::<()> {
            position: 42.,
            past: vec![stub("gone"), stub("a")],
            current: Some(stub("gone")),
            upcoming: vec![stub("b"), stub("gone"), stub("b")],
            ..Default::default()
        };

        resume.keep(|id| id != "gone");

        let ids: Vec<String> = resume.ids().map(ToString::to_string).collect();
        assert_eq!(ids, ["a", "b", "b"]);
        assert!(resume.current.is_none());
        assert_eq!(resume.position, 0.);
    }

    #[test]
    fn emptying_drops_local_files_too() {
        let mut order = super::Order::new(false);
        let file = Track {
            id: Some(TrackId::Local("C:/music/song.flac".into())),
            ..track("file")
        };
        order.start(vec![track("a"), file], 0, Some(()));

        order.empty();

        assert!(order.is_empty());
        assert_eq!(order.tracks().count(), 0);
    }

    #[test]
    fn station_page_survives_shuffle_and_filtering_but_not_replacement() {
        let mut order = super::Order::new(false);
        order.start(
            vec![track("seed"), track("marked"), track("other")],
            0,
            Some("radio"),
        );
        let page = order.station_generation();
        for on in [true, false] {
            let before = order.generation();
            order.set_shuffle(on);
            assert_ne!(order.generation(), before);
            assert_eq!(order.station_generation(), page);
        }
        let before = order.generation();
        order.remove_upcoming(&[TrackId::from("marked")]);
        assert_ne!(order.generation(), before);
        assert_eq!(order.station_generation(), page);
        order.start(vec![track("new")], 0, Some("other radio"));
        assert_ne!(order.station_generation(), page);
    }

    #[test]
    fn station_page_survives_removal_by_id_unless_the_current_track_is_removed() {
        let mut order = super::Order::new(false);
        order.start(vec![track("seed"), track("other")], 0, Some("radio"));
        let page = order.station_generation();
        let initial = order.generation();
        assert!(!order.remove_tracks(&[TrackId::from("other")]));
        assert_ne!(order.generation(), initial);
        assert_eq!(order.station_generation(), page);
        assert!(order.remove_tracks(&[TrackId::from("seed")]));
        assert_ne!(order.station_generation(), page);
    }

    #[test]
    fn station_page_survives_filtering_suggestions_and_single_removal_but_not_clear() {
        let mut order = super::Order::new(false);
        order.start(vec![track("seed"), track("other")], 0, Some("radio"));
        let page = order.station_generation();
        let initial = order.generation();
        order.filter_matching(|_| false);
        assert_eq!(order.generation(), initial);
        order.suggest(vec![track("video")], "similar");
        order.filter_matching(|entry| entry.kind == super::QueueKind::Suggested);
        assert_eq!(order.upcoming().len(), 1);
        assert_ne!(order.generation(), initial);
        assert_eq!(order.station_generation(), page);
        let filtered = order.generation();
        order.remove(super::QueuePosition::Upcoming(0)).unwrap();
        assert_ne!(order.generation(), filtered);
        assert_eq!(order.station_generation(), page);
        order.clear_upcoming();
        assert_ne!(order.station_generation(), page);
    }

    #[test]
    fn generation_invalidates_pending_batches_on_clear_and_reset_but_not_additions() {
        let mut order = super::Order::new(false);
        order.start(vec![track("a"), track("b")], 0, Some("src"));
        let started = order.generation();
        order.insert([track("hand")], None, super::QueuePlacement::Next);
        order.extend_context(vec![track("more")], "src");
        order.suggest(vec![track("suggestion")], "radio");
        assert_eq!(order.generation(), started);
        order.clear_upcoming();
        let cleared = order.generation();
        assert_ne!(cleared, started);
        assert!(order.clear_upcoming().is_empty());
        assert_ne!(order.generation(), cleared);
        let pending = order.generation();
        order.start(vec![track("a"), track("b")], 0, Some("src"));
        assert_ne!(order.generation(), pending);
        let pending = order.generation();
        order.reset();
        assert_ne!(order.generation(), pending);
    }

    #[test]
    fn filter_matching_preserves_only_the_selected_video_when_replaying_history() {
        let mut order = super::Order::new(false);
        let mut video = track("video");
        video.content_kind = music::ContentKind::Video;
        order.start(
            vec![video.clone(), video.clone(), video, track("song")],
            2,
            Some("radio"),
        );
        order.filter_matching(|entry| entry.track.content_kind == music::ContentKind::Video);
        assert_eq!(
            order.select(super::QueuePosition::Past(0)).unwrap().name,
            "video"
        );
        assert_eq!(order.advance().unwrap().name, "song");
    }

    #[test]
    fn filter_matching_does_not_repeat_filtered_current_or_change_remove_upcoming() {
        let mut video = track("auto-video");
        video.content_kind = music::ContentKind::Video;

        // When only a filtered current track exists, rewind returns None without dropping it.
        let mut only_video = super::Order::new(false);
        only_video.start(vec![video.clone()], 0, Some("radio"));
        only_video.filter_matching(|entry| entry.track.content_kind == music::ContentKind::Video);
        assert_eq!(only_video.current().unwrap().name, "auto-video");
        assert!(only_video.rewind().is_none());
        assert_eq!(only_video.current().unwrap().name, "auto-video");

        // remove_upcoming keeps its existing behavior for already-heard tracks.
        let mut order = super::Order::new(false);
        order.start(vec![video, track("audio")], 0, Some("src"));
        order.advance();
        order.remove_upcoming(&[TrackId::from("auto-video")]);
        order.set_shuffle(true);
        assert!(order.upcoming().any(|t| t.name == "auto-video"));
    }

    #[test]
    fn a_collection_one_past_the_cap_unshuffles_in_order() {
        let count = super::KEPT_LATER + 1;
        let tracks: Vec<Track> = (0..count).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        order.start(tracks, 0, Some("playlist"));
        order.set_shuffle(true);

        let mut revived = super::Order::new(true);
        revived.revive(order.record("test").unwrap());
        revived.set_shuffle(false);

        let ids: Vec<_> = revived.upcoming().map(|t| t.id.clone()).collect();
        let expected: Vec<_> = (1..count)
            .map(|index| Some(TrackId::from(index.to_string().as_str())))
            .collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn a_restart_with_short_history_is_no_reorder() {
        let tracks: Vec<Track> = (0..50).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        order.start(tracks, 0, Some("playlist"));
        for _ in 0..30 {
            order.advance();
        }

        let mut revived = super::Order::new(false);
        revived.revive(order.record("test").unwrap());

        assert!(!revived.reordered());
        revived.move_upcoming_to_gap(0, 2);
        assert!(revived.reordered());
    }

    #[test]
    fn a_deleted_history_row_is_a_reorder() {
        let mut order = super::Order::new(false);
        order.start(
            vec![track("a"), track("b"), track("c")],
            1,
            Some("playlist"),
        );
        assert!(!order.reordered());
        order.remove(super::QueuePosition::Past(0));
        assert!(order.reordered());
    }

    #[test]
    fn history_cut_short_is_no_reorder_but_a_deletion_from_it_is() {
        let count = super::PAST_LIMIT + 100;
        let tracks: Vec<Track> = (0..count).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        // started partway, past more history than is kept
        order.start(tracks, count - 10, Some("playlist"));
        assert!(!order.reordered());

        let resume = order.record("test").unwrap();
        assert_eq!(resume.history_kept, Some(true));
        let mut revived = super::Order::new(false);
        revived.revive(resume);
        assert!(!revived.reordered());
        revived.remove(super::QueuePosition::Past(0));
        assert!(revived.reordered());

        // a deletion made before the restart still counts after it
        order.remove(super::QueuePosition::Past(0));
        let resume = order.record("test").unwrap();
        assert_eq!(resume.history_kept, Some(false));
        let mut revived = super::Order::new(false);
        revived.revive(resume);
        assert!(revived.reordered());
    }

    #[test]
    fn a_deletion_from_an_older_saves_history_is_a_reorder() {
        let tracks: Vec<Track> = (0..50).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        order.start(tracks, 30, Some("playlist"));
        let mut resume = order.record("test").unwrap();
        resume.history_kept = None;

        let mut revived = super::Order::new(false);
        revived.revive(resume);
        assert!(!revived.reordered());
        revived.remove(super::QueuePosition::Past(0));
        assert!(revived.reordered());
    }

    #[test]
    fn bare_history_is_looked_up_after_what_is_ahead() {
        let tracks: Vec<Track> = (0..1_000).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        order.start(tracks, 300, Some("playlist"));
        let mut revived = super::Order::new(false);
        revived.revive(order.record("test").unwrap());
        revived.move_upcoming_to_gap(0, 2);
        revived.reset();

        let index = |id: &TrackId| id.to_string().parse::<usize>().unwrap();
        let wanted: Vec<usize> = revived
            .bare(usize::MAX, |_| true)
            .iter()
            .map(index)
            .collect();
        let first_heard = wanted
            .iter()
            .position(|it| *it < 300)
            .expect("reset leaves history bare");
        // more than the saved window lies ahead, so some of it is bare and asked about first
        assert!(first_heard > 0);
        assert!(wanted[..first_heard].iter().all(|it| *it > 300));
        // then the history, from its most recent
        let heard = &wanted[first_heard..];
        assert!(heard.iter().all(|it| *it < 300));
        assert!(heard.windows(2).all(|pair| pair[0] > pair[1]));
    }

    #[test]
    fn a_replay_keeps_its_play_through_a_reset() {
        let mut order = super::Order::new(false);
        order.start(
            vec![track("a"), track("b"), track("c")],
            0,
            Some("playlist"),
        );
        order.advance();
        order.set_shuffle(true);
        let replay = order
            .upcoming()
            .position(|t| t.name == "a")
            .expect("shuffle lines a up again");
        order.select(super::QueuePosition::Upcoming(replay));
        let playing = order.play_uid().map(str::to_owned);
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("a"));

        order.set_shuffle(false);
        order.reset();
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("a"));
        assert_eq!(order.play_uid().map(str::to_owned), playing);
        assert!(!order.reordered());

        // the next song is a play of its own
        order.advance();
        assert_ne!(order.play_uid().map(str::to_owned), playing);
    }

    #[test]
    fn a_deletion_ahead_of_a_hand_queued_song_is_a_reorder() {
        let mut order = super::Order::new(false);
        order.start(
            vec![track("a"), track("b"), track("c")],
            0,
            Some("playlist"),
        );
        order.insert([track("manual")], None, super::QueuePlacement::Next);
        order.advance();
        assert!(!order.reordered());

        order.remove(super::QueuePosition::Past(0));
        order.remove(super::QueuePosition::Upcoming(0));

        assert_eq!(order.current().map(|t| t.name.as_str()), Some("manual"));
        assert!(order.upcoming().map(|t| t.name.as_str()).eq(["c"]));
        assert!(order.reordered());

        // a save from before the history's cut was recorded still offers Reset
        let mut resume = order.record("test").unwrap();
        resume.history_kept = None;
        let mut revived = super::Order::new(false);
        revived.revive(resume);
        assert!(revived.reordered());
    }

    #[test]
    fn a_reset_keeps_the_queue_it_rebuilds() {
        let mut order = super::Order::new(false);
        order.start(
            vec![track("a"), track("b"), track("c")],
            0,
            Some("playlist"),
        );
        let replacements = order.replacements();
        order.move_upcoming_to_gap(0, 2);
        order.reset();
        assert_eq!(order.replacements(), replacements);
        order.start(vec![track("d")], 0, Some("other"));
        assert_ne!(order.replacements(), replacements);
    }

    #[test]
    fn songs_outside_a_saved_collection_stretch_unshuffle_where_they_stood() {
        let count = super::KEPT_LATER + 10;
        let tracks: Vec<Track> = (0..count).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        // the last song plays, so the kept stretch leaves the collection's start out
        order.start(tracks, count - 1, Some("playlist"));
        order.set_shuffle(true);

        let mut revived = super::Order::new(true);
        revived.revive(order.record("test").unwrap());

        let ids: Vec<_> = revived.source.iter().map(|e| e.track.id.clone()).collect();
        let expected: Vec<_> = (0..count)
            .map(|index| Some(TrackId::from(index.to_string().as_str())))
            .collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn songs_saved_without_their_place_stay_out_of_the_collection_order() {
        let count = super::KEPT_LATER + 10;
        let tracks: Vec<Track> = (0..count).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        order.start(tracks, count - 1, Some("playlist"));
        order.set_shuffle(true);
        let mut resume = order.record("test").unwrap();
        // an older save kept no places
        for stub in resume.past.iter_mut().chain(resume.upcoming.iter_mut()) {
            stub.ordinal = None;
        }
        for mark in &mut resume.later {
            mark.ordinal = None;
        }

        let mut revived = super::Order::new(true);
        revived.revive(resume);

        assert_eq!(revived.source.len(), super::KEPT_LATER);
    }

    #[test]
    fn files_past_the_tracks_kept_whole_come_back_named() {
        let files: Vec<Track> = (0..300)
            .map(|index| Track {
                id: Some(TrackId::Local(format!("/music/{index}.flac").into())),
                ..track(&index.to_string())
            })
            .collect();
        let mut order = super::Order::new(false);
        order.start(files, 0, Some("folder"));

        let mut revived = super::Order::new(false);
        revived.revive(order.record("test").unwrap());

        assert!(revived.bare(1, |_| true).is_empty());
        assert_eq!(
            revived.upcoming().last().map(|t| t.name.as_str()),
            Some("299")
        );
    }

    #[test]
    fn a_long_queue_survives_a_restart_in_its_own_order() {
        let tracks: Vec<Track> = (0..1_000).map(|index| track(&index.to_string())).collect();
        let mut order = super::Order::new(false);
        order.start(tracks, 0, Some("playlist"));
        for _ in 0..300 {
            order.advance();
        }
        order.set_shuffle(true);
        let shuffled: Vec<_> = order.upcoming().map(|t| t.id.clone()).collect();

        let saved = order.record("test").unwrap();
        // what the saved state keeps whole stays as small as before
        assert_eq!(saved.upcoming.len(), super::KEPT_UPCOMING);
        let mut revived = super::Order::new(true);
        revived.revive(saved);

        let restored: Vec<_> = revived.upcoming().map(|t| t.id.clone()).collect();
        assert_eq!(restored, shuffled);
        // the tracks past the ones kept whole come back bare, soonest first
        assert_eq!(
            revived.bare(1, |_| true),
            [shuffled[super::KEPT_UPCOMING].clone().unwrap()]
        );

        // a save before the lookups answer keeps the bare rows bare, the current one too
        let mut moved = super::Order::new(true);
        moved.revive(revived.record("test").unwrap());
        for _ in 0..=super::KEPT_UPCOMING {
            moved.advance();
        }
        let again = moved.record("test").unwrap();
        assert!(again.current.as_ref().is_some_and(|stub| stub.bare));
        assert!(again.upcoming.iter().all(|stub| stub.bare));
        let mut restored = super::Order::new(true);
        restored.revive(again);
        assert!(restored.current_bare());

        revived.set_shuffle(false);
        let names: Vec<_> = revived.upcoming().map(|t| t.id.clone()).collect();
        let expected: Vec<_> = (301..1_000)
            .map(|index| Some(TrackId::from(index.to_string().as_str())))
            .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn manual_intent_survives_shuffle_move_rewind_and_revive() {
        let mut manual_video = track("manual-video");
        manual_video.content_kind = music::ContentKind::Video;
        let mut auto_video = track("auto-video");
        auto_video.content_kind = music::ContentKind::Video;

        let mut order = super::Order::new(false);
        order.start(vec![track("seed"), auto_video], 0, Some("radio"));
        order.insert([manual_video], Some("radio"), super::QueuePlacement::Next);

        // Dragging out of the hand-queued run changes QueueKind to Context, not manual intent.
        order.move_upcoming_to_gap(0, 2);
        assert_eq!(
            order.kind(super::QueuePosition::Upcoming(1)),
            Some(super::QueueKind::Context)
        );
        order.set_shuffle(true);

        let mut revived = super::Order::new(true);
        revived.revive(order.record("test").unwrap());
        revived.filter_matching(|entry| {
            !entry.manual && entry.track.content_kind == music::ContentKind::Video
        });
        let upcoming: Vec<_> = revived.upcoming().map(|t| t.name.as_str()).collect();
        assert_eq!(upcoming, ["manual-video"]);

        // Repeat (rewind) moves manual entries into Context too, without dropping manual intent.
        revived.rewind();
        revived.filter_matching(|entry| {
            !entry.manual && entry.track.content_kind == music::ContentKind::Video
        });
        assert!(revived.tracks().any(|t| t.name == "manual-video"));
    }

    #[test]
    fn undo_after_shuffle_keeps_manual_video_but_excludes_automatic_replay() {
        let mut video = track("video");
        video.content_kind = music::ContentKind::Video;
        let mut order = super::Order::new(false);
        order.start(
            vec![video.clone(), track("seed"), track("audio")],
            1,
            Some(()),
        );
        order.set_shuffle(true);
        order.insert([video], None, super::QueuePlacement::Next);
        let removed = order.clear_upcoming();
        let automatic_video = |entry: super::QueueEntry<'_, ()>| {
            !entry.manual && entry.track.content_kind == music::ContentKind::Video
        };
        order.filter_matching(automatic_video);
        order.put_back_excluding(removed, automatic_video);
        assert_eq!(ids(&order.upcoming), ["video", "audio"]);
        assert!(order.upcoming[0].manual);
    }

    #[test]
    fn put_back_excluding_skips_excluded_upcoming_without_bumping_revision() {
        let mut video = track("auto-video");
        video.content_kind = music::ContentKind::Video;

        let mut order = super::Order::new(false);
        order.start(vec![track("seed"), video], 0, Some("radio"));
        let removed = order.remove(super::QueuePosition::Upcoming(0)).unwrap();
        let revision = order.revision();

        order.put_back_excluding(vec![removed], |entry| {
            !entry.manual && entry.track.content_kind == music::ContentKind::Video
        });

        assert_eq!(order.revision(), revision);
        assert_eq!(order.upcoming().count(), 0);
    }

    /// The first two rows are heard again after turning on shuffle at the third.
    fn shuffled_midway() -> super::Order<()> {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "a", "c"].map(track).to_vec(), 2, Some(()));
        order.set_shuffle(true);
        order
    }

    #[test]
    fn shuffled_restarts_keep_replays_selectable_and_intentional_repeats_distinct() {
        let mut order = shuffled_midway();
        for _ in 0..2 {
            let saved = order.record("local").unwrap();
            let json = serde_json::to_string(&saved).unwrap();
            order = super::Order::new(true);
            order.revive(serde_json::from_str(&json).unwrap());
            let again = order
                .upcoming()
                .position(|track| track.name == "a")
                .unwrap();
            let row = super::QueuePosition::Upcoming(again);
            assert_eq!(order.position(order.uid(row).unwrap()), Some(row));
        }
        order.set_shuffle(false);
        assert_eq!(ids(&order.upcoming), ["c"]);
        order.rewind();
        assert_eq!(order.current().unwrap().name, "a");
        assert_eq!(ids(&order.upcoming), ["b", "a", "c"]);
    }

    #[test]
    fn a_replayed_current_song_retains_its_original_source_position() {
        let mut order = shuffled_midway();
        let again = order
            .upcoming()
            .position(|track| track.name == "a")
            .unwrap();
        for _ in 0..=again {
            order.advance();
        }
        let saved = order.record("local").unwrap();
        let mut restored = super::Order::new(true);
        restored.revive(saved);
        assert_eq!(restored.place(), Some(0));
        restored.rewind();
        let mut names = ids(&restored.upcoming);
        names.push(restored.current().unwrap().name.clone());
        names.sort();
        assert_eq!(names, ["a", "a", "b", "c"]);
    }

    #[test]
    fn legacy_queues_keep_repeated_songs_without_replay_metadata() {
        let saved = r#"{"past":[{"id":"a"}],"current":{"id":"b"},"upcoming":[{"id":"a"}]}"#;
        let mut order = super::Order::<()>::new(false);
        order.revive(serde_json::from_str(saved).unwrap());
        order.rewind();
        assert_eq!(order.upcoming().len(), 2);
    }

    #[test]
    fn undo_reconciles_regenerated_replays_while_keeping_intentional_repeats() {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        order.set_shuffle(true);

        let replay = order
            .upcoming
            .iter()
            .position(|entry| entry.replay_of.is_some())
            .unwrap();
        let removed = order
            .remove(super::QueuePosition::Upcoming(replay))
            .unwrap();

        order.set_shuffle(false);
        order.set_shuffle(true);
        order.put_back(vec![removed]);

        let mut names = ids(&order.upcoming);
        names.sort();
        assert_eq!(names, ["a", "c"]);

        order.set_shuffle(false);
        assert_eq!(ids(&order.upcoming), ["c"]);

        // Intentional repeats in the collection and hand-queued copies stay distinct.
        let mut repeated = super::Order::new(false);
        repeated.start(["a", "b", "a", "c"].map(track).to_vec(), 1, Some(()));
        repeated.set_shuffle(true);
        repeated.insert([track("a")], None, super::QueuePlacement::Next);

        let replay = repeated
            .upcoming
            .iter()
            .position(|entry| entry.replay_of.is_some())
            .unwrap();
        let removed = repeated
            .remove(super::QueuePosition::Upcoming(replay))
            .unwrap();

        repeated.set_shuffle(false);
        repeated.set_shuffle(true);
        repeated.put_back(vec![removed]);

        let mut names = ids(&repeated.upcoming);
        names.sort();
        assert_eq!(names, ["a", "a", "a", "c"]);

        repeated.set_shuffle(false);
        assert_eq!(ids(&repeated.upcoming), ["a", "a", "c"]);
    }

    #[test]
    fn remote_queue_reconciliation_preserves_replay_links() {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        order.set_shuffle(true);

        let listed = |id: &str, queued: bool| {
            (
                track(id),
                music::connect::QueuedTrack::new(id.to_owned(), queued),
            )
        };
        order.replace_remote(
            vec![listed("a", false)],
            Some(music::connect::QueuedTrack::new("b".to_owned(), false)),
            vec![listed("c", false), listed("a", false), listed("d", true)],
            super::Reach::Reported {
                past: 1,
                upcoming: 2,
            },
        );

        assert_eq!(
            order.upcoming[1].replay_of.as_deref(),
            Some(order.past[0].uid.as_str())
        );
        assert_ne!(order.upcoming[1].uid, order.past[0].uid);
        assert!(order.upcoming[2].replay_of.is_none());

        order.set_shuffle(false);
        assert_eq!(ids(&order.upcoming), ["d", "c"]);

        order.set_shuffle(true);
        let mut names = ids(&order.upcoming);
        names.sort();
        assert_eq!(names, ["a", "c", "d"]);
    }

    #[test]
    fn remote_queue_reconciliation_matches_row_uid_before_track_id() {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        order.set_shuffle(true);
        order.insert([track("a")], None, super::QueuePlacement::Last);

        let past_a = order.past[0].uid.clone();
        let c_uid = order
            .upcoming
            .iter()
            .find(|entry| entry.track.name == "c")
            .unwrap()
            .uid
            .clone();
        let last_a = order.upcoming.back().unwrap().uid.clone();
        assert!(order.upcoming.back().unwrap().replay_of.is_none());

        let listed = |id: &str, uid: &str, queued: bool| {
            let mut row = music::connect::QueuedTrack::new(id.to_owned(), queued);
            row.uid = uid.to_owned();
            (track(id), row)
        };

        // Remotely deleting the shuffle replay must not copy its replay link onto the retained
        // Play Last copy whose UID the provider kept.
        order.replace_remote(
            vec![listed("a", &past_a, false)],
            Some(music::connect::QueuedTrack::new("b".to_owned(), false)),
            vec![listed("c", &c_uid, false), listed("a", &last_a, false)],
            super::Reach::Reported {
                past: 1,
                upcoming: 3,
            },
        );

        assert_eq!(order.upcoming[1].uid, last_a);
        assert!(order.upcoming[1].replay_of.is_none());
        assert!(order.upcoming[1].manual);

        order.rewind();
        let mut names = ids(&order.upcoming);
        names.push(order.current().unwrap().name.clone());
        names.sort();
        assert_eq!(names, ["a", "a", "b", "c"]);
    }

    #[test]
    fn rewind_with_promoted_original_keeps_removed_replay_restorable() {
        let mut order = super::Order::new(false);
        order.start(["x", "y", "a", "b"].map(track).to_vec(), 3, Some(()));
        order.set_shuffle(true);
        order.select(super::QueuePosition::Past(0));

        let original_a = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_none())
            .unwrap();
        order.move_upcoming_to_gap(original_a, 0);

        let replay_a = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap();
        let replay_uid = order.upcoming[replay_a].uid.clone();
        let removed_replay = order
            .remove(super::QueuePosition::Upcoming(replay_a))
            .unwrap();

        assert_eq!(order.advance().unwrap().name, "a");
        let removed_x = order.remove(super::QueuePosition::Past(0)).unwrap();
        order.clear_upcoming();

        assert_eq!(order.rewind().unwrap().name, "a");
        order.put_back(vec![removed_replay, removed_x]);
        assert!(order.upcoming.iter().any(|entry| entry.uid == replay_uid));

        // A real replacement replay consumed on Repeat All still blocks Undo.
        let mut replaced = super::Order::new(false);
        replaced.start(["a", "b"].map(track).to_vec(), 1, Some(()));
        replaced.set_shuffle(true);
        let removed = replaced.remove(super::QueuePosition::Upcoming(0)).unwrap();
        replaced.set_shuffle(false);
        replaced.set_shuffle(true);
        replaced.finish();
        assert!(replaced.remove(super::QueuePosition::Past(0)).is_some());
        assert!(replaced.remove(super::QueuePosition::Past(0)).is_some());
        assert_eq!(replaced.rewind().unwrap().name, "a");
        replaced.put_back(vec![removed]);
        assert!(replaced.upcoming.is_empty());
    }

    #[test]
    fn undo_restores_unplayed_replay_while_original_is_current() {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        order.set_shuffle(true);
        order.select(super::QueuePosition::Past(0));

        assert_eq!(order.current().unwrap().name, "a");
        let replay = order
            .upcoming
            .iter()
            .position(|entry| entry.replay_of.is_some())
            .unwrap();
        let removed = order
            .remove(super::QueuePosition::Upcoming(replay))
            .unwrap();
        assert!(!ids(&order.upcoming).contains(&"a".to_owned()));

        order.put_back(vec![removed]);

        assert_eq!(order.upcoming[replay].track.name, "a");
        assert!(order.upcoming[replay].replay_of.is_some());

        // Reject once a replacement replay is consumed after the removal.
        let removed = order
            .remove(super::QueuePosition::Upcoming(replay))
            .unwrap();
        order.advance();
        order.set_shuffle(false);
        order.set_shuffle(true);
        let replacement = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a")
            .unwrap();
        order.select(super::QueuePosition::Upcoming(replacement));
        order.put_back(vec![removed]);

        assert!(!ids(&order.upcoming).contains(&"a".to_owned()));
    }

    #[test]
    fn undo_restores_fresh_replay_when_an_earlier_replay_is_in_history() {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        order.set_shuffle(true);
        order.insert([track("d")], None, super::QueuePlacement::Last);

        while !order.past.iter().any(|entry| entry.replay_of.is_some()) {
            order.advance();
        }
        order.set_shuffle(false);
        order.set_shuffle(true);

        let fresh = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a")
            .unwrap();
        assert!(order.upcoming[fresh].replay_of.is_some());
        let removed = order.remove(super::QueuePosition::Upcoming(fresh)).unwrap();

        order.put_back(vec![removed]);

        assert_eq!(order.upcoming[fresh].track.name, "a");
        assert!(order.upcoming[fresh].replay_of.is_some());

        // Still reconciles regenerated upcoming rows and rejects once a replacement is consumed.
        let removed = order.remove(super::QueuePosition::Upcoming(fresh)).unwrap();
        order.set_shuffle(false);
        order.set_shuffle(true);
        order.put_back(vec![removed]);
        assert_eq!(
            order
                .upcoming
                .iter()
                .filter(|entry| entry.track.name == "a")
                .count(),
            1
        );

        let fresh = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a")
            .unwrap();
        let removed = order.remove(super::QueuePosition::Upcoming(fresh)).unwrap();
        order.set_shuffle(false);
        order.set_shuffle(true);
        let replacement = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a")
            .unwrap();
        order.select(super::QueuePosition::Upcoming(replacement));
        order.put_back(vec![removed]);

        assert!(!ids(&order.upcoming).contains(&"a".to_owned()));
    }

    #[test]
    fn clear_and_undo_restores_original_and_replay_from_the_same_snapshot() {
        let mut order = super::Order::new(false);
        order.start(["x", "a", "b"].map(track).to_vec(), 2, Some(()));
        order.set_shuffle(true);
        order.select(super::QueuePosition::Past(0));

        assert_eq!(order.current().unwrap().name, "x");
        let before_names = ids(&order.upcoming);
        let before_uids: Vec<String> = order
            .upcoming
            .iter()
            .map(|entry| entry.uid.clone())
            .collect();
        let a_rows: Vec<&Entry<()>> = order
            .upcoming
            .iter()
            .filter(|entry| entry.track.name == "a")
            .collect();
        assert_eq!(a_rows.len(), 2);
        assert_ne!(a_rows[0].uid, a_rows[1].uid);
        assert_eq!(a_rows[0].source_uid(), a_rows[1].source_uid());

        let removed = order.clear_upcoming();
        assert!(order.upcoming.is_empty());

        order.put_back(removed);
        assert_eq!(ids(&order.upcoming), before_names);
        assert_eq!(
            order
                .upcoming
                .iter()
                .map(|entry| entry.uid.as_str())
                .collect::<Vec<_>>(),
            before_uids.iter().map(String::as_str).collect::<Vec<_>>()
        );

        // Removing only the original row and undoing keeps the coexisting replay intact.
        let original = order.remove(super::QueuePosition::Upcoming(0)).unwrap();
        order.put_back(vec![original]);
        assert_eq!(ids(&order.upcoming), before_names);
        assert_eq!(
            order
                .upcoming
                .iter()
                .map(|entry| entry.uid.as_str())
                .collect::<Vec<_>>(),
            before_uids.iter().map(String::as_str).collect::<Vec<_>>()
        );

        // Toggling shuffle after Clear still reconciles regenerated rows without duplicating them.
        let removed = order.clear_upcoming();
        order.set_shuffle(false);
        order.set_shuffle(true);
        order.put_back(removed);
        assert_eq!(ids(&order.upcoming), before_names);
        assert_eq!(
            order
                .upcoming
                .iter()
                .map(|entry| entry.uid.as_str())
                .collect::<Vec<_>>(),
            before_uids.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[test]
    fn undo_deduplicates_replays_removed_across_shuffle_rebuilds() {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        order.set_shuffle(true);

        let replay = order
            .upcoming
            .iter()
            .position(|entry| entry.replay_of.is_some())
            .unwrap();
        let first = order
            .remove(super::QueuePosition::Upcoming(replay))
            .unwrap();

        order.set_shuffle(false);
        order.set_shuffle(true);
        let regenerated = order
            .upcoming
            .iter()
            .position(|entry| entry.replay_of.is_some())
            .unwrap();
        let regenerated_uid = order.upcoming[regenerated].uid.clone();
        let second = order
            .remove(super::QueuePosition::Upcoming(regenerated))
            .unwrap();

        order.put_back(vec![first, second]);

        let restored: Vec<&Entry<()>> = order
            .upcoming
            .iter()
            .filter(|entry| entry.track.name == "a")
            .collect();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].uid, regenerated_uid);

        order.set_shuffle(false);
        assert_eq!(ids(&order.upcoming), ["c"]);
    }

    #[test]
    fn undo_keeps_surviving_coexisting_row_when_unshuffle_does_not_regenerate_it() {
        let mut order = super::Order::new(false);
        order.start(["x", "y", "a", "b"].map(track).to_vec(), 3, Some(()));
        order.set_shuffle(true);
        order.insert([track("z")], None, super::QueuePlacement::Last);

        let first_replay = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap();
        order.select(super::QueuePosition::Upcoming(first_replay));
        order.advance();

        order.set_shuffle(false);
        order.set_shuffle(true);
        order.select(super::QueuePosition::Past(0));

        assert_eq!(order.current().unwrap().name, "x");
        let promoted_replay = order
            .upcoming
            .iter()
            .rposition(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap();
        order.move_upcoming_to_gap(promoted_replay, 0);

        let original_a = order
            .upcoming
            .iter()
            .position(|entry| {
                entry.track.name == "a"
                    && entry.kind == super::QueueKind::Context
                    && entry.replay_of.is_none()
            })
            .unwrap();
        let original_a_uid = order.upcoming[original_a].uid.clone();
        let replay_a_uid = order
            .upcoming
            .iter()
            .find(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap()
            .uid
            .clone();
        assert_ne!(original_a_uid, replay_a_uid);

        let removed = order
            .remove(super::QueuePosition::Upcoming(original_a))
            .unwrap();
        order.set_shuffle(false);
        assert!(order.upcoming.iter().any(|entry| entry.uid == replay_a_uid));

        order.put_back(vec![removed]);

        let restored = order
            .upcoming
            .iter()
            .find(|entry| entry.uid == original_a_uid)
            .unwrap();
        let surviving = order
            .upcoming
            .iter()
            .find(|entry| entry.uid == replay_a_uid)
            .unwrap();
        assert_eq!(restored.source_uid(), surviving.source_uid());
    }

    #[test]
    fn undo_restores_removed_replay_after_consuming_preexisting_row_but_rejects_replacement() {
        let mut order = super::Order::new(false);
        order.start(["x", "a", "b"].map(track).to_vec(), 2, Some(()));
        order.set_shuffle(true);
        order.select(super::QueuePosition::Past(0));

        assert_eq!(order.current().unwrap().name, "x");
        let replay = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap();
        let replay_uid = order.upcoming[replay].uid.clone();
        let removed = order
            .remove(super::QueuePosition::Upcoming(replay))
            .unwrap();

        // Consuming the coexisting original that already existed at removal must not reject Undo.
        assert_eq!(order.advance().unwrap().name, "a");
        assert_ne!(order.current_uid(), Some(replay_uid.as_str()));

        order.put_back(vec![removed]);
        assert!(order.upcoming.iter().any(|entry| entry.uid == replay_uid));

        // Reject once a replacement generated after removal is consumed, even if a pre-existing
        // row is consumed afterwards.
        let replay = order
            .upcoming
            .iter()
            .position(|entry| entry.uid == replay_uid)
            .unwrap();
        let removed = order
            .remove(super::QueuePosition::Upcoming(replay))
            .unwrap();
        assert_eq!(order.advance().unwrap().name, "b");
        order.set_shuffle(false);
        order.set_shuffle(true);
        let replacement = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a")
            .unwrap();
        order.select(super::QueuePosition::Upcoming(replacement));
        order.select(super::QueuePosition::Past(0));
        assert_eq!(order.advance().unwrap().name, "a");

        order.put_back(vec![removed]);
        assert!(!order.upcoming.iter().any(|entry| entry.uid == replay_uid));
    }

    #[test]
    fn promoting_original_keeps_row_uid_and_retains_both_rows_on_rewind() {
        let mut order = super::Order::new(false);
        order.start(["x", "y", "a", "b"].map(track).to_vec(), 3, Some(()));
        order.set_shuffle(true);
        order.select(super::QueuePosition::Past(0));

        assert_eq!(order.current().unwrap().name, "x");
        let original_a = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_none())
            .unwrap();
        let original_a_uid = order.upcoming[original_a].uid.clone();
        let replay_a_uid = order
            .upcoming
            .iter()
            .find(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap()
            .uid
            .clone();
        assert_ne!(original_a_uid, replay_a_uid);

        order.move_upcoming_to_gap(original_a, 0);
        assert_eq!(order.upcoming[0].uid, original_a_uid);
        assert_eq!(order.upcoming[0].kind, super::QueueKind::Queued);
        assert!(order.upcoming[0].replay_of.is_none());
        let replay_entry = order
            .upcoming
            .iter()
            .find(|entry| entry.uid == replay_a_uid)
            .unwrap();
        assert_ne!(order.upcoming[0].source_uid(), replay_entry.source_uid());

        order.rewind();
        let mut names = ids(&order.upcoming);
        names.push(order.current().unwrap().name.clone());
        names.sort();
        assert_eq!(names, ["a", "a", "b", "x", "y"]);

        order.set_shuffle(false);
        assert_eq!(order.current().unwrap().name, "x");
        assert_eq!(ids(&order.upcoming), ["a", "y", "b", "a"]);
        assert_eq!(order.place(), Some(0));

        // Multiple unpromoted replays still deduplicate with each other across save/revive and
        // Repeat All while the promoted original remains distinct.
        let mut multi = super::Order::new(false);
        multi.start(["x", "y", "a", "b"].map(track).to_vec(), 3, Some(()));
        multi.set_shuffle(true);
        multi.insert([track("z")], None, super::QueuePlacement::Last);
        let first_replay = multi
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap();
        multi.select(super::QueuePosition::Upcoming(first_replay));
        multi.advance();
        multi.set_shuffle(false);
        multi.set_shuffle(true);
        multi.select(super::QueuePosition::Past(0));

        let original_a = multi
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_none())
            .unwrap();
        let original_a_uid = multi.upcoming[original_a].uid.clone();
        multi.move_upcoming_to_gap(original_a, 0);
        assert_eq!(multi.upcoming[0].uid, original_a_uid);

        let saved = multi.record("test").unwrap();
        let mut revived = super::Order::new(true);
        revived.revive(saved);
        revived.rewind();
        let mut names = ids(&revived.upcoming);
        names.push(revived.current().unwrap().name.clone());
        names.sort();
        assert_eq!(names, ["a", "a", "b", "x", "y", "z"]);
    }

    #[test]
    fn rewind_preserves_manually_queued_replay_and_normal_shuffle_dedup() {
        let mut order = super::Order::new(false);
        order.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        order.set_shuffle(true);
        order.insert([track("d")], None, super::QueuePlacement::Next);

        let replay_a = order
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap();
        order.move_upcoming_to_gap(replay_a, 0);
        assert_eq!(ids(&order.upcoming), ["a", "d", "c"]);
        assert_eq!(order.upcoming[0].kind, super::QueueKind::Queued);
        assert!(order.upcoming[0].replay_of.is_none());

        order.rewind();
        let mut names = ids(&order.upcoming);
        names.push(order.current().unwrap().name.clone());
        names.sort();
        assert_eq!(names, ["a", "a", "b", "c", "d"]);

        order.set_shuffle(false);
        assert_eq!(order.current().unwrap().name, "a");
        assert_eq!(ids(&order.upcoming), ["b", "a", "d", "c"]);

        // Toggling shuffle after dragging a replay into the manual run neither duplicates it nor
        // loses it on repeat all.
        let mut toggled = super::Order::new(false);
        toggled.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        toggled.set_shuffle(true);
        toggled.insert([track("d")], None, super::QueuePlacement::Next);
        let replay_a = toggled
            .upcoming
            .iter()
            .position(|entry| entry.track.name == "a" && entry.replay_of.is_some())
            .unwrap();
        toggled.move_upcoming_to_gap(replay_a, 0);
        toggled.set_shuffle(false);
        toggled.set_shuffle(true);
        let mut names = ids(&toggled.upcoming);
        names.sort();
        assert_eq!(names, ["a", "c", "d"]);
        toggled.rewind();
        let mut names = ids(&toggled.upcoming);
        names.push(toggled.current().unwrap().name.clone());
        names.sort();
        assert_eq!(names, ["a", "a", "b", "c", "d"]);

        // An unpromoted shuffle replay still deduplicates on repeat all.
        let mut plain = super::Order::new(false);
        plain.start(["a", "b", "c"].map(track).to_vec(), 1, Some(()));
        plain.set_shuffle(true);
        plain.insert([track("d")], None, super::QueuePlacement::Next);
        plain.rewind();
        let mut names = ids(&plain.upcoming);
        names.push(plain.current().unwrap().name.clone());
        names.sort();
        assert_eq!(names, ["a", "b", "c", "d"]);
    }

    #[test]
    fn bulk_insert_splices_preserving_placement_order_and_kinds() {
        let mut order = super::Order::new(false);
        order.start(
            ["curr", "ctx-0", "ctx-1", "ctx-2"].map(track).to_vec(),
            0,
            Some(()),
        );
        order.suggest(vec![track("sug-0")], ());

        order.insert(
            [track("next-0"), track("next-1")],
            None,
            super::QueuePlacement::Next,
        );
        order.insert(
            [track("end-0"), track("end-1")],
            None,
            super::QueuePlacement::End,
        );
        order.insert([track("gap-q")], None, super::QueuePlacement::Gap(2));
        order.insert(
            [track("gap-c-0"), track("gap-c-1")],
            None,
            super::QueuePlacement::Gap(6),
        );
        order.insert(
            [track("last-0"), track("last-1")],
            None,
            super::QueuePlacement::Last,
        );
        order.insert([track("clamped")], None, super::QueuePlacement::Gap(99));
        order.insert(Vec::new(), None, super::QueuePlacement::Next);

        assert_eq!(
            ids(&order.upcoming),
            [
                "next-0", "next-1", "gap-q", "end-0", "end-1", "ctx-0", "gap-c-0", "gap-c-1",
                "ctx-1", "ctx-2", "last-0", "last-1", "clamped", "sug-0",
            ]
        );
        let kinds: Vec<super::QueueKind> = order.upcoming.iter().map(|entry| entry.kind).collect();
        assert_eq!(
            kinds,
            [
                super::QueueKind::Queued,
                super::QueueKind::Queued,
                super::QueueKind::Queued,
                super::QueueKind::Queued,
                super::QueueKind::Queued,
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Context,
                super::QueueKind::Suggested,
            ]
        );

        let mut large = super::Order::<()>::new(false);
        let base: Vec<Track> = (0..=20_000)
            .map(|index| track(&index.to_string()))
            .collect();
        large.start(base, 0, None);

        let mid: Vec<Track> = (0..20_000)
            .map(|index| track(&format!("mid-{index}")))
            .collect();
        large.insert(mid, None, super::QueuePlacement::Gap(10_000));

        let late: Vec<Track> = (0..20_000)
            .map(|index| track(&format!("late-{index}")))
            .collect();
        large.insert(late, None, super::QueuePlacement::Gap(30_000));

        assert_eq!(large.upcoming.len(), 60_000);
        assert!(large.upcoming.iter().enumerate().all(|(index, entry)| {
            let expected = match index {
                0..10_000 => (index + 1).to_string(),
                10_000..30_000 => format!("mid-{}", index - 10_000),
                30_000..50_000 => format!("late-{}", index - 30_000),
                _ => (index - 40_000 + 1).to_string(),
            };
            entry.track.name == expected && entry.kind == super::QueueKind::Context
        }));
    }

    #[test]
    fn clear_and_undo_restores_large_queue_in_order() {
        let mut order = super::Order::<()>::new(false);
        let tracks: Vec<Track> = (0..=20_000)
            .map(|index| track(&index.to_string()))
            .collect();
        order.start(tracks, 0, None);
        assert_eq!(order.upcoming.len(), 20_000);

        let removed = order.clear_upcoming();
        assert_eq!(removed.len(), 20_000);
        assert!(order.upcoming.is_empty());

        order.put_back(removed);
        assert_eq!(order.upcoming.len(), 20_000);
        assert!(
            order
                .upcoming
                .iter()
                .enumerate()
                .all(|(index, entry)| entry.track.name == (index + 1).to_string())
        );
    }

    /// An order playing `0` with `1` to `count - 1` upcoming.
    fn upcoming_from(count: usize) -> super::Order<()> {
        let mut order = super::Order::new(false);
        order.start(
            (0..count).map(|index| track(&index.to_string())).collect(),
            0,
            None,
        );
        order
    }

    fn upcoming_names(order: &super::Order<()>) -> Vec<String> {
        order.upcoming().map(|track| track.name.clone()).collect()
    }

    #[test]
    fn moving_a_run_keeps_its_order_and_lands_at_the_gap() {
        let mut order = upcoming_from(6);
        let uids: Vec<String> = order.upcoming_uids().map(str::to_owned).collect();

        // upcoming is 1, 2, 3, 4, 5: taking 1 and 3 lands them before 5
        order.move_upcoming_to_gap_many(&[0, 2], 4);

        assert_eq!(upcoming_names(&order), ["2", "4", "1", "3", "5"]);
        let moved: Vec<&str> = order.upcoming_uids().skip(2).take(2).collect();
        assert_eq!(
            moved,
            [uids[0].as_str(), uids[2].as_str()],
            "rows keep their identity"
        );
    }

    #[test]
    fn moving_a_run_into_its_own_place_changes_nothing() {
        let mut order = upcoming_from(4);
        let before = order.revision();

        order.move_upcoming_to_gap_many(&[0, 1], 2);
        order.move_upcoming_to_gap_many(&[0, 1], 0);
        order.move_upcoming_to_gap_many(&[9], 0);

        assert_eq!(upcoming_names(&order), ["1", "2", "3"]);
        assert_eq!(order.revision(), before);
    }

    #[test]
    fn moving_a_run_tells_copies_of_one_song_apart() {
        let mut order = super::Order::<()>::new(false);
        let songs = ["0", "a", "b", "a", "c"].map(track).to_vec();
        order.start(songs, 0, None);
        let uids: Vec<String> = order.upcoming_uids().map(str::to_owned).collect();

        // the second copy of a and c go to the top, the first copy stays where it was
        order.move_upcoming_to_gap_many(&[2, 3], 0);

        assert_eq!(upcoming_names(&order), ["a", "c", "a", "b"]);
        let now: Vec<&str> = order.upcoming_uids().collect();
        assert_eq!(now, [&uids[2], &uids[3], &uids[0], &uids[1]]);
    }

    #[test]
    fn every_song_of_a_run_dropped_on_the_hand_queued_run_joins_it() {
        let mut order = upcoming_from(4);
        order.insert([track("hand")], None, super::QueuePlacement::Next);
        // upcoming is hand, 1, 2, 3

        order.move_upcoming_to_gap_many(&[2, 3], 1);

        assert_eq!(upcoming_names(&order), ["hand", "2", "3", "1"]);
        for at in 1..3 {
            assert_eq!(
                order.kind(super::QueuePosition::Upcoming(at)),
                Some(super::QueueKind::Queued),
                "the whole run joins the hand-queued run, not just its first song"
            );
        }
        // as after a single move, the collection no longer holds them, so a reset that drops
        // the hand-queued run leaves only the collection's own song
        order.reset();
        assert_eq!(upcoming_names(&order), ["1"]);
    }

    #[test]
    fn a_run_dragged_out_of_the_hand_queued_run_leaves_it() {
        let mut order = upcoming_from(3);
        order.insert([track("x"), track("y")], None, super::QueuePlacement::Next);
        // upcoming is x, y, 1, 2

        order.move_upcoming_to_gap_many(&[0, 1], 4);

        assert_eq!(upcoming_names(&order), ["1", "2", "x", "y"]);
        for at in 2..4 {
            assert_eq!(
                order.kind(super::QueuePosition::Upcoming(at)),
                Some(super::QueueKind::Context)
            );
        }
    }

    #[test]
    fn a_run_of_songs_stops_before_the_suggestions() {
        let mut order = upcoming_from(3);
        order.suggest(vec![track("s1"), track("s2")], ());
        // upcoming is 1, 2, s1, s2

        order.move_upcoming_to_gap_many(&[0], 4);

        assert_eq!(upcoming_names(&order), ["2", "1", "s1", "s2"]);
    }

    /// Six songs queued in order, three of them played before shuffle came on and lined them up
    /// again.
    fn reshuffled_after_three() -> super::Order<()> {
        let mut order = super::Order::new(false);
        order.start(
            (0..6).map(|index| track(&index.to_string())).collect(),
            0,
            None,
        );
        for _ in 0..3 {
            order.advance();
        }
        order.set_shuffle(true);
        order
    }

    /// The names of every song the order holds, sorted.
    fn held_names(order: &super::Order<()>) -> Vec<String> {
        let mut names: Vec<String> = order
            .past()
            .chain(order.current())
            .chain(order.upcoming())
            .map(|track| track.name.clone())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_restart_keeps_each_song_of_a_reshuffled_queue_once() {
        let saved = reshuffled_after_three().record("local").unwrap();
        let mut order = super::Order::new(true);

        order.revive(saved);
        order.reset();

        assert_eq!(held_names(&order), ["0", "1", "2", "3", "4", "5"]);
    }

    #[test]
    fn repeat_all_plays_a_reshuffled_song_once() {
        let mut order = reshuffled_after_three();

        order.rewind();

        assert_eq!(held_names(&order), ["0", "1", "2", "3", "4", "5"]);
    }

    /// A collection of `count` songs named by their place, shuffled smartly from its first song,
    /// so all the others are ahead.
    fn smart(count: usize) -> super::Order<()> {
        let mut order = super::Order::new(Shuffle::Smart);
        let songs = (0..count).map(|index| track(&index.to_string())).collect();
        order.start(songs, 0, Some(()));
        order
    }

    /// Recommendations named `p0`, `p1` and so on.
    fn picks(count: usize) -> Vec<Track> {
        (0..count)
            .map(|index| track(&format!("p{index}")))
            .collect()
    }

    /// The fewest songs that take one recommendation, with it mixed in.
    fn with_smart_pick() -> super::Order<()> {
        let mut order = smart(super::SMART_SPACING + 1);
        assert_eq!(order.recommend(vec![track("pick")], ()), 1);
        order
    }

    /// Where the recommendations sit in what is ahead.
    fn pick_places(order: &super::Order<()>) -> Vec<usize> {
        (0..order.upcoming().len())
            .filter(|&at| order.recommended(super::QueuePosition::Upcoming(at)))
            .collect()
    }

    /// What is ahead without the recommendations, in play order.
    fn own_ahead(order: &super::Order<()>) -> Vec<String> {
        order
            .upcoming()
            .enumerate()
            .filter(|(at, _)| !order.recommended(super::QueuePosition::Upcoming(*at)))
            .map(|(_, track)| track.name.clone())
            .collect()
    }

    fn holds(order: &super::Order<()>, name: &str) -> bool {
        held_names(order).iter().any(|held| held == name)
    }

    #[test]
    fn picks_land_after_every_third_song_and_leave_the_collection_in_its_order() {
        let mut order = smart(13);
        let before = upcoming_names(&order);
        let collection: Vec<String> = order.collection().map(|song| song.name.clone()).collect();

        assert_eq!(order.recommend(picks(10), ()), 4);

        assert_eq!(pick_places(&order), [3, 7, 11, 15]);
        assert_eq!(own_ahead(&order), before);
        // a pick is no song of the collection, so turning shuffle off or Reset never deals it
        let after: Vec<String> = order.collection().map(|song| song.name.clone()).collect();
        assert_eq!(after, collection);
    }

    #[test]
    fn later_picks_carry_on_after_the_ones_mixed_in_before() {
        let mut order = smart(13);

        assert_eq!(order.recommend(picks(1), ()), 1);
        assert_eq!(order.recommend(vec![track("later")], ()), 1);

        assert_eq!(pick_places(&order), [3, 7]);
        assert_eq!(order.upcoming().nth(7).unwrap().name, "later");
    }

    #[test]
    fn picks_are_wanted_while_few_are_ahead_and_the_collection_goes_on() {
        let mut order = smart(40);
        assert!(order.wants_recommendations());
        order.recommend(picks(3), ());
        // the last of them is twelve songs ahead
        assert!(!order.wants_recommendations());
        order.advance();
        assert!(order.wants_recommendations());

        // two songs ahead take none
        let mut short = smart(3);
        assert!(!short.wants_recommendations());
        assert_eq!(short.recommend(picks(1), ()), 0);
        assert!(pick_places(&short).is_empty());
    }

    #[test]
    fn only_smart_shuffle_takes_picks() {
        for mode in [Shuffle::Off, Shuffle::On] {
            let mut order = super::Order::new(mode);
            let songs = (0..13).map(|index| track(&index.to_string())).collect();
            order.start(songs, 0, Some(()));
            let revision = order.revision();

            assert!(!order.wants_recommendations());
            assert_eq!(order.recommend(picks(4), ()), 0);

            assert!(pick_places(&order).is_empty());
            assert_eq!(order.revision(), revision);
        }
    }

    /// Whoever supplies the picks asks again for as long as they are wanted, so a queue that
    /// wants one always has to take one, or it would be asked for without end.
    #[test]
    fn a_queue_that_wants_a_pick_takes_one() {
        for count in 0..30 {
            let mut order = smart(count);
            let mut drawn = 0;
            loop {
                if order.wants_recommendations() {
                    drawn += 1;
                    let pick = track(&format!("p{drawn}"));
                    assert_eq!(order.recommend(vec![pick], ()), 1, "of {count} songs");
                    assert!(drawn <= count, "asked without end of {count} songs");
                } else if order.advance().is_none() {
                    break;
                }
            }
        }
    }

    #[test]
    fn only_playable_songs_of_the_collection_space_the_picks() {
        let mut order = super::Order::new(Shuffle::Smart);
        // the songs after the first are playable every other one, three of them
        let songs = (0..8)
            .map(|index| Track {
                playable: index % 2 == 0,
                ..track(&index.to_string())
            })
            .collect();
        order.start(songs, 0, Some(()));
        order.insert([track("mine")], None, super::QueuePlacement::Next);

        assert!(order.wants_recommendations());
        assert_eq!(order.recommend(picks(2), ()), 1);

        let [at] = pick_places(&order)[..] else {
            panic!("one pick is mixed in");
        };
        let spacing = order
            .upcoming()
            .take(at)
            .filter(|song| song.playable && song.name != "mine")
            .count();
        assert_eq!(spacing, super::SMART_SPACING);
        assert!(!order.wants_recommendations());
    }

    #[test]
    fn shuffle_switched_on_again_stays_smart_and_off_forgets_it() {
        let mut order = with_smart_pick();

        order.set_shuffle(true);
        assert_eq!(order.shuffle_mode(), Shuffle::Smart);
        assert!(holds(&order, "pick"));

        order.set_shuffle(false);
        assert_eq!(order.shuffle_mode(), Shuffle::Off);
        order.set_shuffle(true);
        assert_eq!(order.shuffle_mode(), Shuffle::On);
        assert!(!holds(&order, "pick"));
    }

    #[test]
    fn plain_shuffle_drops_the_picks_and_keeps_the_order() {
        let mut order = with_smart_pick();
        let original = own_ahead(&order);

        order.set_shuffle_mode(Shuffle::On);

        assert_eq!(upcoming_names(&order), original);
    }

    #[test]
    fn smart_shuffle_switched_off_leaves_the_collection_in_its_own_order() {
        let mut order = with_smart_pick();

        order.set_shuffle(false);

        assert_eq!(upcoming_names(&order), ["1", "2", "3"]);
    }

    #[test]
    fn smart_shuffle_switched_on_over_a_plain_queue_shuffles_it_and_wants_picks() {
        let mut order = super::Order::new(false);
        let songs = (0..40).map(|index| track(&index.to_string())).collect();
        order.start(songs, 0, Some(()));

        order.set_shuffle_mode(Shuffle::Smart);

        assert!(order.shuffle());
        assert!(order.wants_recommendations());
        assert_eq!(held_names(&order).len(), 40);
    }

    #[test]
    fn a_pick_queued_by_hand_outlives_smart_shuffle() {
        let mut order = with_smart_pick();
        order.insert([track("mine")], None, super::QueuePlacement::Next);
        let at = order.upcoming().position(|song| song.name == "pick");
        order.move_upcoming_to_gap(at.unwrap(), 1);

        order.set_shuffle(false);
        assert!(holds(&order, "pick"));

        // shuffle mixes hand-queued songs in with the collection, and it is still the listener's
        order.set_shuffle(true);
        order.set_shuffle(false);
        assert!(holds(&order, "pick"));
        assert!(!order.collection().any(|song| song.name == "pick"));
    }

    #[test]
    fn repeat_all_drops_smart_picks_but_keeps_the_playlist() {
        let mut order = with_smart_pick();
        let mut original = held_names(&order);
        original.retain(|name| name != "pick");
        while order.advance().is_some() {}
        // what repeat all is about to play names no pick either
        assert!(order.rewind_tracks().all(|song| song.name != "pick"));

        order.rewind();

        assert_eq!(held_names(&order), original);
        assert!(order.collection().all(|song| song.name != "pick"));
    }

    #[test]
    fn repeat_all_drops_a_pick_that_is_still_ahead_and_one_queued_by_hand() {
        let mut order = smart(8);
        order.recommend(picks(2), ());
        order.move_upcoming_to_gap(3, 0);

        order.rewind();

        assert!(pick_places(&order).is_empty());
        assert_eq!(held_names(&order).len(), 8);
    }

    #[test]
    fn reset_drops_the_picks() {
        let mut order = with_smart_pick();

        order.reset();

        assert!(!holds(&order, "pick"));
        assert_eq!(held_names(&order), ["0", "1", "2", "3"]);
    }

    #[test]
    fn undo_restores_a_pick_into_the_mix_it_was_taken_from() {
        let mut order = with_smart_pick();
        let before = upcoming_names(&order);
        let [at] = pick_places(&order)[..] else {
            panic!("one pick is mixed in");
        };

        let removed = order.remove(super::QueuePosition::Upcoming(at)).unwrap();
        assert!(!holds(&order, "pick"));
        order.put_back(vec![removed]);

        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [at]);

        // clearing the queue and undoing it brings the picks back where they were too
        let cleared = order.clear_upcoming();
        order.put_back(cleared);
        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [at]);
    }

    #[test]
    fn undo_cannot_restore_a_smart_pick_after_shuffle_is_off() {
        for mode in [Shuffle::Off, Shuffle::On] {
            let mut order = with_smart_pick();
            let at = order.upcoming().position(|song| song.name == "pick");
            let removed = order
                .remove(super::QueuePosition::Upcoming(at.unwrap()))
                .unwrap();

            order.set_shuffle_mode(mode);
            order.put_back(vec![removed]);

            assert!(!holds(&order, "pick"), "{mode:?}");
        }
    }

    #[test]
    fn undo_cannot_restore_a_smart_pick_into_another_loop_or_layout() {
        let taken = |order: &mut super::Order<()>| {
            let at = order.upcoming().position(|song| song.name == "pick");
            order
                .remove(super::QueuePosition::Upcoming(at.unwrap()))
                .unwrap()
        };

        let mut order = with_smart_pick();
        let removed = taken(&mut order);
        order.rewind();
        order.put_back(vec![removed]);
        assert!(!holds(&order, "pick"));

        let mut order = with_smart_pick();
        let removed = taken(&mut order);
        order.reset();
        order.put_back(vec![removed]);
        assert!(!holds(&order, "pick"));

        // smart shuffle switched off and on again is a new shuffle of the collection
        let mut order = with_smart_pick();
        let removed = taken(&mut order);
        order.set_shuffle_mode(Shuffle::Off);
        order.set_shuffle_mode(Shuffle::Smart);
        order.put_back(vec![removed]);
        assert!(!holds(&order, "pick"));
    }

    #[test]
    fn undo_leaves_out_a_pick_the_filter_turns_down() {
        let mut order = with_smart_pick();
        let at = order.upcoming().position(|song| song.name == "pick");
        let removed = order
            .remove(super::QueuePosition::Upcoming(at.unwrap()))
            .unwrap();

        order.put_back_excluding(vec![removed], |entry| entry.recommended);

        assert!(!holds(&order, "pick"));
    }

    #[test]
    fn a_filter_takes_a_pick_out_of_what_is_ahead_and_keeps_the_one_playing() {
        let mut order = with_smart_pick();
        let own = own_ahead(&order);

        order.filter_matching(|entry| entry.recommended);

        assert_eq!(upcoming_names(&order), own);

        let mut order = with_smart_pick();
        while order.current().is_some_and(|song| song.name != "pick") {
            order.advance();
        }
        order.filter_matching(|entry| entry.recommended);
        assert_eq!(order.current().unwrap().name, "pick");
        assert!(order.recommended(super::QueuePosition::Current));
    }

    #[test]
    fn a_saved_queue_keeps_its_picks_only_for_smart_shuffle() {
        let mut order = smart(8);
        order.recommend(picks(2), ());
        let saved = order.record("provider").unwrap();
        assert!(saved.upcoming[3].recommended);

        let mut restored = super::Order::new(Shuffle::Smart);
        restored.revive(saved.clone());
        assert_eq!(pick_places(&restored), [3, 7]);
        assert_eq!(upcoming_names(&restored), upcoming_names(&order));
        assert!(
            restored
                .collection()
                .all(|song| !song.name.starts_with('p'))
        );

        for mode in [Shuffle::On, Shuffle::Off] {
            let mut restored = super::Order::new(mode);
            restored.revive(saved.clone());
            assert!(pick_places(&restored).is_empty(), "{mode:?}");
            assert_eq!(upcoming_names(&restored), own_ahead(&order), "{mode:?}");
        }
    }

    #[test]
    fn a_saved_pick_that_was_playing_plays_on_whatever_the_mode() {
        let mut order = with_smart_pick();
        while order.current().is_some_and(|song| song.name != "pick") {
            order.advance();
        }
        let saved = order.record("provider").unwrap();

        let mut restored = super::Order::new(false);
        restored.revive(saved);

        assert_eq!(restored.current().unwrap().name, "pick");
        assert!(restored.recommended(super::QueuePosition::Current));
        assert!(restored.collection().all(|song| song.name != "pick"));
    }

    #[test]
    fn a_smart_queue_put_aside_comes_back_smart_with_its_picks() {
        let mut order = smart(8);
        order.recommend(picks(2), ());
        let held = order.clone();
        let mixed = upcoming_names(&order);

        // a session takes the queue over, and moving to the room's song unshuffles it
        order.set_closed(super::Closed::Session, true);
        order.set_shuffle(false);
        // the session is over before the queue comes back
        order.set_closed(super::Closed::Session, false);
        order.take_back(held.clone());

        assert_eq!(order.shuffle_mode(), Shuffle::Smart);
        assert_eq!(upcoming_names(&order), mixed);
        assert_eq!(pick_places(&order), [3, 7]);

        // an order still closed takes none of them back
        order.set_closed(super::Closed::Session, true);
        order.take_back(held);
        assert!(pick_places(&order).is_empty());
    }

    #[test]
    fn a_plain_queue_put_aside_comes_back_under_the_shuffle_set_now() {
        for (held_as, now) in [
            (Shuffle::On, Shuffle::Off),
            (Shuffle::Off, Shuffle::On),
            (Shuffle::On, Shuffle::On),
        ] {
            let mut order = super::Order::new(held_as);
            let songs = (0..8).map(|index| track(&index.to_string())).collect();
            order.start(songs, 0, Some(()));
            let held = order.clone();

            order.set_shuffle_mode(now);
            order.take_back(held);

            assert_eq!(order.shuffle_mode(), now, "{held_as:?}");
            assert!(pick_places(&order).is_empty());
        }
    }

    #[test]
    fn a_queue_a_session_takes_over_shares_no_pick() {
        let mut order = smart(8);
        order.recommend(picks(2), ());
        order.insert([track("p-mine")], None, super::QueuePlacement::Next);
        order.move_upcoming_to_gap(4, 1);
        let own = own_ahead(&order);

        order.set_closed(super::Closed::Session, true);

        // the mode is left on for when the session is over, and the hand-queued pick is the
        // listener's own song
        assert_eq!(order.shuffle_mode(), Shuffle::Smart);
        assert_eq!(pick_places(&order), [1]);
        let mut expected = own;
        expected.insert(1, "p0".to_owned());
        assert_eq!(upcoming_names(&order), expected);
        let shared: Vec<(Track, bool)> = order
            .shared_upcoming(usize::MAX)
            .map(|(song, queued)| (song.clone(), queued))
            .collect();
        assert!(shared.iter().all(|(song, _)| song.name != "p1"));

        // what the session shares back makes a recommendation of no song
        order.share_upcoming(shared);
        assert!(pick_places(&order).is_empty());

        // with no pick ahead there is nothing to edit
        let revision = order.revision();
        order.set_closed(super::Closed::Session, true);
        assert_eq!(order.revision(), revision);
    }

    #[test]
    fn picks_are_not_among_the_songs_the_listener_chose() {
        let mut order = smart(8);
        order.recommend(picks(2), ());
        order.move_upcoming_to_gap(3, 0);

        let chosen: Vec<&str> = order
            .chosen_upcoming()
            .map(|song| song.name.as_str())
            .collect();

        // the one queued by hand is the listener's, the other is not
        assert!(chosen.contains(&"p0"));
        assert!(!chosen.contains(&"p1"));
        assert_eq!(chosen.len(), 8);
    }

    #[test]
    fn a_layout_lasts_through_edits_and_ends_with_a_loop_a_reset_or_a_shuffle() {
        let mut order = smart(8);
        let first = order.layouts();
        order.recommend(picks(2), ());
        order.advance();
        order.insert([track("mine")], None, super::QueuePlacement::End);
        order.remove(super::QueuePosition::Upcoming(1));
        order.set_shuffle_mode(Shuffle::On);
        order.set_shuffle_mode(Shuffle::Smart);
        assert_eq!(order.layouts(), first);

        order.rewind();
        let looped = order.layouts();
        assert!(looped > first);

        order.reset();
        let reset = order.layouts();
        assert!(reset > looped);

        order.set_shuffle(false);
        let unshuffled = order.layouts();
        assert!(unshuffled > reset);

        order.start(vec![track("a"), track("b")], 0, Some(()));
        assert!(order.layouts() > unshuffled);
    }

    /// Eight songs shuffled smartly with two picks, played until the song after the first pick,
    /// so one pick is in the history and one ahead.
    fn past_a_pick() -> super::Order<()> {
        let mut order = smart(8);
        order.recommend(picks(2), ());
        for _ in 0..5 {
            order.advance();
        }
        assert_eq!(order.past().nth(4).unwrap().name, "p0");
        order
    }

    #[test]
    fn a_pick_replayed_from_the_history_comes_back_while_the_order_mixes() {
        let mut order = past_a_pick();

        order.select(super::QueuePosition::Past(1));

        let ahead = upcoming_names(&order);
        assert_eq!(ahead[2], "p0");
        assert!(order.recommended(super::QueuePosition::Upcoming(2)));
    }

    #[test]
    fn a_pick_replayed_from_the_history_stays_out_of_an_order_that_does_not_mix() {
        // shuffle off, plain shuffle and an order closed to picks
        for way in 0..3 {
            let mut order = past_a_pick();
            match way {
                0 => order.set_shuffle(false),
                1 => order.set_shuffle_mode(Shuffle::On),
                _ => order.set_closed(super::Closed::Session, true),
            }
            // a history song from before the pick, which lines up everything after it again
            order.select(super::QueuePosition::Past(1));

            assert!(pick_places(&order).is_empty());
            assert!(order.upcoming().all(|song| song.name != "p0"));
            assert!(
                order
                    .shared_upcoming(usize::MAX)
                    .all(|(song, _)| !song.name.starts_with('p'))
            );
        }
    }

    #[test]
    fn a_pick_the_listener_selects_from_the_history_plays_whatever_the_mode() {
        let mut order = past_a_pick();
        order.set_shuffle(false);

        let playing = order.select(super::QueuePosition::Past(4));

        assert_eq!(playing.unwrap().name, "p0");
        assert!(pick_places(&order).is_empty());

        // going back from it does not line it up again
        order.previous();
        assert!(order.upcoming().all(|song| song.name != "p0"));
    }

    #[test]
    fn an_order_closed_to_picks_takes_none_until_it_is_opened() {
        let mut order = smart(13);
        order.recommend(picks(1), ());
        let removed = order.remove(super::QueuePosition::Upcoming(3)).unwrap();

        order.set_closed(super::Closed::Session, true);

        assert_eq!(order.shuffle_mode(), Shuffle::Smart);
        assert!(!order.wants_recommendations());
        assert_eq!(order.recommend(picks(2), ()), 0);
        order.put_back(vec![removed]);
        assert!(pick_places(&order).is_empty());

        // opening it is no edit, and it wants picks again
        let revision = order.revision();
        order.set_closed(super::Closed::Session, false);
        assert_eq!(order.revision(), revision);
        assert!(order.wants_recommendations());
        assert_eq!(order.recommend(picks(2), ()), 2);
    }

    #[test]
    fn the_rows_a_session_shares_never_hold_a_pick() {
        let mut order = smart(8);
        order.recommend(picks(2), ());
        order.move_upcoming_to_gap(3, 0);

        // the order still mixes and holds a pick ahead, and the shared rows leave it out
        assert_eq!(pick_places(&order), [0, 7]);
        let shared: Vec<&str> = order
            .shared_upcoming_rows(usize::MAX)
            .map(|(_, song, _)| song.name.as_str())
            .collect();
        assert!(!shared.contains(&"p1"));
        // the one queued by hand is the listener's own song
        assert!(shared.contains(&"p0"));
        assert_eq!(shared.len(), 8);
    }

    #[test]
    fn shuffle_switched_off_while_a_pick_plays_goes_on_after_the_last_song_heard() {
        for mode in [Shuffle::Off, Shuffle::On] {
            let mut order = smart(6);
            order.recommend(vec![track("pick")], ());
            for _ in 0..4 {
                order.advance();
            }
            assert_eq!(order.current().unwrap().name, "pick");
            let last: usize = order.past().last().unwrap().name.parse().unwrap();
            let ahead = upcoming_names(&order);

            order.set_shuffle_mode(mode);

            assert_eq!(order.current().unwrap().name, "pick");
            match mode {
                // the collection goes on behind the last of its songs that played
                Shuffle::Off => {
                    let rest: Vec<String> = (last + 1..6).map(|at| at.to_string()).collect();
                    assert_eq!(upcoming_names(&order), rest);
                }
                // plain shuffle keeps the order it has
                _ => assert_eq!(upcoming_names(&order), ahead),
            }
        }
    }

    #[test]
    fn a_song_the_order_holds_is_no_pick_for_it() {
        let mut order = smart(13);
        order.advance();
        let unplayable = Track {
            playable: false,
            ..track("silent")
        };
        // a song of the collection, one already played, the same pick twice, one that cannot play
        let offered = vec![
            track("5"),
            track("0"),
            track("new"),
            track("new"),
            unplayable,
        ];

        assert_eq!(order.recommend(offered, ()), 1);

        assert_eq!(pick_places(&order).len(), 1);
        assert!(holds(&order, "new"));
        // nor is a pick already ahead offered a second time by a later draw
        assert_eq!(order.recommend(vec![track("new"), track("newer")], ()), 1);
        assert_eq!(
            order.upcoming().filter(|song| song.name == "new").count(),
            1
        );
    }

    #[test]
    fn suggestions_leave_out_a_song_that_is_ahead_as_a_pick() {
        let mut order = smart(8);
        order.recommend(picks(2), ());

        // a batch asked for before the picks were mixed in names one of them
        order.suggest(vec![track("p0"), track("s1")], ());
        let similar: Vec<&str> = order.similar().map(|song| song.name.as_str()).collect();
        assert_eq!(similar, ["s1"]);

        order.extend_similar(vec![track("p1"), track("s2")], ());
        let similar: Vec<&str> = order.similar().map(|song| song.name.as_str()).collect();
        assert_eq!(similar, ["s1", "s2"]);
        assert_eq!(pick_places(&order), [3, 7]);
    }

    #[test]
    fn suggestions_without_smart_shuffle_go_in_as_they_always_did() {
        for mode in [Shuffle::Off, Shuffle::On] {
            let mut order = super::Order::new(mode);
            let songs = (0..4).map(|index| track(&index.to_string())).collect();
            order.start(songs, 0, Some(()));
            order.insert([track("mine")], None, super::QueuePlacement::Next);

            // songs the order holds already are the asker's to leave out, as before
            order.suggest(vec![track("2"), track("mine"), track("s1")], ());
            let similar: Vec<&str> = order.similar().map(|song| song.name.as_str()).collect();
            assert_eq!(similar, ["2", "mine", "s1"]);

            order.extend_similar(vec![track("3"), track("s1")], ());
            assert_eq!(order.similar().count(), 5);

            // and a new batch replaces the old one whole
            order.suggest(vec![track("s9")], ());
            let similar: Vec<&str> = order.similar().map(|song| song.name.as_str()).collect();
            assert_eq!(similar, ["s9"]);
        }
    }

    /// Twelve songs shuffled smartly with picks `p0` and `p1` behind the third and the sixth of
    /// the eleven ahead, and room for a third pick after them.
    fn two_picks() -> super::Order<()> {
        let mut order = smart(12);
        order.recommend(picks(2), ());
        assert_eq!(pick_places(&order), [3, 7]);
        order
    }

    #[test]
    fn undo_puts_a_pick_and_the_song_behind_it_back_where_they_were() {
        // the song behind the pick first, then the pick
        let mut order = two_picks();
        let before = upcoming_names(&order);
        let song = order.remove(super::QueuePosition::Upcoming(4)).unwrap();
        let pick = order.remove(super::QueuePosition::Upcoming(3)).unwrap();
        order.put_back(vec![song, pick]);
        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [3, 7]);

        // the pick first, then the song that stood behind it
        let mut order = two_picks();
        let before = upcoming_names(&order);
        let pick = order.remove(super::QueuePosition::Upcoming(3)).unwrap();
        let song = order.remove(super::QueuePosition::Upcoming(3)).unwrap();
        order.put_back(vec![pick, song]);
        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [3, 7]);
    }

    #[test]
    fn undo_puts_back_picks_at_the_start_the_middle_and_the_end_with_everything_else() {
        let mixed = || {
            let mut order = smart(13);
            order.recommend(picks(4), ());
            for _ in 0..3 {
                order.advance();
            }
            // p0 is next, p1 and p2 are in the middle and p3 is last
            assert_eq!(pick_places(&order), [0, 4, 8, 12]);
            order
        };

        // everything at once
        let mut order = mixed();
        let before = upcoming_names(&order);
        let cleared = order.clear_upcoming();
        order.put_back(cleared);
        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [0, 4, 8, 12]);

        // one by one, from the end, the middle and the start, picks and songs alike
        let mut order = mixed();
        let before = upcoming_names(&order);
        let mut removed = Vec::new();
        for at in [12, 9, 4, 4, 0, 0] {
            removed.push(order.remove(super::QueuePosition::Upcoming(at)).unwrap());
        }
        order.put_back(removed);
        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [0, 4, 8, 12]);
    }

    /// [`two_picks`] with the song behind the first pick taken out and then the pick, the names
    /// ahead before that without the pick, and the two removals in the order they were made.
    fn pick_taken() -> (super::Order<()>, Vec<String>, Vec<super::Removed<()>>) {
        let mut order = two_picks();
        let mut without = upcoming_names(&order);
        without.retain(|name| name != "p0");
        let song = order.remove(super::QueuePosition::Upcoming(4)).unwrap();
        let pick = order.remove(super::QueuePosition::Upcoming(3)).unwrap();
        (order, without, vec![song, pick])
    }

    #[test]
    fn undo_leaves_a_pick_out_once_the_order_no_longer_mixes() {
        for way in 0..3 {
            let (mut order, mut without, removed) = pick_taken();
            match way {
                0 => order.set_shuffle_mode(Shuffle::On),
                1 => order.set_closed(super::Closed::Session, true),
                _ => order.set_closed(super::Closed::Device, true),
            }
            // the other pick went as the order stopped mixing
            without.retain(|name| name != "p1");

            order.put_back(removed);

            // the song is back where it stood, and no pick is
            assert_eq!(upcoming_names(&order), without, "{way}");
        }
    }

    #[test]
    fn undo_leaves_a_pick_out_once_another_was_mixed_in() {
        let (mut order, mut without, removed) = pick_taken();
        // the radio's next pick goes in behind the third song after the last one
        assert_eq!(order.recommend(vec![track("later")], ()), 1);
        let at = order.upcoming().position(|song| song.name == "later");
        without.insert(at.unwrap() + 1, "later".to_owned());

        order.put_back(removed);

        assert_eq!(upcoming_names(&order), without);
    }

    #[test]
    fn undo_leaves_a_pick_out_when_the_radio_gave_its_song_again() {
        let mut order = with_smart_pick();
        let ahead = upcoming_names(&order);
        let removed = order.remove(super::QueuePosition::Upcoming(3)).unwrap();
        // the queue is short of picks again, and the same song is mixed in where it stood
        assert_eq!(order.recommend(vec![track("pick")], ()), 1);

        order.put_back(vec![removed]);

        assert_eq!(upcoming_names(&order), ahead);
        assert_eq!(pick_places(&order), [3]);
    }

    #[test]
    fn undo_leaves_a_pick_out_when_its_song_is_ahead_as_a_suggestion() {
        let (mut order, mut without, removed) = pick_taken();
        // a batch asked for after the pick was taken out may bring its song
        order.suggest(vec![track("p0"), track("s1")], ());
        without.extend(["p0".to_owned(), "s1".to_owned()]);

        order.put_back(removed);

        assert_eq!(upcoming_names(&order), without);
        assert_eq!(pick_places(&order), [6]);
    }

    #[test]
    fn undo_leaves_a_pick_out_when_the_listener_queued_its_song() {
        let (mut order, mut without, removed) = pick_taken();
        order.insert([track("p0")], None, super::QueuePlacement::Last);
        without.push("p0".to_owned());

        order.put_back(removed);

        assert_eq!(upcoming_names(&order), without);
        assert_eq!(pick_places(&order), [6]);
    }

    #[test]
    fn undo_leaves_a_pick_out_of_another_layout() {
        let (mut order, without, removed) = pick_taken();
        // off and on again is another shuffle of the collection
        order.set_shuffle_mode(Shuffle::Off);
        order.set_shuffle_mode(Shuffle::Smart);

        order.put_back(removed);

        assert!(pick_places(&order).is_empty());
        let mut ahead = upcoming_names(&order);
        ahead.sort();
        let mut own: Vec<String> = without.into_iter().filter(|name| name != "p1").collect();
        own.sort();
        assert_eq!(ahead, own);
    }

    #[test]
    fn another_device_is_told_no_pick_and_closes_the_order_to_them() {
        let mut order = two_picks();
        let own = own_ahead(&order);

        // what the engine here lines up has the picks, and what a device is told has not
        assert_eq!(order.connect_upcoming().count(), 13);
        let told: Vec<String> = order.reported_upcoming().map(|row| row.id).collect();
        assert_eq!(told, own);

        // playback goes to the device
        order.set_closed(super::Closed::Device, true);
        assert_eq!(upcoming_names(&order), own);
        assert_eq!(order.shuffle_mode(), Shuffle::Smart);
        assert!(!order.wants_recommendations());
        assert_eq!(order.recommend(vec![track("late")], ()), 0);

        // and comes back
        order.set_closed(super::Closed::Device, false);
        assert!(order.wants_recommendations());
        assert_eq!(order.recommend(vec![track("fresh")], ()), 1);
    }

    #[test]
    fn an_order_stays_closed_while_either_reason_stands() {
        let mut order = two_picks();
        order.set_closed(super::Closed::Session, true);
        order.set_closed(super::Closed::Device, true);

        order.set_closed(super::Closed::Session, false);
        assert!(!order.wants_recommendations());
        order.set_closed(super::Closed::Device, false);
        assert!(order.wants_recommendations());
    }

    #[test]
    fn a_song_that_was_a_pick_here_is_the_devices_own_when_playback_comes_back() {
        // smart shuffle mixes x into a playlist, and playback goes to another device
        let mut order = smart(8);
        order.recommend(vec![track("x")], ());
        order.set_closed(super::Closed::Device, true);
        assert!(!holds(&order, "x"));

        // there the listener starts another playlist, which has x as its own song, and the
        // device hands it back as bare rows
        let other: Vec<Track> = ["b0", "x", "b1", "b2"].map(track).to_vec();
        order.start(other.clone(), 0, None);
        let rows = |song: &Track| music::connect::QueuedTrack::new(song.name.clone(), false);
        let window = other[1..]
            .iter()
            .map(|song| (song.clone(), rows(song)))
            .collect();
        order.replace_remote(
            Vec::new(),
            Some(rows(&other[0])),
            window,
            super::Reach::Handed,
        );
        order.set_closed(super::Closed::Device, false);

        assert!(pick_places(&order).is_empty());
        assert_eq!(order.collection().count(), 4);
        // so it stays through a loop and when shuffle goes off
        let mut looped = order.clone();
        looped.rewind();
        assert!(holds(&looped, "x"));
        order.set_shuffle(false);
        assert_eq!(upcoming_names(&order), ["x", "b1", "b2"]);
    }

    #[test]
    fn a_window_another_device_sends_back_leaves_the_picks_it_was_never_told() {
        let mut order = two_picks();
        let own = own_ahead(&order);
        let window: Vec<_> = order
            .upcoming()
            .filter(|song| !song.name.starts_with('p'))
            .cloned()
            .zip(order.reported_upcoming())
            .collect();
        assert_eq!(window.len(), 11);

        let current = order.connect_current();
        let reach = super::Reach::Reported {
            past: 0,
            upcoming: 200,
        };
        order.replace_remote(Vec::new(), current, window, reach);

        // the rows it named are as they were, and the picks are still here and still picks
        assert_eq!(own_ahead(&order), own);
        assert_eq!(pick_places(&order).len(), 2);
        assert!(order.collection().all(|song| !song.name.starts_with('p')));
    }

    #[test]
    fn undo_leaves_a_pick_out_once_the_queue_has_moved_on() {
        let mut order = two_picks();
        let pick = order.remove(super::QueuePosition::Upcoming(3)).unwrap();
        order.advance();
        let ahead = upcoming_names(&order);

        order.put_back(vec![pick]);

        // the pick stays out and nothing else moves
        assert_eq!(upcoming_names(&order), ahead);
        assert_eq!(pick_places(&order), [5]);
    }

    #[test]
    fn undo_after_the_queue_moved_on_brings_back_the_song_and_not_the_pick() {
        let (mut order, _, removed) = pick_taken();
        order.advance();
        let mut expected = upcoming_names(&order);
        let song = removed[0].name().to_owned();
        // the song goes back by its old index, as any row does after an advance, counted with
        // the pick that stood before it and is held there until the song is back
        expected.insert(3, song);

        order.put_back(removed);

        assert_eq!(upcoming_names(&order), expected);
        assert_eq!(pick_places(&order), [5]);
    }

    #[test]
    fn undo_puts_a_pick_back_while_the_same_row_plays() {
        let mut order = two_picks();
        let before = upcoming_names(&order);
        let pick = order.remove(super::QueuePosition::Upcoming(3)).unwrap();
        // pausing, seeking and repeat are not the queue's and leave the row playing as it is,
        // and so does an edit elsewhere in the queue
        order.move_upcoming_to_gap(10, 12);
        order.move_upcoming_to_gap(11, 10);

        order.put_back(vec![pick]);

        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [3, 7]);
    }

    #[test]
    fn nothing_is_mixed_in_between_a_removal_and_its_undo() {
        // the last song and then the pick are taken out of A B C P D E
        let mut order = smart(6);
        order.recommend(vec![track("pick")], ());
        let before = upcoming_names(&order);
        let last = order.remove(super::QueuePosition::Upcoming(5)).unwrap();
        // whoever offers the Undo makes mixing wait from the first removal on
        assert!(order.set_paused(true));
        let pick = order.remove(super::QueuePosition::Upcoming(3)).unwrap();

        // the queue is short of picks now, and neither wants nor takes one
        assert!(!order.wants_recommendations());
        let revision = order.revision();
        assert_eq!(order.recommend(vec![track("other")], ()), 0);
        assert_eq!(order.revision(), revision);

        order.put_back(vec![last, pick]);

        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [3]);
    }

    #[test]
    fn a_suggestion_and_a_pick_taken_out_come_back_as_they_were() {
        // A B C P X Y, with X and Y suggested
        let mut order = with_smart_pick();
        order.suggest(vec![track("x"), track("y")], ());
        let before = upcoming_names(&order);
        let suggestion = order.remove(super::QueuePosition::Upcoming(4)).unwrap();
        order.set_paused(true);
        let pick = order.remove(super::QueuePosition::Upcoming(3)).unwrap();

        // the radio's next pick is the song of the suggestion taken out, which waits
        assert_eq!(order.recommend(vec![track("x")], ()), 0);

        order.put_back(vec![suggestion, pick]);

        assert_eq!(upcoming_names(&order), before);
        assert_eq!(pick_places(&order), [3]);
        let similar: Vec<&str> = order.similar().map(|song| song.name.as_str()).collect();
        assert_eq!(similar, ["x", "y"]);
    }

    #[test]
    fn mixing_that_waited_goes_on_once_the_offer_is_over() {
        let mut order = two_picks();
        let ahead = upcoming_names(&order);
        order.set_paused(true);

        // waiting takes nothing out, and a draw that lands meanwhile changes nothing
        assert_eq!(upcoming_names(&order), ahead);
        assert_eq!(order.recommend(vec![track("late")], ()), 0);
        assert_eq!(upcoming_names(&order), ahead);
        for _ in 0..4 {
            order.advance();
        }
        assert!(!order.wants_recommendations());

        // the offer ends unused, and the next want fills the gap
        assert!(order.set_paused(false));
        assert!(!order.set_paused(false));
        assert!(order.wants_recommendations());
        assert_eq!(order.recommend(vec![track("late")], ()), 1);
        assert!(holds(&order, "late"));
    }

    #[test]
    fn waiting_and_closing_stand_apart() {
        // made to wait, then closed: closing still takes the picks out
        let mut order = two_picks();
        let own = own_ahead(&order);
        order.set_paused(true);
        order.set_closed(super::Closed::Device, true);
        assert_eq!(upcoming_names(&order), own);
        order.set_closed(super::Closed::Device, false);
        assert!(!order.wants_recommendations());
        order.set_paused(false);
        assert!(order.wants_recommendations());

        // closed, then made to wait: neither alone lets a pick in
        let mut order = two_picks();
        order.set_closed(super::Closed::Session, true);
        order.set_paused(true);
        order.set_paused(false);
        assert!(!order.wants_recommendations());
        assert_eq!(order.recommend(vec![track("late")], ()), 0);
        order.set_paused(true);
        order.set_closed(super::Closed::Session, false);
        assert!(!order.wants_recommendations());
        order.set_paused(false);
        assert!(order.wants_recommendations());
    }

    #[test]
    fn clear_upcoming_detaches_station_and_undo_restores_it() {
        let mut order = super::Order::new(false);
        order.start(
            vec![track("seed"), track("a"), track("b")],
            0,
            Some("radio"),
        );
        order.suggest(vec![track("sim")], "similar");
        let station =
            crate::station::Station::of("radio", crate::station::Next::Provider("more".to_owned()));
        order.follow(station.clone());
        assert!(order.can_clear());
        let page = order.station_generation();

        let taken = order.clear_upcoming();

        assert!(!taken.is_empty());
        assert_eq!(taken.len(), 2);
        assert_eq!(order.station(), None);
        assert_ne!(order.station_generation(), page);
        let names = |order: &super::Order<&str>| {
            order
                .upcoming()
                .map(|track| track.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&order), ["sim"]);
        assert!(!order.can_clear());
        // a second clear with only suggestions left is a no-op
        let revision = order.revision();
        assert!(order.clear_upcoming().is_empty());
        assert_eq!(order.revision(), revision);

        order.put_back(taken);

        assert_eq!(names(&order), ["a", "b", "sim"]);
        assert_eq!(order.station(), Some(&station));
        assert!(order.can_clear());
    }

    #[test]
    fn can_clear_and_undo_cover_a_station_with_nothing_queued_ahead() {
        let mut order = super::Order::new(false);
        order.start(vec![track("seed")], 0, Some("radio"));
        let station =
            crate::station::Station::of("radio", crate::station::Next::Provider("more".to_owned()));
        assert!(!order.can_clear());
        order.follow(station.clone());
        assert!(order.can_clear());

        let before = order.revision();
        let taken = order.clear_upcoming();

        assert!(!taken.is_empty());
        assert_eq!(taken.len(), 0);
        assert_eq!(order.station(), None);
        assert!(!order.can_clear());
        assert_ne!(order.revision(), before);

        let cleared = order.revision();
        order.put_back(taken);

        assert_eq!(order.station(), Some(&station));
        assert!(order.can_clear());
        assert_ne!(order.revision(), cleared);
    }

    #[test]
    fn undo_never_attaches_cleared_station_to_another_or_finished_queue() {
        let cleared_radio = || {
            let mut order = super::Order::new(false);
            order.start(vec![track("seed"), track("a")], 0, Some("radio"));
            let station = crate::station::Station::of(
                "radio",
                crate::station::Next::Provider("more".to_owned()),
            );
            order.follow(station);
            let taken = order.clear_upcoming();
            (order, taken)
        };

        // replaced by another collection
        let (mut order, taken) = cleared_radio();
        order.start(vec![track("x")], 0, Some("album"));
        order.put_back(taken);
        assert_eq!(order.station(), None);

        // replaced by a fresh start of the same radio
        let (mut order, taken) = cleared_radio();
        order.start(vec![track("seed")], 0, Some("radio"));
        order.put_back(taken);
        assert_eq!(order.station(), None);

        // replaced by another active station
        let (mut order, taken) = cleared_radio();
        order.start(vec![track("y")], 0, Some("other-radio"));
        let other = crate::station::Station::of(
            "other-radio",
            crate::station::Next::Provider("other".to_owned()),
        );
        order.follow(other.clone());
        order.put_back(taken);
        assert_eq!(order.station(), Some(&other));

        // queue ended before Undo, even if a past song is replayed afterwards
        let (mut order, taken) = cleared_radio();
        order.finish();
        order.previous();
        order.put_back(taken);
        assert_eq!(order.station(), None);

        // moved into radio suggestions before Undo (songs still restore, station does not)
        let mut order = super::Order::new(false);
        order.start(vec![track("seed"), track("a")], 0, Some("radio"));
        order.suggest(vec![track("sim")], "similar");
        order.follow(crate::station::Station::of(
            "radio",
            crate::station::Next::Provider("more".to_owned()),
        ));
        let taken = order.clear_upcoming();
        order.advance();
        order.put_back(taken);
        assert_eq!(order.station(), None);
        assert_eq!(
            order
                .upcoming()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["a"]
        );

        // origin forgotten before Undo
        let (mut order, taken) = cleared_radio();
        assert!(order.forget_origins(|origin| *origin == "radio"));
        order.put_back(taken);
        assert_eq!(order.station(), None);
    }

    #[test]
    fn reaching_suggestions_or_relaunching_leaves_no_station() {
        let radio = || {
            let mut order = super::Order::new(false);
            order.start(vec![track("seed")], 0, Some("radio"));
            order.suggest(vec![track("sim")], "similar");
            order.follow(crate::station::Station::of(
                "radio",
                crate::station::Next::Provider("more".to_owned()),
            ));
            order
        };

        let mut order = radio();
        order.advance();
        assert_eq!(order.station(), None);

        let mut order = radio();
        order.select(super::QueuePosition::Upcoming(0));
        assert_eq!(order.station(), None);

        let mut order = radio();
        order.clear_upcoming();
        let saved = order.record("test").unwrap();
        let mut revived = super::Order::new(false);
        revived.revive(saved);
        assert_eq!(revived.station(), None);
        assert_eq!(revived.upcoming().len(), 0);
    }

    #[test]
    fn advance_station_progresses_cursor_and_dry_count_after_source_changes() {
        let mut order = super::Order::new(false);
        order.start(vec![track("seed")], 0, Some("radio"));
        let first =
            crate::station::Station::of("radio", crate::station::Next::Provider("p1".to_owned()));
        order.follow(first.clone());

        // Hand-queue an album, advance into it, remove the original radio song from history,
        // and rewind so the queue's collection origin now names the album.
        order.insert(
            vec![track("alb-1"), track("alb-2")],
            Some("album"),
            super::QueuePlacement::End,
        );
        order.advance();
        order.remove(super::QueuePosition::Past(0));
        assert!(order.rewind().is_some());
        assert_eq!(order.context_origin(), Some(&"album"));
        assert_eq!(order.station(), Some(&first));

        // Clear and Undo still restore the surviving station after the collection origin changed.
        let cleared = order.clear_upcoming();
        assert_eq!(order.station(), None);
        assert!(order.can_restore_station(&cleared));
        order.put_back(cleared);
        assert_eq!(order.station(), Some(&first));

        // Even with the changed collection origin, advancing from the asked station moves
        // the continuation and dry count forward and stops once dry runs out.
        let second = first
            .clone()
            .landed(0, Some(crate::station::Next::Provider("p2".to_owned())))
            .unwrap();
        assert!(order.advance_station(&first, Some(second.clone())));
        assert_eq!(order.station(), Some(&second));

        // A stale callback naming the previous cursor is refused.
        let stale = first
            .clone()
            .landed(1, Some(crate::station::Next::Provider("stale".to_owned())))
            .unwrap();
        assert!(!order.advance_station(&first, Some(stale)));
        assert_eq!(order.station(), Some(&second));

        let third = second
            .clone()
            .landed(0, Some(crate::station::Next::Provider("p3".to_owned())))
            .unwrap();
        assert!(order.advance_station(&second, Some(third.clone())));
        assert_eq!(order.station(), Some(&third));

        assert!(
            third
                .clone()
                .landed(0, Some(crate::station::Next::Provider("p4".to_owned())))
                .is_none()
        );
        assert!(order.advance_station(&third, None));
        assert_eq!(order.station(), None);
    }

    #[test]
    fn finish_invalidates_station_generation_and_refuses_refill_advance() {
        let mut order = super::Order::new(false);
        order.start(vec![track("seed")], 0, Some("radio"));
        let station =
            crate::station::Station::of("radio", crate::station::Next::Provider("p1".to_owned()));
        order.follow(station.clone());
        let page = order.station_generation();
        let entries = order.generation();

        order.finish();

        assert_eq!(order.station(), None);
        assert_ne!(order.station_generation(), page);
        assert_eq!(order.generation(), entries);
        let next = station
            .clone()
            .landed(1, Some(crate::station::Next::Provider("p2".to_owned())))
            .unwrap();
        assert!(!order.advance_station(&station, Some(next)));
        assert_eq!(order.station(), None);
    }

    #[test]
    fn station_ownership_across_session_and_remote_updates() {
        let radio = || {
            let mut order = super::Order::new(false);
            order.start(vec![track("seed"), track("a")], 0, Some("radio"));
            let station = crate::station::Station::of(
                "radio",
                crate::station::Next::Provider("p1".to_owned()),
            );
            order.follow(station.clone());
            (order, station)
        };

        // Leaving a listen-together session restores the personal queue without its old station,
        // and keeps `station_generation` moving monotonically forward.
        let (held, _) = radio();
        let mut session = super::Order::new(false);
        session.start(vec![track("host")], 0, Some("session"));
        session.finish();
        session.start(vec![track("host-2")], 0, Some("session"));
        let before_take_back = session.station_generation();
        session.take_back(held);
        assert_eq!(session.station(), None);
        assert!(session.station_generation() > before_take_back);

        // Sharing upcoming tracks in a session keeps a live station, but invalidates an
        // earlier Clear Undo snapshot.
        let (mut order, station) = radio();
        order.share_upcoming(vec![(track("a"), false)]);
        assert_eq!(order.station(), Some(&station));

        let (mut order, _) = radio();
        let taken = order.clear_upcoming();
        order.share_upcoming(vec![(track("shared"), true)]);
        order.put_back(taken);
        assert_eq!(order.station(), None);

        // A remote handover drops the station; a reported remote edit keeps a live station
        // while invalidating an earlier Clear Undo snapshot.
        let (mut order, _) = radio();
        order.replace_remote(Vec::new(), None, Vec::new(), super::Reach::Handed);
        assert_eq!(order.station(), None);

        let (mut order, station) = radio();
        order.replace_remote(
            Vec::new(),
            None,
            Vec::new(),
            super::Reach::Reported {
                past: 10,
                upcoming: 10,
            },
        );
        assert_eq!(order.station(), Some(&station));

        let (mut order, _) = radio();
        let taken = order.clear_upcoming();
        order.replace_remote(
            Vec::new(),
            None,
            Vec::new(),
            super::Reach::Reported {
                past: 10,
                upcoming: 10,
            },
        );
        order.put_back(taken);
        assert_eq!(order.station(), None);
    }

    #[test]
    fn start_generation_matches_main_except_clear_and_finish() {
        let mut order = super::Order::new(false);
        order.start(vec![track("a"), track("b"), track("c")], 0, Some("album"));

        // Clear and natural finish do not invalidate a pending explicit radio start.
        let before = order.start_generation();
        let page = order.station_generation();
        order.clear_upcoming();
        assert_eq!(order.start_generation(), before);
        assert_ne!(order.station_generation(), page);

        let page = order.station_generation();
        order.finish();
        assert_eq!(order.start_generation(), before);
        assert_ne!(order.station_generation(), page);

        // Every other event that bumped `station_generation` on main bumps `start_generation`:
        // 1. rewind (Restart finished queue / Repeat All)
        let before = order.start_generation();
        assert!(order.rewind().is_some());
        assert_ne!(order.start_generation(), before);

        // 2. start (via fill)
        let before = order.start_generation();
        order.start(vec![track("a"), track("b")], 0, Some("album"));
        assert_ne!(order.start_generation(), before);

        // 3. reset (via fill)
        order.remove(super::QueuePosition::Upcoming(0));
        let before = order.start_generation();
        order.reset();
        assert_ne!(order.start_generation(), before);

        // 4. reset keeping a hand-queued song current (via fill_around)
        order.insert(
            vec![track("hand")],
            Some("hand"),
            super::QueuePlacement::Next,
        );
        order.advance();
        let before = order.start_generation();
        order.reset();
        assert_ne!(order.start_generation(), before);

        // 5. remove_tracks removing the current occurrence
        let current_id = order.current().unwrap().id.clone().unwrap();
        let before = order.start_generation();
        assert!(order.remove_tracks(&[current_id]));
        assert_ne!(order.start_generation(), before);

        // 6. share_upcoming
        let before = order.start_generation();
        order.share_upcoming(vec![(track("s"), false)]);
        assert_ne!(order.start_generation(), before);

        // 7. replace_remote
        let before = order.start_generation();
        order.replace_remote(
            Vec::new(),
            None,
            Vec::new(),
            super::Reach::Reported {
                past: 10,
                upcoming: 10,
            },
        );
        assert_ne!(order.start_generation(), before);

        // 8. take_back
        let held = order.clone();
        let before = order.start_generation();
        order.take_back(held);
        assert!(order.start_generation() > before);

        // 9. purge
        order.start(vec![track("p")], 0, Some("album"));
        let before = order.start_generation();
        order.purge();
        assert_ne!(order.start_generation(), before);

        // 10. revive
        order.start(vec![track("r")], 0, Some("album"));
        let saved = order.record("test").unwrap();
        let before = order.start_generation();
        order.revive(saved);
        assert_ne!(order.start_generation(), before);

        // 11. empty
        let before = order.start_generation();
        order.empty();
        assert_ne!(order.start_generation(), before);
    }
}
