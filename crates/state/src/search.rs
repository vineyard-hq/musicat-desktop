use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::mem::DropGuard;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use gpui::{App, Context, Entity, Subscription, Task};
use music::features::ArtistProfiles;
use music::link::{self, Linked};
use music::text::{fold_into, fold_non_ascii};
use music::{
    Album, ArtistRef, Found, ItemId, MusicApi, Playlist, SavedArtist, SearchPart, SearchPriority,
    Track, TrackId,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::{
    Io, Library, LibraryPart, Musicat, Network, Outside, Peek, Session, SessionEvent, Shelf,
    YOUTUBE_SOURCE, join,
};

/// How long typing pauses before the query is asked, so each keystroke does not send a request.
const TYPING_PAUSE: Duration = Duration::from_millis(250);
/// How long a burst of library pages settles before the results are ranked against them again.
const LIBRARY_PAUSE: Duration = Duration::from_millis(250);
/// How long provider answers can supply results when the same query is asked again.
const RECENT_FOR: Duration = Duration::from_secs(5 * 60);
/// How many recent provider answers one search keeps.
const RECENT_ANSWERS: usize = 32;
/// How long an outside service gets to answer before its section says it could not, so a slow
/// one never holds a search open.
const OUTSIDE_WAIT: Duration = Duration::from_secs(10);
/// How many artists' portraits are remembered between searches.
const KEPT_PORTRAITS: usize = 512;
/// How many rows a background rank scans between cancellation checks.
const CANCEL_STRIDE: usize = 256;
const LIMIT: usize = 20;
const EXACT: u32 = 100;
const PREFIX: u32 = 80;
const WORD: u32 = 60;
const INSIDE: u32 = 40;
const LOOSE_PENALTY: u32 = 2;
const TITLE: u32 = 3;
const ARTIST: u32 = 2;
const ALBUM: u32 = 1;
const NAME: u32 = 1;
const TOP: u32 = 95;
const TAIL: u32 = 35;
const DERIVED: u32 = 80;
const MINE: u32 = 60;
/// Monotonic counter stamped when a provider search request starts, so a late older quick result
/// never overwrites a fresher full-page answer (complete or partial) for the same query.
static ANSWER_REVISION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Song,
    Artist,
    Album,
    Playlist,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Song, Kind::Artist, Kind::Album, Kind::Playlist];
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArtistHit {
    pub name: String,
    pub id: Option<ItemId>,
    pub cover: Option<String>,
    pub saved: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlbumHit {
    pub id: ItemId,
    pub name: String,
    pub artists: String,
    pub artist_refs: Vec<ArtistRef>,
    pub cover: Option<String>,
    pub year: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaylistHit {
    pub id: ItemId,
    pub name: String,
    pub owner: String,
    pub cover: Option<String>,
}

/// One result of a search. The search history keeps these too, so it serializes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Hit {
    Song(Box<Track>),
    Artist(ArtistHit),
    Album(AlbumHit),
    Playlist(PlaylistHit),
}

impl Hit {
    fn priority(&self) -> SearchPriority {
        match self {
            Self::Song(track) => track.search_priority(),
            Self::Artist(artist) => SearchPriority::for_item(artist.id.as_ref()),
            Self::Album(album) => SearchPriority::for_item(Some(&album.id)),
            Self::Playlist(list) => SearchPriority::for_item(Some(&list.id)),
        }
    }

    /// The page the hit opens that is worth reading ahead while the pointer rests on it.
    pub fn peek(&self) -> Option<Peek> {
        match self {
            Hit::Artist(artist) => artist.id.clone().map(Peek::Artist),
            Hit::Album(album) => Some(Peek::Album(album.id.clone())),
            Hit::Playlist(list) => Some(Peek::Playlist(list.id.clone(), 0)),
            Hit::Song(_) => None,
        }
    }

    pub fn kind(&self) -> Kind {
        match self {
            Hit::Song(_) => Kind::Song,
            Hit::Artist(_) => Kind::Artist,
            Hit::Album(_) => Kind::Album,
            Hit::Playlist(_) => Kind::Playlist,
        }
    }

    /// The provider id of what the hit opens. A song or an artist the provider gave no id has
    /// none, and neither has a station, which belongs to no provider. The search history does
    /// not keep such a hit.
    pub fn id(&self) -> Option<Cow<'_, str>> {
        match self {
            Hit::Song(track) => track.id.as_ref().map(|id| Cow::Owned(id.to_string())),
            Hit::Artist(artist) => artist.id.as_ref().map(|id| Cow::Borrowed(id.as_str())),
            Hit::Album(album) => Some(Cow::Borrowed(album.id.as_str())),
            Hit::Playlist(list) => Some(Cow::Borrowed(list.id.as_str())),
        }
    }

    /// Whether the hit is something of the music folder.
    pub fn is_local(&self) -> bool {
        match self {
            Hit::Song(track) => track.id.as_ref().is_some_and(TrackId::is_local),
            Hit::Artist(artist) => artist.id.as_ref().is_some_and(ItemId::is_local),
            Hit::Album(album) => album.id.is_local(),
            Hit::Playlist(list) => list.id.is_local(),
        }
    }

    /// Tells one hit from another across answers and in the history, by kind and id, or by
    /// name when there is no id.
    pub fn key(&self) -> String {
        let (kind, name) = match self {
            Hit::Song(track) => ("song", &track.name),
            Hit::Artist(artist) => ("artist", &artist.name),
            Hit::Album(album) => ("album", &album.name),
            Hit::Playlist(list) => ("playlist", &list.name),
        };
        format!("{kind}:{}", self.id().unwrap_or(Cow::Borrowed(name)))
    }

    /// Files the hit at the top of the search history of the provider it belongs to. A hit
    /// without an id is not kept.
    pub fn remember(&self, cx: &mut App) {
        let musicat = Musicat::global(cx);
        let session = musicat.session.read(cx);
        let slug = match self {
            Hit::Song(track) => track.id.as_ref().and_then(|id| {
                if id.is_outside() && session.catalog_shelf(id).is_some() {
                    return session.streaming_slug();
                }
                session.track_slug(id)
            }),
            Hit::Artist(artist) => artist.id.as_ref().and_then(|id| session.slug_for(id)),
            Hit::Album(album) => session.slug_for(&album.id),
            Hit::Playlist(list) => session.slug_for(&list.id),
        };
        let Some(scope) = musicat
            .pins
            .read(cx)
            .scopes(cx)
            .into_iter()
            .find(|scope| Some(scope.slug()) == slug)
        else {
            return;
        };
        let hit = self.clone();
        musicat
            .settings
            .clone()
            .update(cx, |settings, cx| settings.remember_pick(scope, hit, cx));
    }

    /// Drops the hit from the search history.
    pub fn forget(&self, cx: &mut App) {
        let key = self.key();
        let scopes = Musicat::global(cx).pins.read(cx).scopes(cx);
        Musicat::global(cx)
            .settings
            .clone()
            .update(cx, |settings, cx| settings.forget_pick(&scopes, &key, cx));
    }

    /// What the listener chose out of searches on the providers signed in now, newest first.
    pub fn recent(cx: &App) -> Vec<Hit> {
        let musicat = Musicat::global(cx);
        let scopes = musicat.pins.read(cx).scopes(cx);
        musicat.settings.read(cx).picks(&scopes)
    }

    /// Drops every recent search of the providers signed in now from the search history.
    pub fn clear_recent(cx: &mut App) {
        let musicat = Musicat::global(cx);
        let scopes = musicat.pins.read(cx).scopes(cx);
        musicat
            .settings
            .clone()
            .update(cx, |settings, cx| settings.clear_picks(&scopes, cx));
    }
}

/// What the provider answered a search with, before it is ranked against the library.
#[derive(Clone, Default)]
pub(crate) struct Catalog {
    pub(crate) tracks: Vec<Track>,
    pub(crate) albums: Vec<Album>,
    pub(crate) playlists: Vec<Playlist>,
    pub(crate) artists: Vec<SavedArtist>,
}

/// Only the categories this request has actually delivered. A following search
/// can have a different cached answer, even when both share the same library.
#[derive(Clone, Default)]
struct PreviewParts {
    tracks: Option<Vec<Track>>,
    albums: Option<Vec<Album>>,
    playlists: Option<Vec<Playlist>>,
    artists: Option<Vec<SavedArtist>>,
}

impl PreviewParts {
    fn apply_part(&mut self, part: SearchPart) {
        match part {
            SearchPart::Tracks(rows) => self.tracks = Some(rows),
            SearchPart::Albums(rows) => self.albums = Some(rows),
            SearchPart::Artists(rows) => self.artists = Some(rows),
            SearchPart::Playlists(rows) => self.playlists = Some(rows),
        }
    }

    fn over(&self, retained: &Catalog) -> Catalog {
        Catalog {
            tracks: self.tracks.as_ref().unwrap_or(&retained.tracks).clone(),
            albums: self.albums.as_ref().unwrap_or(&retained.albums).clone(),
            playlists: self
                .playlists
                .as_ref()
                .unwrap_or(&retained.playlists)
                .clone(),
            artists: self.artists.as_ref().unwrap_or(&retained.artists).clone(),
        }
    }
}

impl Catalog {
    /// The found songs whose credits and album may stand as cards of their own, leaving out
    /// what a guest catalogue found.
    fn card_tracks(&self) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(|track| lends_cards(track, false))
    }

    /// A credit without an ID joins the first streaming artist with that name, as in Tallies.
    fn credits_artist(&self, artist: &ArtistHit) -> bool {
        let named = self
            .artists
            .iter()
            .find(|row| row.name == artist.name && !row.id.is_local());
        self.card_tracks()
            .flat_map(|track| track.artist_refs.iter())
            .any(|credit| {
                !credit.channel
                    && match &credit.id {
                        Some(id) => artist.id.as_ref() == Some(id),
                        None => {
                            credit.name == artist.name
                                && named.map(|row| &row.id) == artist.id.as_ref()
                        }
                    }
            })
    }

    /// Whether a preview row is backed by the final catalog, including album and artist credits.
    fn confirms(&self, hit: &Hit) -> bool {
        match hit {
            Hit::Song(track) => self.tracks.iter().any(|row| match (&track.id, &row.id) {
                (Some(left), Some(right)) => left == right,
                (None, None) => {
                    row.name == track.name
                        && row.artists == track.artists
                        && row.album == track.album
                }
                _ => false,
            }),
            Hit::Album(album) => {
                self.albums.iter().any(|row| row.id == album.id)
                    || self
                        .card_tracks()
                        .any(|track| track.album_id.as_ref() == Some(&album.id))
            }
            Hit::Playlist(list) => self.playlists.iter().any(|row| row.id == list.id),
            Hit::Artist(artist) => {
                artist
                    .id
                    .as_ref()
                    .is_some_and(|id| self.artists.iter().any(|row| &row.id == id))
                    || self.credits_artist(artist)
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.tracks.is_empty()
            && self.albums.is_empty()
            && self.playlists.is_empty()
            && self.artists.is_empty()
    }

    /// Whether `found` successfully replaces at least one category that already holds rows.
    fn replaces_populated(&self, found: &Found) -> bool {
        (!self.tracks.is_empty() && found.tracks.is_ok())
            || (!self.albums.is_empty() && found.albums.is_ok())
            || (!self.playlists.is_empty() && found.playlists.is_ok())
            || (!self.artists.is_empty() && found.artists.is_ok())
    }

    /// Replaces each category that answered and keeps the current rows for any that failed,
    /// returning the failure messages in category order.
    fn merge(&mut self, found: Found) -> Vec<String> {
        let mut trouble = Vec::new();
        let Catalog {
            tracks,
            albums,
            playlists,
            artists,
        } = std::mem::take(self);
        *self = Catalog {
            tracks: salvaged(found.tracks, tracks, &mut trouble),
            albums: salvaged(found.albums, albums, &mut trouble),
            playlists: salvaged(found.playlists, playlists, &mut trouble),
            artists: salvaged(found.artists, artists, &mut trouble),
        };
        trouble
    }

    /// Drops catalog tracks whose id is hidden so an obsolete copy cannot resurface on rank.
    fn drop_hidden_tracks(&mut self, hidden: impl Fn(&TrackId) -> bool) {
        self.tracks.retain(|track| !is_hidden_track(track, &hidden));
    }
}

/// One folded query term (or the whole query), paired with its separator-free compact form so
/// ranking prefers literal folded matches before falling back to punctuation- and
/// spacing-tolerant word-start matches.
struct Term {
    folded: String,
    compact: String,
    ascii: bool,
    single_direct: bool,
}

impl Term {
    fn new(raw: &str) -> Self {
        let mut folded = String::new();
        fold_into(raw, &mut folded);
        Self::from_folded(folded)
    }

    fn from_folded(folded: String) -> Self {
        let compact: String = folded.chars().filter(|&ch| !is_ignored_char(ch)).collect();
        let ascii = match compact.is_empty() {
            true => folded.is_ascii(),
            false => compact.is_ascii(),
        };
        let single_direct = folded == compact && compact.chars().count() == 1;
        Self {
            folded,
            compact,
            ascii,
            single_direct,
        }
    }
}

/// A typed query folded and split into the terms that each have to fit.
struct Query {
    terms: Vec<Term>,
    whole: Term,
}

impl Query {
    fn new(query: &str) -> Self {
        let mut terms: Vec<Term> = query
            .split_whitespace()
            .map(Term::new)
            .filter(|term| !term.folded.is_empty())
            .collect();
        let mut whole = String::new();
        for (at, term) in terms.iter().enumerate() {
            if at > 0 {
                whole.push(' ');
            }
            whole.push_str(&term.folded);
        }
        // Keep punctuation in the literal phrase, but don't require a slash in "AC / DC".
        // Punctuation may itself be a name, as in "!!!".
        let whole = Term::from_folded(whole);
        if !whole.compact.is_empty() {
            terms.retain(|term| !term.compact.is_empty());
        }
        Self { whole, terms }
    }

    /// Whether `name` is an exact match for the whole query under the same case, accent,
    /// punctuation and spacing rules as ranking.
    fn exact_artist(&self, name: &str) -> bool {
        if self.whole.folded.is_empty() {
            return false;
        }
        let mut folded = String::new();
        fold_into(name, &mut folded);
        folded == self.whole.folded
            || (!self.whole.compact.is_empty()
                && score_compact(&folded, &self.whole.compact) == EXACT)
    }
}

/// A candidate with what orders it. Ranking keeps `T` borrowed from the library while it picks
/// the best and builds a `Hit` only for those.
struct Scored<T = Hit> {
    priority: SearchPriority,
    score: u32,
    popularity: u32,
    from_library: bool,
    hit: T,
}

impl<T> Scored<T> {
    fn map<U>(self, into: impl FnOnce(T) -> U) -> Scored<U> {
        Scored {
            priority: self.priority,
            score: self.score,
            popularity: self.popularity,
            from_library: self.from_library,
            hit: into(self.hit),
        }
    }
}

/// Buffers that hold the fields of one row folded, reused from row to row so a search over the
/// library does not allocate for every field it compares.
#[derive(Default)]
struct Folded {
    fields: Vec<String>,
}

impl Folded {
    /// Folds each of `values` into its reusable buffer, returning them in the same order.
    fn fold<'a>(&mut self, values: impl ExactSizeIterator<Item = &'a str>) -> &[String] {
        let count = values.len();
        if self.fields.len() < count {
            self.fields.resize_with(count, String::new);
        }
        for (value, into) in values.zip(&mut self.fields) {
            fold_into(value, into);
        }
        &self.fields[..count]
    }
}

/// The portrait URLs and known misses for recent searches, in insertion order.
#[derive(Default)]
struct Portraits {
    urls: HashMap<String, String>,
    oldest_first: VecDeque<String>,
}

impl Portraits {
    /// Updates a portrait in place or evicts the oldest entry to make room for a new one.
    fn remember(&mut self, id: String, url: String) {
        match self.urls.entry(id) {
            Entry::Occupied(mut entry) => {
                entry.insert(url);
            }
            Entry::Vacant(entry) => {
                self.oldest_first.push_back(entry.key().clone());
                entry.insert(url);
                if self.oldest_first.len() > KEPT_PORTRAITS
                    && let Some(oldest) = self.oldest_first.pop_front()
                {
                    self.urls.remove(&oldest);
                }
            }
        }
    }

    fn clear(&mut self) {
        self.urls.clear();
        self.oldest_first.clear();
    }

    /// Fills missing `Hit::Artist` covers from cached non-empty portrait URLs, keeping any
    /// existing provider cover. Returns whether any hit was updated.
    fn fill(&self, hits: &mut [Hit]) -> bool {
        fill_portraits(hits, &self.urls)
    }
}

/// The lists to rank, with one slice per library shelf.
struct SearchRows<'a> {
    tracks: &'a [&'a [Track]],
    albums: &'a [&'a [Album]],
    playlists: &'a [&'a [Playlist]],
}

/// The ordered hits from one ranking pass alongside the keys of hits backed by the listener's
/// library, so catalog retries can drop superseded provider-only rows without scanning the
/// library on the UI thread.
#[derive(Clone, Default)]
struct Ranked {
    hits: Vec<Hit>,
    library_keys: HashSet<String>,
}

impl Ranked {
    /// Keep visible rows across a shelf change, but retire their old saved status when the
    /// base rank finishes before the refreshed preview.
    fn refresh_library_keys(&mut self, preview: u64, base: u64, keys: &HashSet<String>) {
        if preview != base {
            self.library_keys.clone_from(keys);
        }
    }
}

/// Recent plain-text answers from one browsing client. Complete answers save a request,
/// while partial answers supply a preview during retry. Each reuse applies today's library
/// filters to the original provider rows.
struct RecentAnswers<C: ?Sized = dyn MusicApi> {
    /// The client every kept answer came from. Holding it weakly keeps its address from being
    /// reused by another client while answers are kept.
    client: Option<Weak<C>>,
    answers: VecDeque<RecentAnswer>,
}

/// One answer, with the revision of the request that brought it.
struct RecentAnswer {
    query: String,
    at: Instant,
    revision: u64,
    complete: bool,
    catalog: Arc<Catalog>,
}

impl<C: ?Sized> Default for RecentAnswers<C> {
    fn default() -> Self {
        Self {
            client: None,
            answers: VecDeque::new(),
        }
    }
}

impl<C: ?Sized> RecentAnswers<C> {
    /// The revision and catalog `client` answered `query` with, unless it is older than
    /// [`RECENT_FOR`] at `now`.
    fn get(&mut self, client: &Arc<C>, query: &str, now: Instant) -> Option<&RecentAnswer> {
        if !self.serves(client) {
            return None;
        }
        self.answers
            .retain(|answer| now.saturating_duration_since(answer.at) < RECENT_FOR);
        self.answers.iter().find(|answer| answer.query == query)
    }

    /// As in the visible catalog, an empty success clears that category and a failure
    /// keeps its previous rows. A retry cannot extend the lifetime of retained rows.
    fn keep(&mut self, client: &Arc<C>, query: &str, revision: u64, found: &Found, now: Instant) {
        if !self.serves(client) {
            self.answers.clear();
            self.client = Some(Arc::downgrade(client));
        }
        if found.is_failed() {
            return;
        }
        let previous = self.get(client, query, now);
        if previous.is_some_and(|answer| answer.revision > revision) {
            return;
        }
        let complete = all_categories_answered(found);
        let empty = Catalog::default();
        let kept = previous.map_or(&empty, |answer| answer.catalog.as_ref());
        let catalog = Catalog {
            tracks: found.tracks.as_ref().unwrap_or(&kept.tracks).clone(),
            albums: found.albums.as_ref().unwrap_or(&kept.albums).clone(),
            playlists: found.playlists.as_ref().unwrap_or(&kept.playlists).clone(),
            artists: found.artists.as_ref().unwrap_or(&kept.artists).clone(),
        };
        if !complete && previous.is_none() && catalog.is_empty() {
            return;
        }
        let at = previous
            .filter(|_| !complete)
            .map_or(now, |answer| answer.at);
        self.answers.retain(|answer| answer.query != query);
        if self.answers.len() >= RECENT_ANSWERS {
            self.answers.pop_front();
        }
        self.answers.push_back(RecentAnswer {
            query: query.to_owned(),
            at,
            revision,
            complete,
            catalog: Arc::new(catalog),
        });
    }

    fn serves(&self, client: &Arc<C>) -> bool {
        self.client
            .as_ref()
            .is_some_and(|kept| std::ptr::addr_eq(kept.as_ptr(), Arc::as_ptr(client)))
    }

    fn clear(&mut self) {
        self.client = None;
        self.answers.clear();
    }
}

/// Shared snapshots of the ready library shelves, any separate streaming favorite tracks,
/// and catalog for one background ranking pass.
struct RankJob {
    tracks: Vec<Arc<Vec<Track>>>,
    favorite_tracks: Option<Arc<Vec<Track>>>,
    /// Songs still on screen that may be absent from this catalog.
    visible_songs: Vec<(TrackId, String)>,
    albums: Vec<Arc<Vec<Album>>>,
    playlists: Vec<Arc<Vec<Playlist>>>,
    catalog: Arc<Catalog>,
    asked: String,
}

impl RankJob {
    /// Ranks the snapshotted library, and catalog off the UI thread, returning
    /// `None` if `stop` is raised before completion.
    fn run(&self, stop: Option<&AtomicBool>) -> Option<Ranked> {
        let tracks: Vec<&[Track]> = self.tracks.iter().map(|rows| rows.as_slice()).collect();
        let albums: Vec<&[Album]> = self.albums.iter().map(|rows| rows.as_slice()).collect();
        let playlists: Vec<&[Playlist]> =
            self.playlists.iter().map(|rows| rows.as_slice()).collect();
        let candidates = || {
            self.catalog
                .tracks
                .iter()
                .filter_map(|track| track.id.as_ref())
                .chain(self.visible_songs.iter().map(|(id, _)| id))
        };
        let kept = kept_catalog_ids(&tracks, candidates(), stop)?;
        let mut ranked = rank_kept(
            SearchRows {
                tracks: &tracks,
                albums: &albums,
                playlists: &playlists,
            },
            &|id| kept.contains(id),
            &self.catalog,
            &self.asked,
            stop,
        )?;
        if let Some(favorites) = self.favorite_tracks.as_deref() {
            let favorited = kept_catalog_ids(&[favorites.as_slice()], candidates(), stop)?;
            for (id, key) in &self.visible_songs {
                if favorited.contains(id) {
                    ranked.library_keys.insert(key.clone());
                }
            }
            if !favorited.is_empty() {
                for hit in &ranked.hits {
                    if let Hit::Song(track) = hit
                        && track.id.as_ref().is_some_and(|id| favorited.contains(id))
                    {
                        ranked.library_keys.insert(hit.key());
                    }
                }
            }
        }
        for (id, key) in &self.visible_songs {
            if kept.contains(id) {
                ranked.library_keys.insert(key.clone());
            }
        }
        Some(ranked)
    }
}

/// What one outside service has answered for the query so far.
#[derive(Clone, Debug)]
pub enum Answer {
    Waiting,
    Found(Vec<Track>),
    /// The service failed or took longer than `OUTSIDE_WAIT`. The account's own results stand.
    Failed,
}

/// The results of one service outside the signed-in account, as a section of their own under
/// the account's. Each track is an outside song, its id the service's own under the service's
/// kind: none of them is the account's, so each plays through the service's guest engine and
/// none is saved through the account.
#[derive(Clone, Debug)]
pub struct Section {
    pub outside: Outside,
    pub answer: Answer,
}

/// A search against the provider and the library, ranked into hits as the answers land. The
/// search page holds two: one for the results of a submitted query and one that suggests hits
/// while the query is typed.
pub struct Search {
    query: String,
    served: Option<String>,
    /// Monotonic revision of the latest provider answer (complete or partial) held for `query`.
    answer_revision: Option<u64>,
    /// The typed query or the linked item's name used to rank matching results.
    matching: String,
    /// The resolved item kept ahead of ordinary matches for the same name.
    linked: Option<Hit>,
    catalog: Arc<Catalog>,
    portraits: Portraits,
    hits: Vec<Hit>,
    /// Keys of hits in `hits` that came from the listener's library during the last rank.
    library_keys: HashSet<String>,
    preview_hits: Option<Ranked>,
    preview_parts: Option<Arc<PreviewParts>>,
    preview_generation: u64,
    loading: bool,
    error: Option<String>,
    session: Entity<Session>,
    library: Entity<Library>,
    io: Io,
    task: Option<Task<()>>,
    /// Lets a request still waiting out the typing pause go at once.
    hurry: Arc<Notify>,
    /// Another search's in-flight request for the same query that this one waits on rather than
    /// asking the provider twice.
    following: Option<Subscription>,
    recent: RecentAnswers,
    ranking: Option<Task<()>>,
    page_refresh: Option<Task<()>>,
    /// Monotonic counter bumped whenever ranking starts or cancels so stale jobs (including
    /// A-B-A queries) never overwrite newer hits.
    rank_generation: u64,
    /// Signals an in-flight preview loop to rerank its pending parts after a shelf update.
    preview_refresh: Arc<Notify>,
    faces: Option<Task<()>>,
    /// Whether this search also asks the outside services' catalogs.
    asks_outside: bool,
    /// The outside services' catalogs, read from the session the first time they are asked.
    catalogs: Option<Vec<(Outside, Arc<dyn MusicApi>)>>,
    sections: Vec<Section>,
    /// One request per outside service, keyed by service kind, each answering on its own.
    outside_tasks: HashMap<&'static str, Task<()>>,
    /// Whether settings permitted asking outside catalogs when they were last read.
    outside_allowed: bool,
    include_soundcloud: bool,
}

impl Search {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedOut => {
                this.forget_results();
                this.recent.clear();
                cx.notify();
            }
            SessionEvent::SignedIn => {
                let pending = this.query.clone();
                this.query.clear();
                this.recent.clear();
                this.ask(&pending, cx);
            }
            SessionEvent::LocalChanged if this.session.read(cx).local_only() => {
                let pending = this.query.clone();
                this.forget_results();
                this.ask(&pending, cx);
            }
            SessionEvent::WentOffline => {
                this.clear_outside(cx);
            }
            SessionEvent::Reconnected => {
                let query = this.query.clone();
                this.ask_outside_with_debounce(&query, false, !this.sections.is_empty(), cx);
            }
            SessionEvent::LocalChanged => {}
        })
        .detach();

        cx.observe(&library, |this, library, cx| {
            let library = library.read(cx);
            drop_hidden_songs(&mut this.hits, |id| library.local_track_hidden(id));
            if let Some(preview) = &mut this.preview_hits {
                drop_hidden_songs(&mut preview.hits, |id| library.local_track_hidden(id));
            }
            Self::filter_hidden(&mut this.catalog, library);
            // Avoid pinning every intermediate Vec while a burst of pages is appended.
            // The last page refreshes immediately, as do explicit searches.
            if !this.matching.is_empty()
                && [
                    LibraryPart::Tracks,
                    LibraryPart::Albums,
                    LibraryPart::Playlists,
                ]
                .into_iter()
                .any(|part| library.loading(Shelf::Streaming, part))
            {
                if this.page_refresh.is_none() {
                    this.cancel_ranking();
                    this.page_refresh = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(LIBRARY_PAUSE).await;
                        this.update(cx, |this, cx| this.refresh_shelves(cx)).ok();
                    }));
                } else {
                    // A provider part may have started a preview between pages.
                    this.rank_generation = this.rank_generation.wrapping_add(1);
                }
                cx.notify();
            } else {
                this.refresh_shelves(cx);
            }
        })
        .detach();
        // turning the outside catalogs off or enabling Offline Mode takes their sections down at
        // once, and turning them back on asks them for what is typed
        let settings = Musicat::global(cx).settings.clone();
        let include_soundcloud = settings.read(cx).include_soundcloud();
        cx.observe(&settings, move |this, settings, cx| {
            let include = settings.read(cx).include_soundcloud();
            if std::mem::replace(&mut this.include_soundcloud, include) == include {
                return;
            }
            this.recent.clear();
            let session = this.session.read(cx);
            if session.on_musicat()
                && !session.local_only()
                && !this.query.is_empty()
                && session.read_link(&this.query).is_none()
            {
                // Changing which catalogs receive searches invalidates old answers. Wait for
                // new input so enabling SoundCloud never sends a previous query to it.
                this.forget_results();
                cx.notify();
            }
        })
        .detach();
        let outside_allowed = {
            let settings = settings.read(cx);
            outside_permitted(settings.outside_search(), settings.offline_mode())
        };
        cx.observe(&settings, |this, settings, cx| {
            let settings = settings.read(cx);
            let (allowed, action) = outside_setting_action(
                this.outside_allowed,
                settings.outside_search(),
                settings.offline_mode(),
            );
            this.outside_allowed = allowed;
            match action {
                OutsideAction::Keep => {}
                OutsideAction::Clear => this.clear_outside(cx),
                OutsideAction::Ask => {
                    let query = this.query.clone();
                    this.ask_outside(&query, cx);
                }
            }
        })
        .detach();

        Self {
            query: String::new(),
            served: None,
            answer_revision: None,
            matching: String::new(),
            linked: None,
            catalog: Arc::default(),
            portraits: Portraits::default(),
            hits: Vec::new(),
            library_keys: HashSet::new(),
            preview_hits: None,
            preview_parts: None,
            preview_generation: 0,
            loading: false,
            error: None,
            session,
            library,
            io,
            task: None,
            hurry: Arc::new(Notify::new()),
            following: None,
            recent: RecentAnswers::default(),
            ranking: None,
            page_refresh: None,
            rank_generation: 0,
            preview_refresh: Arc::new(Notify::new()),
            faces: None,
            asks_outside: false,
            catalogs: None,
            sections: Vec::new(),
            outside_tasks: HashMap::new(),
            outside_allowed,
            include_soundcloud,
        }
    }

    /// Asks the public catalogs of the other providers too, each in a section of its own.
    pub fn with_outside_sources(mut self) -> Self {
        self.asks_outside = true;
        self
    }

    /// The outside services' sections, in the order the providers are listed.
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// The resolved item name used to search for matches to a pasted link.
    pub fn linked_query(&self) -> Option<&str> {
        self.linked.as_ref().map(|_| self.matching.as_str())
    }

    pub fn hits(&self) -> &[Hit] {
        &self.hits
    }

    /// The title bar's suggestions. Playlists in the library compete for a place as usual, and an
    /// unambiguous exact artist query promotes playable songs and albums credited to that artist
    /// ahead of unrelated catalog hits.
    pub fn quick_hits(&self, limit: usize, cx: &App) -> Vec<Hit> {
        let library = self.library.read(cx);
        let asked = match self.linked.is_some() {
            true => "",
            false => self.matching.trim(),
        };
        shortlist(
            self.visible_hits(),
            limit,
            asked,
            &self.catalog.albums,
            |hit| in_library(hit, library),
        )
    }

    /// Both the dropdown and the results page can show a partial ranking. Only a completed
    /// answer can be adopted by another search on submission.
    fn visible_hits(&self) -> &[Hit] {
        self.preview_hits
            .as_ref()
            .map_or(self.hits.as_slice(), |preview| preview.hits.as_slice())
    }

    /// Gives wide-layout columns their early results, excluding a leading hit already shown above.
    pub fn column_hits(&self) -> &[Hit] {
        let hits = self.visible_hits();
        if let Some((first, rest)) = hits.split_first()
            && self.best().is_some_and(|best| same_hit(first, best))
        {
            return rest;
        }
        hits
    }

    pub fn of(&self, kind: Kind) -> impl Iterator<Item = &Hit> {
        self.hits.iter().filter(move |hit| hit.kind() == kind)
    }

    pub fn best(&self) -> Option<&Hit> {
        self.hits
            .first()
            .into_iter()
            .chain(self.visible_hits().first())
            .min_by_key(|hit| hit.priority())
    }

    pub fn is_loading(&self) -> bool {
        self.loading || self.ranking.is_some() || self.page_refresh.is_some()
    }

    /// A provider failure replaces the results page only if no source has usable matches.
    pub fn error(&self) -> Option<&str> {
        visible_error(
            self.error.as_deref(),
            self.ranking.is_some() || self.page_refresh.is_some(),
            &self.hits,
            &self.sections,
        )
    }

    fn forget_results(&mut self) {
        self.task = None;
        self.following = None;
        self.cancel_ranking();
        self.faces = None;
        self.query.clear();
        self.served = None;
        self.answer_revision = None;
        self.matching.clear();
        self.linked = None;
        self.catalog = Arc::default();
        self.portraits.clear();
        self.hits.clear();
        self.library_keys.clear();
        self.preview_hits = None;
        self.preview_parts = None;
        self.loading = false;
        self.error = None;
        self.sections.clear();
        self.outside_tasks.clear();
    }

    /// Accepts `raw` as the next query, returning the trimmed query when a search should run.
    /// Changing the query clears the previous query's hits, catalog and served state; retrying
    /// the same unfinished query keeps its salvaged catalog and current hits.
    fn begin_query(
        current: &mut String,
        served: &mut Option<String>,
        catalog: &mut Arc<Catalog>,
        hits: &mut Vec<Hit>,
        loading: bool,
        raw: &str,
    ) -> Option<String> {
        let query = raw.trim().to_owned();
        let answered = loading || served.as_deref() == Some(query.as_str());
        if query == *current && answered {
            return None;
        }
        if query != *current {
            *served = None;
            *catalog = Arc::default();
            hits.clear();
            *current = query.clone();
        }
        Some(query)
    }

    /// Debounces text searches and resolves active-provider links into metadata and name searches.
    /// Changing the query cancels pending work and signing out clears the results.
    pub fn ask(&mut self, query: &str, cx: &mut Context<Self>) {
        self.ask_with_debounce(query, true, None, cx);
    }

    /// Submits `query` immediately without typing debounce. When `quick` already holds a
    /// completed, ranked plain-text answer for the same query in the same session, adopts it
    /// directly instead of re-fetching from the provider, unless this search already holds a
    /// same-query answer that is at least as fresh. When `quick` is still asking the provider for
    /// the same query, it is told to skip what is left of its typing pause and this search waits
    /// for its answer rather than sending the same request again. On an explicit same-query
    /// submission, any failed outside sections are retried while successful and in-flight ones
    /// are preserved.
    pub fn submit(&mut self, query: &str, quick: Option<&Entity<Self>>, cx: &mut Context<Self>) {
        let trimmed = query.trim();
        let same_query = self.query == trimmed;
        let is_link = self.session.read(cx).read_link(trimmed).is_some();
        let quick = quick.filter(|source| {
            source.entity_id() != cx.entity_id() && !is_link && self.shares_session(source.read(cx))
        });
        if let Some(source) = quick
            && self.adopt(trimmed, source.read(cx))
        {
            self.fetch_portraits(cx);
            self.ask_outside_with_debounce(
                trimmed,
                false,
                same_query && !self.sections.is_empty(),
                cx,
            );
            cx.notify();
            return;
        }
        let follow = quick
            .filter(|source| source.read(cx).progress().is_asking(trimmed))
            .cloned();
        if let Some(source) = &follow {
            source.read(cx).hurry.notify_one();
        }
        if !self.ask_with_debounce(trimmed, false, follow, cx) && same_query {
            self.ask_outside_with_debounce(trimmed, false, !self.sections.is_empty(), cx);
        }
    }

    /// Whether `other` searches the same account and library, so its answers can stand for
    /// this search's.
    fn shares_session(&self, other: &Search) -> bool {
        self.session == other.session && self.library == other.library
    }

    /// Takes `from`'s completed, ranked answer to `trimmed` as this search's own, unless this
    /// search holds an answer to it at least as fresh. Returns whether it was taken.
    fn adopt(&mut self, trimmed: &str, from: &Search) -> bool {
        if from
            .progress()
            .handoff(trimmed, self.answer_revision_for(trimmed))
            != Handoff::Adopt
        {
            return false;
        }
        self.task = None;
        self.following = None;
        self.faces = None;
        self.cancel_ranking();
        self.query = trimmed.to_owned();
        self.served = Some(trimmed.to_owned());
        self.answer_revision = from.answer_revision;
        self.matching = trimmed.to_owned();
        self.linked = None;
        self.catalog = from.catalog.clone();
        self.hits = from.hits.clone();
        self.library_keys = from.library_keys.clone();
        self.preview_hits = None;
        self.preview_parts = None;
        self.loading = false;
        self.error = None;
        adopt_portraits(&mut self.portraits, &from.portraits, &mut self.hits);
        true
    }

    /// Where this search stands on its query, as a search following it sees it.
    fn progress(&self) -> Progress<'_> {
        Progress {
            query: &self.query,
            linked: self.linked.is_some(),
            served: self.served.as_deref(),
            answer_revision: self.answer_revision,
            asking: self.loading && self.task.is_some(),
            busy: self.is_loading(),
        }
    }

    /// Called whenever the search this one follows changes: takes its answer once it is ranked,
    /// shows its preview while it streams in, and asks the provider itself once that search moves
    /// on to another query or ends without a complete answer.
    fn keep_following(&mut self, source: Entity<Self>, cx: &mut Context<Self>) {
        let query = self.query.clone();
        let from = source.read(cx);
        match from
            .progress()
            .handoff(&query, self.answer_revision_for(&query))
        {
            Handoff::Adopt => {
                self.adopt(&query, from);
                self.fetch_portraits(cx);
                cx.notify();
                return;
            }
            Handoff::Wait => {
                if self.catalog.is_empty() {
                    let Some(preview) = &from.preview_hits else {
                        return;
                    };
                    self.preview_hits = Some(preview.clone());
                    self.preview_generation = self.rank_generation;
                    cx.notify();
                } else if let Some(parts) = &from.preview_parts
                    && !self
                        .preview_parts
                        .as_ref()
                        .is_some_and(|old| Arc::ptr_eq(old, parts))
                {
                    self.preview_parts = Some(parts.clone());
                    self.rank(cx);
                }
                return;
            }
            Handoff::TakeOver => {}
        }
        self.following = None;
        self.loading = false;
        self.ask_with_debounce(&query, false, None, cx);
    }

    /// The revision of this search's latest plain-text provider answer (complete or partial) for
    /// `trimmed`, if any, including while a retry or background rank is still running.
    fn answer_revision_for(&self, trimmed: &str) -> Option<u64> {
        self.progress().answer_revision_for(trimmed)
    }

    /// Starts asking for `query`, after the typing pause when `debounce` is set. A complete
    /// answer kept from the last few minutes is ranked at once instead, and with `follow` this
    /// search waits on that search's request for the same query rather than sending its own.
    /// Returns whether anything was started.
    fn ask_with_debounce(
        &mut self,
        query: &str,
        debounce: bool,
        follow: Option<Entity<Self>>,
        cx: &mut Context<Self>,
    ) -> bool {
        let same_query = self.query == query.trim();
        let Some(query) = Self::begin_query(
            &mut self.query,
            &mut self.served,
            &mut self.catalog,
            &mut self.hits,
            self.loading,
            query,
        ) else {
            return false;
        };
        if !same_query {
            self.answer_revision = None;
        }
        if self.hits.is_empty() {
            self.library_keys.clear();
        }
        self.preview_hits = None;
        self.preview_parts = None;
        self.matching = query.clone();
        self.linked = None;
        self.error = None;
        self.task = None;
        self.following = None;
        let linked = self.session.read(cx).read_link(&query);
        // a pasted link names one of the account's own items, which no other service holds
        self.ask_outside_with_debounce(
            &query,
            debounce,
            same_query && !self.sections.is_empty(),
            cx,
        );
        if linked.is_some() {
            self.matching.clear();
            self.catalog = Arc::default();
            self.faces = None;
            self.portraits.clear();
        }

        if query.is_empty() {
            self.task = None;
            self.catalog = Arc::default();
            self.served = Some(String::new());
            self.loading = false;
            self.rank(cx);
            return true;
        }

        let Some(client) = self.session.read(cx).browsing_client() else {
            self.loading = false;
            self.rank(cx);
            return true;
        };
        // an offline run searches the local files, which say nothing about the network
        let local = self.session.read(cx).local_only();

        if let Some((slug, _)) = &linked
            && self.session.read(cx).provider_slug() != Some(*slug)
        {
            self.loading = false;
            self.rank(cx);
            return true;
        }
        let plain = linked.is_none() && !local;
        if plain
            && let Some(answer) = self.recent.get(&client, &query, Instant::now())
            && self
                .answer_revision
                .is_none_or(|held| held < answer.revision)
        {
            self.answer_revision = Some(answer.revision);
            self.catalog = answer.catalog.clone();
            Self::filter_hidden(&mut self.catalog, self.library.read(cx));
            if answer.complete {
                self.loading = false;
                self.served = Some(query.clone());
                self.rank(cx);
                return true;
            }
        }
        self.loading = true;
        self.rank(cx);
        cx.notify();
        if let Some(source) = follow
            && plain
        {
            self.following = Some(cx.observe(&source, |this, source, cx| {
                this.keep_following(source, cx);
            }));
            // Enter can land after the last preview but before the final category.
            self.keep_following(source, cx);
            return true;
        }

        let io = self.io.clone();
        let answered_by = client.clone();
        let hurry = Arc::new(Notify::new());
        self.hurry = Arc::clone(&hurry);
        let preview_refresh = Arc::new(Notify::new());
        self.preview_refresh = Arc::clone(&preview_refresh);
        // A queued quick search is older than an immediate submission during its debounce.
        let revision = next_answer_revision();
        self.task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                pause_unless_hurried(cx.background_executor().timer(TYPING_PAUSE), &hurry).await;
            }

            let mut asked = query.clone();
            if let Some((slug, mut linked)) = linked {
                if linked == Linked::Short {
                    let address = query.clone();
                    let followed =
                        join(io.spawn(async move { Ok(link::follow(&address).await) })).await;
                    let resolved = this
                        .update(cx, |this, cx| {
                            let followed = followed.ok().flatten()?;
                            let session = this.session.read(cx);
                            std::iter::once(followed.address.as_str())
                                .chain(link::addresses(&followed.page))
                                .find_map(|address| {
                                    let (owner, linked) = session.read_link(address)?;
                                    (owner == slug && linked != Linked::Short).then_some(linked)
                                })
                        })
                        .ok()
                        .flatten();
                    linked = resolved.unwrap_or(Linked::Short);
                }
                let guest = matches!(linked, Linked::Guest(_));
                let api = client.clone();
                let request = io.spawn(async move { linked_hit(api.as_ref(), linked).await });
                let _abort =
                    DropGuard::new(request.abort_handle(), |handle: AbortHandle| handle.abort());
                let found = join(request).await;
                let Ok(Some(hit)) = found else {
                    this.update(cx, |this, cx| {
                        if this.query != query {
                            return;
                        }
                        this.loading = false;
                        if guest && let Err(error) = found {
                            // The guest endpoint can be down while account playback still works.
                            this.error = Some(format!("{error:#}"));
                            this.served = None;
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                };
                asked = hit_name(&hit).to_owned();
                this.update(cx, |this, cx| {
                    if this.query == query {
                        this.matching = asked.clone();
                        this.linked = Some(hit);
                        if guest {
                            this.served = Some(query.clone());
                            this.loading = false;
                            if !local {
                                Network::reached(cx);
                            }
                        }
                        this.rank(cx);
                    }
                })
                .ok();
                if guest {
                    return;
                }
            }

            // One update per primary category plus the final song and video list.
            let (preview, mut updates) = tokio::sync::mpsc::channel(5);
            let mut request =
                io.spawn(async move { client.search_with_preview(&asked, preview).await });
            let _abort =
                DropGuard::new(request.abort_handle(), |handle: AbortHandle| handle.abort());
            let found = {
                let preview_loop = async {
                    let mut started = false;
                    let mut updates_open = true;
                    loop {
                        let mut parts = Vec::new();
                        tokio::select! {
                            biased;
                            () = preview_refresh.notified(), if started => {}
                            part = updates.recv(), if updates_open => match part {
                                Some(part) => parts.push(part),
                                None => {
                                    updates_open = false;
                                    if !started {
                                        break;
                                    }
                                    continue;
                                }
                            },
                        }
                        if updates_open {
                            while let Ok(more) = updates.try_recv() {
                                parts.push(more);
                            }
                        }
                        let job = this.update(cx, |this, cx| {
                            if this.query != query {
                                return None;
                            }
                            started = true;
                            let pending = this.preview_parts.get_or_insert_with(Arc::default);
                            for part in parts {
                                Arc::make_mut(pending).apply_part(part);
                            }
                            Some((this.rank_generation, this.preview_job(cx)))
                        });
                        let Ok(Some((generation, job))) = job else {
                            return false;
                        };
                        let Some(job) = job else {
                            continue;
                        };
                        let stop = Arc::new(AtomicBool::new(false));
                        let worker_stop = Arc::clone(&stop);
                        let _cancel = DropGuard::new(stop, |flag: Arc<AtomicBool>| {
                            flag.store(true, Ordering::Relaxed);
                        });
                        let Some(mut ranked) = cx
                            .background_executor()
                            .spawn(async move { job.run(Some(&worker_stop)) })
                            .await
                        else {
                            return false;
                        };
                        let current = this.update(cx, |this, cx| {
                            if this.query != query {
                                return false;
                            }
                            if this.rank_generation != generation {
                                // The shelf changed; its queued notification drives the rerank.
                                return true;
                            }
                            let library = this.library.read(cx);
                            finalize_hits(
                                &mut ranked.hits,
                                this.linked.as_ref(),
                                library,
                                &this.portraits,
                            );
                            this.preview_hits = Some(ranked);
                            this.preview_generation = generation;
                            cx.notify();
                            true
                        });
                        if !current.unwrap_or(false) {
                            return false;
                        }
                    }
                    true
                };
                tokio::select! {
                    biased;
                    result = &mut request => result,
                    keep_waiting = preview_loop => {
                        if !keep_waiting {
                            return;
                        }
                        request.await
                    },
                }
            }
            .unwrap_or_else(|error| Found::failed(error.into()));

            this.update(cx, |this, cx| {
                if this.query != query {
                    return;
                }
                this.loading = false;
                this.preview_parts = None;

                // a part that failed keeps what it showed before, so a refused request
                // never blanks the page; the query counts as served only once every part
                // answered, so asking it again fetches the rest
                record_answer(
                    &query,
                    revision,
                    &found,
                    &mut this.served,
                    &mut this.answer_revision,
                );
                if plain {
                    this.recent
                        .keep(&answered_by, &query, revision, &found, Instant::now());
                }
                let library = this.library.read(cx);
                let trouble = Self::accept_catalog(
                    Arc::make_mut(&mut this.catalog),
                    &mut this.hits,
                    &this.library_keys,
                    &mut this.preview_hits,
                    this.linked.as_ref(),
                    |id| library.local_track_hidden(id),
                    found,
                );
                match trouble.first() {
                    Some(reason) if !local => Network::failed(reason, cx),
                    Some(_) => {}
                    None if !local => Network::reached(cx),
                    None => {}
                }
                this.error = catalog_error(trouble);
                this.rank(cx);
            })
            .ok();
        }));
        true
    }

    /// Asks each outside service's catalog for `query` on its own, after the same pause the
    /// account's search waits. When sections already exist for the current query, only failed
    /// ones are retried.
    fn ask_outside(&mut self, query: &str, cx: &mut Context<Self>) {
        self.ask_outside_with_debounce(query, true, !self.sections.is_empty(), cx);
    }

    /// Cancels queued and in-flight outside requests and drops their sections.
    fn clear_outside(&mut self, cx: &mut Context<Self>) {
        let had_sections = !self.sections.is_empty();
        self.outside_tasks.clear();
        self.sections.clear();
        if had_sections {
            cx.notify();
        }
    }

    /// Whether outside catalogs may be queried for `query` in the current session and settings.
    fn can_ask_outside(&self, query: &str, cx: &App) -> bool {
        // the outside catalogs receive the query, so the listener can keep search to their own
        let settings = Musicat::global(cx).settings.read(cx);
        let session = self.session.read(cx);
        self.asks_outside
            && !query.trim().is_empty()
            && settings.outside_search()
            && outside_online(
                settings.offline_mode(),
                session.local_only(),
                session.client().is_some(),
            )
            && session.read_link(query).is_none()
    }

    /// Queries eligible outside services for `query`. When `retry_failed` is set, only failed
    /// eligible sections are reset and restarted while successful and in-flight ones stand.
    fn ask_outside_with_debounce(
        &mut self,
        query: &str,
        debounce: bool,
        retry_failed: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.can_ask_outside(query, cx) {
            self.clear_outside(cx);
            return;
        }
        let had_sections = !self.sections.is_empty();
        let session = self.session.read(cx);
        let active = session.provider_kind();
        // a Musicat account searches YouTube Music natively, as its own catalog, so a section
        // of the same service beside it would only repeat those songs
        let native = session.on_musicat();
        let catalogs = self
            .catalogs
            .get_or_insert_with(|| session.catalogs())
            .clone();
        let profiles = session
            .features_of(Shelf::Streaming)
            .get::<dyn ArtistProfiles>();
        if !retry_failed {
            self.outside_tasks.clear();
            self.sections.clear();
        }
        let mut changed = !retry_failed && had_sections;
        for (outside, api) in catalogs {
            if Some(outside.kind) == active || (native && outside.kind == YOUTUBE_SOURCE) {
                continue;
            }
            if retry_failed {
                if !retry_outside_section(&mut self.sections, outside) {
                    continue;
                }
            } else {
                self.sections.push(Section {
                    outside,
                    answer: Answer::Waiting,
                });
            }
            changed = true;
            let profiles = profiles.clone();
            let io = self.io.clone();
            let query = query.to_owned();
            let task = cx.spawn(async move |this, cx| {
                if debounce {
                    cx.background_executor().timer(TYPING_PAUSE).await;
                }
                let ready = this
                    .update(cx, |this, cx| {
                        this.query == query
                            && this.can_ask_outside(&query, cx)
                            && this
                                .sections
                                .iter()
                                .any(|section| section.outside == outside)
                    })
                    .unwrap_or(false);
                if !ready {
                    return;
                }
                let asked = query.clone();
                let request = io.spawn(async move {
                    tokio::time::timeout(OUTSIDE_WAIT, api.search(&asked))
                        .await
                        .context("the service took too long")?
                });
                let _abort =
                    DropGuard::new(request.abort_handle(), |handle: AbortHandle| handle.abort());
                let found = join(request).await;
                this.update(cx, |this, cx| {
                    if this.query != query || !this.can_ask_outside(&query, cx) {
                        return;
                    }
                    let Some(section) = this
                        .sections
                        .iter_mut()
                        .find(|section| section.outside == outside)
                    else {
                        return;
                    };
                    section.answer = match found {
                        Ok(tracks) => Answer::Found(
                            tracks
                                .into_iter()
                                .filter_map(|track| {
                                    outside_song(outside.kind, track, profiles.as_deref())
                                })
                                .take(LIMIT)
                                .collect(),
                        ),
                        Err(error) => {
                            log::warn!("search: {} found nothing: {error:#}", outside.name);
                            Answer::Failed
                        }
                    };
                    cx.notify();
                })
                .ok();
            });
            self.outside_tasks.insert(outside.kind, task);
        }
        if changed {
            cx.notify();
        }
    }

    /// Fetches the portraits of the artist hits that have none, each from the client of the
    /// shelf its id belongs to, since a provider refuses a batch holding another's ids.
    fn fetch_portraits(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<ItemId> = self
            .hits
            .iter()
            .filter_map(|hit| match hit {
                Hit::Artist(artist) if artist.cover.is_none() => artist.id.clone(),
                Hit::Artist(_) => None,
                Hit::Song(_) | Hit::Album(_) | Hit::Playlist(_) => None,
            })
            .filter(|id| !self.portraits.urls.contains_key(id.as_str()))
            .collect();

        if wanted.is_empty() {
            return;
        }

        let session = self.session.read(cx);
        let batches: Vec<(Arc<dyn MusicApi>, Vec<String>)> = [Shelf::Streaming, Shelf::Local]
            .into_iter()
            .filter_map(|shelf| {
                let ids: Vec<String> = wanted
                    .iter()
                    .filter(|id| Shelf::of(id) == shelf)
                    .map(ItemId::to_string)
                    .collect();
                let client = session.client_of(shelf).filter(|_| !ids.is_empty())?;
                Some((client, ids))
            })
            .collect();

        let io = self.io.clone();
        self.faces = Some(cx.spawn(async move |this, cx| {
            let mut answered = Vec::new();
            for (client, wanted) in batches {
                let asked = wanted.clone();
                let found = join(io.spawn(async move { client.artist_images(wanted).await })).await;
                if let Ok(found) = found {
                    answered.push((asked, found));
                }
            }
            if answered.is_empty() {
                return;
            }

            this.update(cx, |this, cx| {
                if apply_portraits(
                    &mut this.portraits,
                    answered,
                    &mut this.hits,
                    this.preview_hits
                        .as_mut()
                        .map(|preview| preview.hits.as_mut_slice()),
                ) {
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Cancels any in-flight background ranking job and invalidates its generation so a
    /// queued completion cannot overwrite newer results.
    fn cancel_ranking(&mut self) {
        self.page_refresh = None;
        self.rank_generation = self.rank_generation.wrapping_add(1);
        self.ranking = None;
    }

    /// Merges `found` into `catalog`, drops hidden tracks before retaining confirmed
    /// `preview_hits` until the final rank publishes, and withdraws stale provider `hits`
    /// from replaced categories while preserving library hits, local rows, `linked`
    /// and rows still backed by unchanged failed categories. When a fresher preview exists,
    /// its `library_keys` govern library retention so obsolete provider rows cannot survive
    /// from stale base `library_keys`.
    fn accept_catalog(
        catalog: &mut Catalog,
        hits: &mut Vec<Hit>,
        library_keys: &HashSet<String>,
        preview_hits: &mut Option<Ranked>,
        linked: Option<&Hit>,
        hidden: impl Fn(&TrackId) -> bool,
        found: Found,
    ) -> Vec<String> {
        let tracks_failed = found.tracks.is_err();
        let albums_failed = found.albums.is_err();
        let playlists_failed = found.playlists.is_err();
        let artists_failed = found.artists.is_err();
        let replaced_populated = catalog.replaces_populated(&found);
        let trouble = catalog.merge(found);
        catalog.drop_hidden_tracks(&hidden);

        let salvaged_tracks = tracks_failed && !catalog.tracks.is_empty();
        let salvaged_albums = albums_failed && !catalog.albums.is_empty();
        let salvaged_playlists = playlists_failed && !catalog.playlists.is_empty();
        let salvaged_artists = artists_failed && !catalog.artists.is_empty();
        let effective_library_keys = preview_hits
            .as_ref()
            .map_or(library_keys, |preview| &preview.library_keys);

        if replaced_populated {
            hits.retain(|hit| {
                hit.is_local()
                    || effective_library_keys.contains(&hit.key())
                    || match hit {
                        Hit::Song(_) => salvaged_tracks,
                        Hit::Playlist(_) => salvaged_playlists,
                        Hit::Album(album) => {
                            (salvaged_albums && catalog.albums.iter().any(|row| row.id == album.id))
                                || (salvaged_tracks
                                    && catalog
                                        .card_tracks()
                                        .any(|track| track.album_id.as_ref() == Some(&album.id)))
                        }
                        Hit::Artist(artist) => {
                            (salvaged_artists
                                && artist.id.as_ref().is_some_and(|id| {
                                    catalog.artists.iter().any(|row| &row.id == id)
                                }))
                                || (salvaged_tracks && catalog.credits_artist(artist))
                        }
                    }
            });
            pin_linked(hits, linked);
        } else if let Some(preview) = preview_hits.as_ref() {
            hits.retain(|hit| {
                hit.is_local()
                    || catalog.confirms(hit)
                    || linked.is_some_and(|pin| same_hit(hit, pin))
                    || !library_keys.contains(&hit.key())
                    || preview.library_keys.contains(&hit.key())
            });
        }
        drop_hidden_songs(hits, &hidden);

        if let Some(preview) = preview_hits {
            let mut confirmed = false;
            let preview_library_keys = &preview.library_keys;
            preview.hits.retain(|hit| {
                if matches!(hit, Hit::Song(track) if is_hidden_track(track, &hidden)) {
                    return false;
                }
                let in_catalog = catalog.confirms(hit);
                let in_library = preview_library_keys.contains(&hit.key());
                if in_catalog && !in_library {
                    confirmed = true;
                }
                in_catalog
                    || hit.is_local()
                    || in_library
                    || linked.is_some_and(|pin| same_hit(hit, pin))
            });
            if confirmed {
                pin_linked(&mut preview.hits, linked);
                drop_hidden_songs(&mut preview.hits, &hidden);
            } else {
                *preview_hits = None;
            }
        }

        trouble
    }

    /// Copy a shared provider answer only when a deletion actually changes it.
    fn filter_hidden(catalog: &mut Arc<Catalog>, library: &Library) {
        let hidden = |id: &TrackId| library.local_track_hidden(id);
        if library.has_hidden_local_tracks()
            && catalog
                .tracks
                .iter()
                .any(|track| is_hidden_track(track, &hidden))
        {
            Arc::make_mut(catalog).drop_hidden_tracks(hidden);
        }
    }

    /// Refresh both the base results and any provider preview from the same shelves.
    fn refresh_shelves(&mut self, cx: &mut Context<Self>) {
        self.rank(cx);
        if self.loading {
            self.preview_refresh.notify_one();
        }
    }

    fn preview_job(&self, cx: &Context<Self>) -> Option<RankJob> {
        let mut catalog = Arc::new(self.preview_parts.as_ref()?.over(&self.catalog));
        Self::filter_hidden(&mut catalog, self.library.read(cx));
        self.rank_job(&catalog, cx)
    }

    fn rank(&mut self, cx: &mut Context<Self>) {
        self.cancel_ranking();
        let following_preview = self.following.is_some() && self.preview_parts.is_some();
        let job = if following_preview {
            self.preview_job(cx)
        } else {
            self.rank_job(&self.catalog, cx)
        };
        let Some(job) = job else {
            self.hits.clear();
            self.library_keys.clear();
            self.preview_hits = None;
            cx.notify();
            return;
        };

        let generation = self.rank_generation;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        self.ranking = Some(cx.spawn(async move |this, cx| {
            let _cancel = DropGuard::new(stop, |flag: Arc<AtomicBool>| {
                flag.store(true, Ordering::Relaxed);
            });
            let Some(mut ranked) = cx
                .background_executor()
                .spawn(async move { job.run(Some(&worker_stop)) })
                .await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.rank_generation != generation {
                    return;
                }
                this.ranking = None;
                let library = this.library.read(cx);
                finalize_hits(
                    &mut ranked.hits,
                    this.linked.as_ref(),
                    library,
                    &this.portraits,
                );
                if following_preview {
                    this.preview_hits = Some(ranked);
                    this.preview_generation = generation;
                    cx.notify();
                    return;
                }
                this.hits = ranked.hits;
                this.library_keys = ranked.library_keys;
                if !this.loading {
                    this.preview_hits = None;
                } else if let Some(preview) = &mut this.preview_hits {
                    preview.refresh_library_keys(
                        this.preview_generation,
                        generation,
                        &this.library_keys,
                    );
                }
                this.fetch_portraits(cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Snapshots the ready library shelves, any separate streaming favorite tracks, and
    /// catalog so ranking runs off the UI thread without cloning or indexing the
    /// library. A streaming run reaches the local files too, so a local song turns up beside the
    /// provider's. The streaming shelf sits out while it is still filling, since a rank sharing
    /// its rows would make every arriving page copy them; the library observer ranks again once
    /// the last page lands.
    fn rank_job(&self, catalog: &Arc<Catalog>, cx: &Context<Self>) -> Option<RankJob> {
        let asked = self.matching.trim();
        if asked.is_empty() {
            return None;
        }
        let held = self.library.read(cx);
        let streaming = !self.session.read(cx).local_only() && !held.filling(Shelf::Streaming);
        let shelves: &[Shelf] = match streaming {
            true => &[Shelf::Streaming, Shelf::Local],
            false => &[Shelf::Local],
        };
        let mut tracks = Vec::with_capacity(shelves.len());
        let mut albums = Vec::with_capacity(shelves.len());
        let mut playlists = Vec::with_capacity(shelves.len());
        for &shelf in shelves {
            if let Some(ready) = held.state(shelf).ready() {
                tracks.push(ready.tracks.share());
                albums.push(ready.albums.share());
                playlists.push(ready.playlists.share());
            }
        }
        let favorite_tracks = match streaming {
            true => held.starred_tracks(Shelf::Streaming),
            false => None,
        };
        Some(RankJob {
            tracks,
            favorite_tracks,
            visible_songs: if self.loading {
                self.preview_hits
                    .iter()
                    .flat_map(|preview| &preview.hits)
                    .chain(&self.hits)
                    .filter_map(|hit| match hit {
                        Hit::Song(track) => Some((track.id.clone()?, hit.key())),
                        _ => None,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            albums,
            playlists,
            catalog: catalog.clone(),
            asked: asked.to_owned(),
        })
    }
}

/// Loads the linked item's metadata without changing the active provider or playback.
async fn linked_hit(client: &dyn MusicApi, linked: Linked) -> Result<Option<Hit>> {
    // Resolve directly to the returned summary. A likes link can name thousands of
    // songs and the full collection belongs to its page, not the search field.
    if let Linked::Guest(url) = &linked {
        return guest_hit(client.search_all(url).await);
    }
    match linked {
        Linked::Track(id) => Ok(Some(Hit::Song(Box::new(client.track(&id).await?)))),
        Linked::Artist(id) => {
            let artist = client.artist(&id).await?;
            Ok(Some(Hit::Artist(ArtistHit {
                name: artist.name,
                id: Some(ItemId::provider(id)),
                cover: artist.cover_large,
                saved: 0,
            })))
        }
        Linked::Album(id) => {
            let album = client.album(&id).await?.album;
            Ok(Some(Hit::Album(AlbumHit {
                id: album.id,
                name: album.name,
                artists: album.artists,
                artist_refs: album.artist_refs,
                cover: album.cover,
                year: album.year,
            })))
        }
        Linked::Playlist(id) => {
            let playlist = client.playlist(&id).await?.playlist;
            Ok(Some(Hit::Playlist(PlaylistHit {
                id: playlist.id,
                name: playlist.name,
                owner: playlist.owner,
                cover: playlist.cover,
            })))
        }
        _ => anyhow::bail!("link has no searchable metadata"),
    }
}

/// Extracts the single hit resolved from a guest-catalogue link lookup, propagating any lookup
/// error while treating an all-empty response as an unresolved link rather than a failure.
fn guest_hit(found: Found) -> Result<Option<Hit>> {
    if let Some(track) = found.tracks?.into_iter().next() {
        return Ok(Some(Hit::Song(Box::new(track))));
    }
    if let Some(artist) = found.artists?.into_iter().next() {
        return Ok(Some(Hit::Artist(ArtistHit {
            name: artist.name,
            id: Some(artist.id),
            cover: artist.cover,
            saved: 0,
        })));
    }
    if let Some(album) = found.albums?.into_iter().next() {
        return Ok(Some(Hit::Album(AlbumHit {
            id: album.id,
            name: album.name,
            artists: album.artists,
            artist_refs: album.artist_refs,
            cover: album.cover,
            year: album.year,
        })));
    }
    if let Some(list) = found.playlists?.into_iter().next() {
        return Ok(Some(Hit::Playlist(PlaylistHit {
            id: list.id,
            name: list.name,
            owner: list.owner,
            cover: list.cover,
        })));
    }
    Ok(None)
}

/// A result of the outside service `service` as an outside song: its id the service's own under
/// the service's kind, and its album without its id, which names the service's page and would
/// be read as the account's. Each artist keeps the service's own id inside the id the signed-in
/// provider mints for it when the provider keeps profiles of that service's artists, and is
/// plain text otherwise. `None` for a result with no song id.
pub(crate) fn outside_song(
    service: &str,
    mut track: Track,
    profiles: Option<&dyn ArtistProfiles>,
) -> Option<Track> {
    let id = track.id.take()?.into_provider()?;
    track.id = Some(TrackId::outside(service, id));
    track.album_id = None;
    track.artist_refs = track
        .artist_refs
        .iter()
        .map(|artist| ArtistRef {
            // A plain video channel, as of a fan upload, is no artist and gets no profile.
            id: profiles.filter(|_| !artist.channel).and_then(|profiles| {
                profiles.outside_artist(
                    service,
                    artist.id.as_ref().map(ItemId::as_str),
                    &artist.name,
                )
            }),
            ..artist.clone()
        })
        .collect();
    Some(track)
}

/// A late outside response can make a search usable even after the account search failed.
fn has_matches(hits: &[Hit], sections: &[Section]) -> bool {
    !hits.is_empty()
        || sections
            .iter()
            .any(|section| matches!(&section.answer, Answer::Found(tracks) if !tracks.is_empty()))
}

/// Joins failed category errors for Retry, leaving [`Search::error`] to hide them while matches
/// remain visible.
fn catalog_error(mut trouble: Vec<String>) -> Option<String> {
    trouble.dedup();
    (!trouble.is_empty()).then(|| trouble.join(" · "))
}

/// Exposes a stored category failure only once ranking has settled and no matches remain.
fn visible_error<'a>(
    error: Option<&'a str>,
    ranking: bool,
    hits: &[Hit],
    sections: &[Section],
) -> Option<&'a str> {
    error.filter(|_| !ranking && !has_matches(hits, sections))
}

fn next_answer_revision() -> u64 {
    ANSWER_REVISION.fetch_add(1, Ordering::Relaxed) + 1
}

/// Records the request's start `revision` whenever at least one category in `found` succeeded
/// (even empty), and marks `served` only when every category succeeded.
fn record_answer(
    query: &str,
    revision: u64,
    found: &Found,
    served: &mut Option<String>,
    answer_revision: &mut Option<u64>,
) {
    let any_ok = found.tracks.is_ok()
        || found.albums.is_ok()
        || found.playlists.is_ok()
        || found.artists.is_ok();
    if any_ok {
        *answer_revision = Some(answer_revision.map_or(revision, |current| current.max(revision)));
    }
    if all_categories_answered(found) {
        *served = Some(query.to_owned());
    }
}

fn all_categories_answered(found: &Found) -> bool {
    found.tracks.is_ok() && found.albums.is_ok() && found.playlists.is_ok() && found.artists.is_ok()
}

/// Waits out `pause` unless `hurry` is notified first. A notification sent before the wait
/// begins still cuts it short, so Enter pressed in the same frame as the last keystroke counts.
async fn pause_unless_hurried(pause: impl Future<Output = ()>, hurry: &Notify) {
    tokio::select! {
        () = pause => {}
        () = hurry.notified() => {}
    }
}

/// What a search following another one's request does each time that search changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handoff {
    /// Take its ranked, complete answer.
    Adopt,
    /// Keep waiting, since its request or the ranking of its answer is still running.
    Wait,
    /// Ask the provider itself, since that search moved on or ended without a complete answer.
    TakeOver,
}

/// Where a search stands on its query: all a search following its request needs to know.
#[derive(Clone, Copy)]
struct Progress<'a> {
    query: &'a str,
    linked: bool,
    served: Option<&'a str>,
    answer_revision: Option<u64>,
    /// Waiting out the typing pause or the provider's answer.
    asking: bool,
    /// Asking, ranking, or ranking again against arriving library pages.
    busy: bool,
}

impl Progress<'_> {
    /// The revision of the latest plain-text provider answer (complete or partial) for
    /// `trimmed`, if any, including while a retry or background rank is still running.
    fn answer_revision_for(&self, trimmed: &str) -> Option<u64> {
        (self.query == trimmed && !self.linked)
            .then_some(self.answer_revision)
            .flatten()
    }

    /// Whether this holds a fully served, ranked plain-text answer for `trimmed`.
    fn is_ready_for(&self, trimmed: &str) -> bool {
        !trimmed.is_empty()
            && self.served == Some(trimmed)
            && self.answer_revision_for(trimmed).is_some()
            && !self.busy
    }

    /// Whether this is still asking the provider for the plain-text query `trimmed`, or ranking
    /// the complete answer it just received.
    fn is_asking(&self, trimmed: &str) -> bool {
        !trimmed.is_empty()
            && self.query == trimmed
            && !self.linked
            && (self.asking || (self.served == Some(trimmed) && self.busy))
    }

    /// What a search asking `trimmed`, and holding an answer to it at revision `held`, does
    /// about this progress.
    fn handoff(&self, trimmed: &str, held: Option<u64>) -> Handoff {
        if self.is_ready_for(trimmed) && can_adopt_answer(held, self.answer_revision) {
            Handoff::Adopt
        } else if self.is_asking(trimmed) {
            Handoff::Wait
        } else {
            Handoff::TakeOver
        }
    }
}

/// Whether a completed answer at `incoming` should replace `current`.
fn can_adopt_answer(current: Option<u64>, incoming: Option<u64>) -> bool {
    incoming.is_some_and(|incoming| current.is_none_or(|current| incoming > current))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutsideAction {
    Keep,
    Clear,
    Ask,
}

/// Whether settings permit asking outside catalogs (opted in and not in explicit Offline Mode).
fn outside_permitted(outside_search: bool, offline_mode: bool) -> bool {
    outside_search && !offline_mode
}

/// Decides how a settings change affects outside catalog searches: disabling outside search or
/// turning on Offline Mode clears them, re-enabling both re-requests them, and unrelated changes
/// avoid duplicate work.
fn outside_setting_action(
    was_allowed: bool,
    outside_search: bool,
    offline_mode: bool,
) -> (bool, OutsideAction) {
    let allowed = outside_permitted(outside_search, offline_mode);
    let action = match (was_allowed, allowed) {
        (_, false) => OutsideAction::Clear,
        (false, true) => OutsideAction::Ask,
        (true, true) => OutsideAction::Keep,
    };
    (allowed, action)
}

/// Sign-in can restore a client while Offline Mode is still enabled.
fn outside_online(offline_mode: bool, local_only: bool, has_client: bool) -> bool {
    !offline_mode && !local_only && has_client
}
/// Resets `outside`'s section back to `Waiting` if it failed, leaving successful and
/// in-flight sections untouched.
fn retry_outside_section(sections: &mut [Section], outside: Outside) -> bool {
    let Some(section) = sections
        .iter_mut()
        .find(|section| section.outside == outside)
    else {
        return false;
    };
    if !matches!(section.answer, Answer::Failed) {
        return false;
    }
    section.answer = Answer::Waiting;
    true
}

/// Whether `hit` belongs to the listener's own library or favorites.
fn in_library(hit: &Hit, library: &Library) -> bool {
    match hit {
        Hit::Song(track) => track
            .id
            .as_ref()
            .is_some_and(|id| library.track_in_library(id) || library.saved(id)),
        Hit::Artist(artist) => {
            artist.saved > 0
                || artist
                    .id
                    .as_ref()
                    .is_some_and(|id| library.saved_artist(id) || library.artist(id).is_some())
        }
        Hit::Album(album) => library.in_library(&album.id) || library.saved_album(&album.id),
        Hit::Playlist(list) => library.playlist(&list.id).is_some(),
    }
}

/// The top artist's id when `hits` leads with an unambiguous exact openable artist for `query`.
fn top_exact_artist<'a>(hits: &'a [Hit], query: &Query) -> Option<&'a ItemId> {
    let Some(Hit::Artist(artist)) = hits.first() else {
        return None;
    };
    let artist_id = artist.id.as_ref()?;
    if query.terms.is_empty() || !query.exact_artist(&artist.name) {
        return None;
    }
    if ambiguous_artist(&hits[1..], artist_id, query) {
        return None;
    }
    Some(artist_id)
}

/// Whether `hits` also contains another artist with a different (or missing) id whose name
/// matches `query` as an exact artist, including distinct local and streaming ids.
fn ambiguous_artist(hits: &[Hit], artist_id: &ItemId, query: &Query) -> bool {
    hits.iter().any(|hit| match hit {
        Hit::Artist(other) => {
            other.id.as_ref() != Some(artist_id) && query.exact_artist(&other.name)
        }
        Hit::Song(track) => has_other_exact_artist(&track.artist_refs, artist_id, query),
        Hit::Album(album) => has_other_exact_artist(&album.artist_refs, artist_id, query),
        Hit::Playlist(_) => false,
    })
}

fn has_other_exact_artist(credits: &[ArtistRef], artist_id: &ItemId, query: &Query) -> bool {
    credits.iter().any(|credit| {
        !credit.channel
            && credit.id.as_ref().is_some_and(|id| id != artist_id)
            && query.exact_artist(&credit.name)
    })
}

/// Whether `hit` is a playable song or an album credited to `artist_id` through a typed artist
/// reference rather than a video channel or plain name.
fn credited_to(hit: &Hit, artist_id: &ItemId, albums: &[Album]) -> bool {
    match hit {
        Hit::Song(track) => track.playable && has_artist(&track.artist_refs, artist_id),
        // A derived album carries the track's display credits, even on compilations.
        Hit::Album(hit) => albums
            .iter()
            .any(|album| album.id == hit.id && has_artist(&album.artist_refs, artist_id)),
        Hit::Artist(_) | Hit::Playlist(_) => false,
    }
}

/// Matches recordings by title, version and ISRC. Without both codes, require a plain
/// recording with the same credited artists and known durations within two seconds.
fn same_recording(left: &Track, right: &Track) -> bool {
    fn isrc(track: &Track) -> Option<&str> {
        track
            .meta
            .isrc
            .as_deref()
            .map(str::trim)
            .filter(|code| !code.is_empty())
    }

    if [left, right]
        .iter()
        .any(|track| track.id.as_ref().and_then(TrackId::service) == Some(music::SOUNDCLOUD))
    {
        // Blended results already compared recording metadata. Never demote a distinct upload.
        return left.id == right.id;
    }
    let left_name = left.name.trim();
    let right_name = right.name.trim();
    if left_name.is_empty()
        || !left_name.eq_ignore_ascii_case(right_name)
        || left.explicit != right.explicit
    {
        return false;
    }

    let versions = left.versions();
    if versions != right.versions() {
        return false;
    }

    if let (Some(left), Some(right)) = (isrc(left), isrc(right)) {
        return left.eq_ignore_ascii_case(right);
    }

    if !versions.is_empty()
        || left.duration.is_zero()
        || right.duration.is_zero()
        || left.duration.abs_diff(right.duration) > Duration::from_secs(2)
    {
        return false;
    }
    // A release can label a remix or remaster without changing the individual song titles.
    if left.album != right.album
        && (music::version::versioned_release(&left.album)
            || music::version::versioned_release(&right.album))
    {
        return false;
    }

    let Some(left_artists) = typed_artist_ids(&left.artist_refs) else {
        return false;
    };
    let Some(right_artists) = typed_artist_ids(&right.artist_refs) else {
        return false;
    };
    left_artists == right_artists
}

/// Sorted, deduplicated artist ids when `credits` is non-empty and every entry is a non-channel
/// artist with an id.
fn typed_artist_ids(credits: &[ArtistRef]) -> Option<Vec<&ItemId>> {
    if credits.is_empty() {
        return None;
    }
    let mut ids = Vec::with_capacity(credits.len());
    for credit in credits {
        if credit.channel {
            return None;
        }
        let id = credit.id.as_ref().filter(|id| !id.is_empty())?;
        ids.push(id);
    }
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}

fn has_artist(credits: &[ArtistRef], artist_id: &ItemId) -> bool {
    credits
        .iter()
        .any(|credit| !credit.channel && credit.id.as_ref() == Some(artist_id))
}

/// Fill unsaved song slots with distinct recordings, relaxing the album limit before
/// allowing repeats. Keep the chosen songs in rank order and saved rows in place.
fn diversify_songs<'a>(
    selected: &mut [&'a Hit],
    pool: &'a [Hit],
    album_cap: Option<usize>,
    saved: impl Fn(&Hit) -> bool,
    mut eligible: impl FnMut(&'a Track) -> bool,
) {
    let mut slots = Vec::new();
    let mut occupied: Vec<&'a Track> = Vec::new();
    for (at, &hit) in selected.iter().enumerate() {
        let Hit::Song(track) = hit else {
            continue;
        };
        if !track.playable {
            continue;
        }
        if saved(hit) {
            occupied.push(track);
        } else if eligible(track) {
            slots.push(at);
        }
    }
    let needed = slots.len();
    if needed == 0 {
        return;
    }

    let candidates: Vec<(&'a Hit, &'a Track)> = pool
        .iter()
        .filter_map(|hit| match hit {
            Hit::Song(track) if track.playable && !saved(hit) && eligible(track) => {
                Some((hit, track.as_ref()))
            }
            _ => None,
        })
        .collect();
    if candidates.len() <= needed {
        return;
    }

    let mut chosen: Vec<usize> = Vec::with_capacity(needed);
    let mut pick = |allow_over_cap: bool, allow_dup: bool| {
        for (at, &(_, track)) in candidates.iter().enumerate() {
            if chosen.len() == needed {
                break;
            }
            if chosen.contains(&at)
                || (!allow_dup && occupied.iter().any(|seen| same_recording(seen, track)))
            {
                continue;
            }
            if !allow_over_cap
                && let (Some(cap), Some(album_id)) = (album_cap, track.album_id.as_ref())
                && occupied
                    .iter()
                    .filter(|seen| seen.album_id.as_ref() == Some(album_id))
                    .count()
                    >= cap
            {
                continue;
            }
            chosen.push(at);
            occupied.push(track);
        }
    };
    if album_cap.is_some() {
        pick(false, false);
    }
    pick(true, false);
    pick(true, true);

    chosen.sort_unstable();
    for (slot, at) in slots.into_iter().zip(chosen) {
        selected[slot] = candidates[at].0;
    }
}

/// Diversify within each provider so a saved upload or remix cannot displace a primary hit.
fn shortlist(
    hits: &[Hit],
    limit: usize,
    asked: &str,
    albums: &[Album],
    saved: impl Fn(&Hit) -> bool,
) -> Vec<Hit> {
    let split = hits
        .iter()
        .position(|hit| hit.priority() == SearchPriority::SoundCloud);
    let (primary, fallback) = hits.split_at(split.unwrap_or(hits.len()));
    let mut selected = shortlist_group(primary, limit, asked, albums, &saved);
    if selected.len() < limit && !fallback.is_empty() {
        selected.extend(shortlist_group(
            fallback,
            limit - selected.len(),
            asked,
            albums,
            saved,
        ));
    }
    selected
}

/// Let one unsaved playlist compete for a row. Take more in rank order only when
/// music and saved playlists would otherwise leave the dropdown short.
fn shortlist_group(
    hits: &[Hit],
    limit: usize,
    asked: &str,
    albums: &[Album],
    saved: impl Fn(&Hit) -> bool,
) -> Vec<Hit> {
    const MAX_PER_ALBUM: usize = 2;

    if limit == 0 || hits.is_empty() {
        return Vec::new();
    }
    let unsaved = |hit: &Hit| matches!(hit, Hit::Playlist(_)) && !saved(hit);
    let others = hits.iter().filter(|hit| !unsaved(hit)).take(limit).count();
    let slots = (limit - others).max(1);
    let mut seen = 0;
    let keep = |hit: &&Hit| {
        if !unsaved(hit) {
            return true;
        }
        seen += 1;
        seen <= slots
    };
    let query = Query::new(asked);
    let mut selected: Vec<&Hit> = match top_exact_artist(hits, &query) {
        Some(artist_id) => {
            let mut selected: Vec<&Hit> = std::iter::once(&hits[0])
                .chain(
                    hits[1..]
                        .iter()
                        .filter(|hit| saved(hit) || credited_to(hit, artist_id, albums)),
                )
                .chain(
                    hits[1..]
                        .iter()
                        .filter(|hit| !saved(hit) && !credited_to(hit, artist_id, albums)),
                )
                .filter(keep)
                .take(limit)
                .collect();
            diversify_songs(
                &mut selected,
                &hits[1..],
                Some(MAX_PER_ALBUM),
                &saved,
                |track| has_artist(&track.artist_refs, artist_id),
            );
            selected
        }
        None => {
            let mut selected: Vec<&Hit> = hits.iter().filter(keep).take(limit).collect();
            if !query.terms.is_empty() {
                let mut folded = Folded::default();
                for exact in [true, false] {
                    diversify_songs(&mut selected, hits, None, &saved, |track| {
                        // Match the same fields as song ranking, without the provider rank floor.
                        let fields = [
                            (TITLE, track.name.as_str()),
                            (ARTIST, &*track.artists),
                            (ALBUM, &*track.album),
                        ];
                        fit(&fields, &query, &mut folded)
                            .is_some_and(|score| (score >= EXACT - LOOSE_PENALTY) == exact)
                    });
                }
            }
            selected
        }
    };
    selected.sort_by_key(|hit| matches!(hit, Hit::Playlist(_)));
    selected.into_iter().cloned().collect()
}

fn hit_name(hit: &Hit) -> &str {
    match hit {
        Hit::Song(track) => &track.name,
        Hit::Artist(artist) => &artist.name,
        Hit::Album(album) => &album.name,
        Hit::Playlist(playlist) => &playlist.name,
    }
}

/// Tells whether two hits are the same item, so the linked item appears only once in the
/// suggestions and the best match only once on the page.
fn same_hit(left: &Hit, right: &Hit) -> bool {
    match (left, right) {
        (Hit::Song(left), Hit::Song(right)) => left.id.is_some() && left.id == right.id,
        (Hit::Artist(left), Hit::Artist(right)) => left.id.is_some() && left.id == right.id,
        (Hit::Album(left), Hit::Album(right)) => left.id == right.id,
        (Hit::Playlist(left), Hit::Playlist(right)) => left.id == right.id,
        _ => false,
    }
}

/// Keeps a resolved link hit at the front of `hits` without duplicating it.
fn pin_linked(hits: &mut Vec<Hit>, linked: Option<&Hit>) {
    if let Some(linked) = linked {
        hits.retain(|hit| !same_hit(hit, linked));
        hits.insert(0, linked.clone());
    }
}

fn is_hidden_track(track: &Track, hidden: &impl Fn(&TrackId) -> bool) -> bool {
    track.id.as_ref().is_some_and(hidden)
}

/// Drops song hits whose track id is hidden so deleted local files vanish immediately and never
/// return from an obsolete catalog copy.
fn drop_hidden_songs(hits: &mut Vec<Hit>, hidden: impl Fn(&TrackId) -> bool) {
    hits.retain(|hit| !matches!(hit, Hit::Song(track) if is_hidden_track(track, &hidden)));
}

/// Applies post-ranking adjustments to `hits` on the UI thread: keeps any resolved link at the
/// front, removes hidden local tracks and fills cached artist portraits.
fn finalize_hits(
    hits: &mut Vec<Hit>,
    linked: Option<&Hit>,
    library: &Library,
    portraits: &Portraits,
) {
    pin_linked(hits, linked);
    drop_hidden_songs(hits, |id| library.local_track_hidden(id));
    portraits.fill(hits);
}

/// Checks the cooperative cancellation flag every `CANCEL_STRIDE` rows.
fn cancelled(stop: Option<&AtomicBool>, step: usize) -> bool {
    step.is_multiple_of(CANCEL_STRIDE) && stop.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Finds which catalog track ids already appear in `library` in a single pass, avoiding
/// per-catalog scans and O(library) index allocations on background ranks.
fn kept_catalog_ids<'a>(
    library: &[&'a [Track]],
    candidates: impl Iterator<Item = &'a TrackId>,
    stop: Option<&AtomicBool>,
) -> Option<HashSet<&'a TrackId>> {
    let mut wanted: HashSet<&'a TrackId> = candidates.collect();
    if wanted.is_empty() {
        return Some(HashSet::new());
    }
    let mut found = HashSet::with_capacity(wanted.len());
    for (step, track) in library.iter().copied().flatten().enumerate() {
        if cancelled(stop, step) {
            return None;
        }
        if let Some(id) = track.id.as_ref()
            && wanted.remove(id)
        {
            found.insert(id);
            if wanted.is_empty() {
                break;
            }
        }
    }
    Some(found)
}

/// The hits for `asked`, best first: the provider's `catalog`, what the library holds that fits
/// with artists drawn from the first two. The library comes as
/// one list per shelf. The command line ranks with this too, so it finds what the search page
/// finds.
pub(crate) fn rank(
    library: &[&[Track]],
    albums: &[&[Album]],
    playlists: &[&[Playlist]],
    catalog: &Catalog,
    portraits: &HashMap<String, String>,
    asked: &str,
) -> Vec<Hit> {
    let mut hits = rank_kept(
        SearchRows {
            tracks: library,
            albums,
            playlists,
        },
        &|id| kept(library, id),
        catalog,
        asked,
        None,
    )
    .map(|ranked| ranked.hits)
    .unwrap_or_default();
    fill_portraits(&mut hits, portraits);
    hits
}

/// Ranks search hits using `kept` to skip provider songs the library already holds, stopping
/// early if `stop` is raised.
fn rank_kept(
    rows: SearchRows<'_>,
    kept: &dyn Fn(&TrackId) -> bool,
    catalog: &Catalog,
    asked: &str,
    stop: Option<&AtomicBool>,
) -> Option<Ranked> {
    let query = Query::new(asked);
    if query.terms.is_empty() {
        return Some(Ranked::default());
    }

    let mut folded = Folded::default();
    let mut all = songs(
        rows.tracks,
        kept,
        &catalog.tracks,
        &query,
        &mut folded,
        stop,
    )?;
    all.extend(artists(
        rows.tracks,
        catalog,
        rows.albums,
        &query,
        &mut folded,
        stop,
    )?);
    all.extend(albums_of(
        rows.albums,
        rows.tracks,
        catalog,
        &query,
        &mut folded,
        stop,
    )?);
    all.extend(playlists_of(
        rows.playlists,
        &catalog.playlists,
        &query,
        &mut folded,
        stop,
    )?);
    if stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return None;
    }
    order(&mut all, &query);

    let mut library_keys = HashSet::new();
    let hits = all
        .into_iter()
        .map(|scored| {
            if scored.from_library {
                library_keys.insert(scored.hit.key());
            }
            scored.hit
        })
        .collect();
    Some(Ranked { hits, library_keys })
}

/// The hits of `kind` for `asked` in the local library alone, best first and at most `take` of
/// them. `musicat play -s --local` and its siblings ask this, so they find what the search page
/// finds on the local library, with no provider searched.
pub(crate) fn matching(
    tracks: &[Track],
    albums: &[Album],
    playlists: &[Playlist],
    asked: &str,
    kind: Kind,
    take: usize,
) -> Vec<Hit> {
    rank(
        &[tracks],
        &[albums],
        &[playlists],
        &Catalog::default(),
        &HashMap::new(),
        asked,
    )
    .into_iter()
    .filter(|hit| hit.kind() == kind)
    .take(take)
    .collect()
}

fn songs(
    library: &[&[Track]],
    kept: &dyn Fn(&TrackId) -> bool,
    catalog: &[Track],
    query: &Query,
    folded: &mut Folded,
    stop: Option<&AtomicBool>,
) -> Option<Vec<Scored>> {
    let mut scored = Vec::new();
    let mut artist = CachedField::new(ARTIST);
    let mut album = CachedField::new(ALBUM);
    for (step, (track, rank)) in sources(library, catalog).enumerate() {
        if cancelled(stop, step) {
            return None;
        }
        if rank.is_some() && track.id.as_ref().is_some_and(kept) {
            continue;
        }

        let matched = match query.terms.as_slice() {
            [term] => {
                let mut best = score_weighted(TITLE, &track.name, term, folded);
                if best < ARTIST * EXACT {
                    best = best.max(artist.score(&track.artists, term, folded));
                }
                if best < ALBUM * EXACT {
                    best = best.max(album.score(&track.album, term, folded));
                }
                (best > 0).then_some((best * 100 / (TITLE * EXACT)).min(100))
            }
            _ => {
                let fields = [
                    (TITLE, track.name.as_str()),
                    (ARTIST, &*track.artists),
                    (ALBUM, &*track.album),
                ];
                fit(&fields, query, folded)
            }
        };
        let Some(score) = favored(matched, rank).max(rank) else {
            continue;
        };

        scored.push(Scored {
            priority: track.search_priority(),
            score,
            popularity: track.popularity,
            from_library: rank.is_none(),
            hit: track,
        });
    }

    Some(
        capped(scored)
            .into_iter()
            .map(|scored| scored.map(|track| Hit::Song(Box::new(track.clone()))))
            .collect(),
    )
}

/// Caches the last raw field value and weighted single-term score (including `0` misses) so
/// consecutive tracks with the same artist or album skip re-checking.
struct CachedField<'a> {
    weight: u32,
    last: Option<(&'a str, u32)>,
}

impl<'a> CachedField<'a> {
    fn new(weight: u32) -> Self {
        Self { weight, last: None }
    }

    fn score(&mut self, value: &'a str, term: &Term, folded: &mut Folded) -> u32 {
        if let Some((last, score)) = self.last
            && (std::ptr::eq(last, value) || last == value)
        {
            return score;
        }
        let score = score_weighted(self.weight, value, term, folded);
        self.last = Some((value, score));
        score
    }
}

/// Weighted single-term score for one raw field, skipping folding when `may_hold` rules it out.
fn score_weighted(weight: u32, value: &str, term: &Term, folded: &mut Folded) -> u32 {
    if !may_hold(value, term) {
        return 0;
    }
    let value = &folded.fold(std::iter::once(value))[0];
    weight * score_field(value, term)
}

/// An album as one of the lists `albums_of` draws from holds it, borrowed until it makes the cut.
struct AlbumRow<'a> {
    id: &'a ItemId,
    name: &'a str,
    artists: &'a str,
    artist_refs: &'a [ArtistRef],
    cover: Option<&'a str>,
    rank: Option<u32>,
    popularity: u32,
    year: i32,
}

impl AlbumRow<'_> {
    fn hit(&self) -> Hit {
        Hit::Album(AlbumHit {
            id: self.id.clone(),
            name: self.name.to_owned(),
            artists: self.artists.to_owned(),
            artist_refs: self.artist_refs.to_vec(),
            cover: self.cover.map(str::to_owned),
            year: self.year,
        })
    }
}

fn albums_of(
    albums: &[&[Album]],
    library: &[&[Track]],
    catalog: &Catalog,
    query: &Query,
    folded: &mut Folded,
    stop: Option<&AtomicBool>,
) -> Option<Vec<Scored>> {
    let saved = albums.iter().copied().flatten().map(|album| AlbumRow {
        id: &album.id,
        name: &album.name,
        artists: &album.artists,
        artist_refs: &album.artist_refs,
        cover: album.cover.as_deref(),
        rank: None,
        popularity: 0,
        year: album.year,
    });
    let total = catalog.albums.len();
    let found = catalog
        .albums
        .iter()
        .enumerate()
        .map(move |(at, album)| AlbumRow {
            id: &album.id,
            name: &album.name,
            artists: &album.artists,
            artist_refs: &album.artist_refs,
            cover: album.cover.as_deref(),
            rank: Some(placed(at, total)),
            popularity: 0,
            year: album.year,
        });
    let derived = sources(library, &catalog.tracks).filter_map(|(track, rank)| {
        if !lends_cards(track, rank.is_none()) {
            return None;
        }
        Some(AlbumRow {
            id: track.album_id.as_ref()?,
            name: &track.album,
            artists: &track.artists,
            artist_refs: &track.artist_refs,
            cover: track.cover.as_deref(),
            rank,
            popularity: track.popularity,
            year: 0,
        })
    });

    let mut scored = Vec::new();
    let mut seen: HashSet<&ItemId> = HashSet::new();
    for (step, row) in saved.chain(found).chain(derived).enumerate() {
        if cancelled(stop, step) {
            return None;
        }
        // an album already listed stays as it was first found, however this row fits
        if !seen.is_empty() && seen.contains(row.id) {
            continue;
        }
        let fields = [(TITLE, row.name), (ARTIST, row.artists)];
        let Some(score) = favored(fit(&fields, query, folded), row.rank).max(inherited(row.rank))
        else {
            continue;
        };
        seen.insert(row.id);

        scored.push(Scored {
            priority: SearchPriority::for_item(Some(row.id)),
            score,
            popularity: row.popularity,
            from_library: row.rank.is_none(),
            hit: row,
        });
    }

    Some(
        capped(scored)
            .into_iter()
            .map(|scored| scored.map(|row| row.hit()))
            .collect(),
    )
}

fn playlists_of(
    playlists: &[&[Playlist]],
    catalog: &[Playlist],
    query: &Query,
    folded: &mut Folded,
    stop: Option<&AtomicBool>,
) -> Option<Vec<Scored>> {
    let total = catalog.len();
    let saved = playlists
        .iter()
        .copied()
        .flatten()
        .map(|playlist| (playlist, None));
    let found = catalog
        .iter()
        .enumerate()
        .map(move |(at, playlist)| (playlist, Some(placed(at, total))));

    let mut scored = Vec::new();
    let mut seen: HashSet<&ItemId> = HashSet::new();
    for (step, (playlist, rank)) in saved.chain(found).enumerate() {
        if cancelled(stop, step) {
            return None;
        }
        if !seen.is_empty() && seen.contains(&playlist.id) {
            continue;
        }
        let fields = [
            (TITLE, playlist.name.as_str()),
            (ARTIST, playlist.owner.as_str()),
        ];
        let Some(score) = favored(fit(&fields, query, folded), rank).max(inherited(rank)) else {
            continue;
        };
        seen.insert(&playlist.id);

        scored.push(Scored {
            priority: SearchPriority::for_item(Some(&playlist.id)),
            score,
            popularity: 0,
            from_library: rank.is_none(),
            hit: playlist,
        });
    }

    Some(
        capped(scored)
            .into_iter()
            .map(|scored| {
                scored.map(|playlist| {
                    Hit::Playlist(PlaylistHit {
                        id: playlist.id.clone(),
                        name: playlist.name.clone(),
                        owner: playlist.owner.clone(),
                        cover: playlist.cover.clone(),
                    })
                })
            })
            .collect(),
    )
}

/// Where an artist credit came from during ranking, separating library provenance from the
/// saved-track count shown on artist hits.
#[derive(Clone, Copy)]
enum ArtistSource {
    Catalog,
    LibraryTrack,
    LibraryAlbum,
}

/// One artist `artists` has gathered so far, borrowed from the rows that credit it until it
/// makes the cut.
struct Tally<'a> {
    name: &'a str,
    id: Option<&'a ItemId>,
    cover: Option<&'a str>,
    saved: usize,
}

impl Tally<'_> {
    fn hit(&self) -> Hit {
        Hit::Artist(ArtistHit {
            name: self.name.to_owned(),
            id: self.id.cloned(),
            cover: self.cover.map(str::to_owned),
            saved: self.saved,
        })
    }
}

/// The artists `artists` has gathered, with indexes that find the tally a credit belongs to
/// without scanning them all. Each index holds the earliest tally it applies to, so a credit
/// joins the same tally a front-to-back scan would pick.
#[derive(Default)]
struct Tallies<'a> {
    rows: Vec<Scored<Tally<'a>>>,
    /// The earliest tally holding each id.
    by_id: HashMap<&'a ItemId, usize>,
    /// The tally of each name that has no id yet. There is at most one, since a credit without
    /// an id joins it.
    nameless: HashMap<&'a str, usize>,
    /// The earliest tally of each name holding a streaming id.
    streaming: HashMap<&'a str, usize>,
}

impl<'a> Tallies<'a> {
    /// The first tally the credit belongs to. Credits with the same id share one, and a credit
    /// without an id joins one of the same name, except that a local artist keeps apart from a
    /// streaming one of the same name.
    fn find(&self, name: &str, id: Option<&ItemId>) -> Option<usize> {
        let [first, second] = match id {
            Some(id) => [
                self.by_id.get(id),
                self.nameless.get(name).filter(|_| !id.is_local()),
            ],
            None => [self.streaming.get(name), self.nameless.get(name)],
        };
        first.into_iter().chain(second).copied().min()
    }

    /// Adds a credit to the tally it belongs to, or starts a tally for it.
    fn record(
        &mut self,
        name: &'a str,
        id: Option<&'a ItemId>,
        cover: Option<&'a str>,
        score: u32,
        popularity: u32,
        source: ArtistSource,
    ) {
        let mine = usize::from(matches!(source, ArtistSource::LibraryTrack));
        let from_library = !matches!(source, ArtistSource::Catalog);
        let Some(at) = self.find(name, id) else {
            let at = self.rows.len();
            match id {
                Some(id) => self.identified(name, id, at),
                None => {
                    self.nameless.insert(name, at);
                }
            }
            self.rows.push(Scored {
                priority: SearchPriority::for_item(id),
                score,
                popularity,
                from_library,
                hit: Tally {
                    name,
                    id,
                    cover,
                    saved: mine,
                },
            });
            return;
        };

        let row = &mut self.rows[at];
        row.score = row.score.max(score);
        row.popularity = row.popularity.max(popularity);
        row.from_library |= from_library;
        row.hit.saved += mine;
        row.hit.cover = row.hit.cover.or(cover);
        if let Some(id) = id
            && row.hit.id.is_none()
        {
            row.hit.id = Some(id);
            row.priority = SearchPriority::for_item(Some(id));
            let name = row.hit.name;
            self.nameless.remove(name);
            self.identified(name, id, at);
        }
    }

    /// Files the tally at `at` under the id it now holds.
    fn identified(&mut self, name: &'a str, id: &'a ItemId, at: usize) {
        let earliest = self.by_id.entry(id).or_insert(at);
        *earliest = (*earliest).min(at);
        if !id.is_local() {
            let earliest = self.streaming.entry(name).or_insert(at);
            *earliest = (*earliest).min(at);
        }
    }
}

/// The artists that fit `query`. The ones the provider's artist search found rank by their whole
/// place in its answer, as found songs do. Artists drawn from songs get only part of their song's
/// place, so they come after the found ones unless their name fits the query better. A plain video
/// channel credited on a track or album is never offered as an artist.
fn artists(
    library: &[&[Track]],
    catalog: &Catalog,
    albums: &[&[Album]],
    query: &Query,
    folded: &mut Folded,
    stop: Option<&AtomicBool>,
) -> Option<Vec<Scored>> {
    if stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return None;
    }
    let mut tallies = Tallies::default();
    let mut scores: HashMap<&str, Option<u32>> = HashMap::new();
    let mut score_name = |name| {
        *scores
            .entry(name)
            .or_insert_with(|| named(name, query, folded))
    };

    let total = catalog.artists.len();
    for (at, found) in catalog.artists.iter().enumerate() {
        let rank = Some(placed(at, total));
        let Some(score) = favored(score_name(found.name.as_str()), rank).max(rank) else {
            continue;
        };
        let id = Some(&found.id);
        let cover = found.cover.as_deref().filter(|url| !url.is_empty());
        tallies.record(&found.name, id, cover, score, 0, ArtistSource::Catalog);
    }
    for (step, (track, rank)) in sources(library, &catalog.tracks).enumerate() {
        if cancelled(stop, step) {
            return None;
        }
        if !lends_cards(track, rank.is_none()) {
            continue;
        }
        for artist in track.artist_refs.iter().filter(|artist| !artist.channel) {
            let Some(score) = favored(score_name(artist.name.as_str()), rank).max(inherited(rank))
            else {
                continue;
            };
            let id = artist.id.as_ref();
            let source = match rank {
                Some(_) => ArtistSource::Catalog,
                None => ArtistSource::LibraryTrack,
            };
            tallies.record(&artist.name, id, None, score, track.popularity, source);
        }
    }
    for (step, album) in albums.iter().copied().flatten().enumerate() {
        if cancelled(stop, step) {
            return None;
        }
        for artist in album.artist_refs.iter().filter(|artist| !artist.channel) {
            let Some(score) = favored(score_name(artist.name.as_str()), None) else {
                continue;
            };
            let id = artist.id.as_ref();
            tallies.record(&artist.name, id, None, score, 0, ArtistSource::LibraryAlbum);
        }
    }

    Some(
        capped(tallies.rows)
            .into_iter()
            .map(|scored| scored.map(|tally| tally.hit()))
            .collect(),
    )
}

fn sources<'a>(
    library: &'a [&'a [Track]],
    catalog: &'a [Track],
) -> impl Iterator<Item = (&'a Track, Option<u32>)> {
    let total = catalog.len();

    library
        .iter()
        .copied()
        .flatten()
        .map(|track| (track, None))
        .chain(
            catalog
                .iter()
                .enumerate()
                .map(move |(at, track)| (track, Some(placed(at, total)))),
        )
}

/// Whether `track` may raise artist and album cards from its credits. A guest catalogue is asked
/// for songs alone, so a song it found stays a song, its credits still clickable, and never adds
/// an uploader or a single as a card. A `kept` song lends its credits wherever it came from.
fn lends_cards(track: &Track, kept: bool) -> bool {
    kept || !track.id.as_ref().is_some_and(TrackId::is_outside)
}

fn placed(at: usize, total: usize) -> u32 {
    if total <= 1 {
        return TOP;
    }
    let last = total - 1;
    TOP - (TOP - TAIL) * at.min(last) as u32 / last as u32
}

fn inherited(rank: Option<u32>) -> Option<u32> {
    rank.map(|score| score * DERIVED / 100)
}

fn favored(score: Option<u32>, rank: Option<u32>) -> Option<u32> {
    match rank {
        Some(_) => score,
        None => score.map(|score| score + MINE),
    }
}

/// Break a score and popularity tie in favour of an exact artist the listener can open.
/// Otherwise keep the order the results came in.
fn order(scored: &mut [Scored], query: &Query) {
    let exact_artist = |row: &Scored| {
        matches!(&row.hit, Hit::Artist(artist)
            if artist.id.is_some() && query.exact_artist(&artist.name))
    };
    scored.sort_by(|left, right| {
        ahead(left, right).then_with(|| exact_artist(right).cmp(&exact_artist(left)))
    });
}

/// Apply provider priority before both the category limit and the final ranking.
fn ahead<T>(left: &Scored<T>, right: &Scored<T>) -> std::cmp::Ordering {
    left.priority
        .cmp(&right.priority)
        .then(right.score.cmp(&left.score))
        .then(right.popularity.cmp(&left.popularity))
}

/// The best `LIMIT` of `scored` in `order`. It picks them out before sorting, so a query that
/// fits most of the library does not sort all of it.
fn capped<T>(scored: Vec<Scored<T>>) -> Vec<Scored<T>> {
    let mut placed: Vec<(usize, Scored<T>)> = scored.into_iter().enumerate().collect();
    let first = |(left_at, left): &(usize, Scored<T>), (right_at, right): &(usize, Scored<T>)| {
        ahead(left, right).then(left_at.cmp(right_at))
    };
    if placed.len() > LIMIT {
        placed.select_nth_unstable_by(LIMIT - 1, first);
        placed.truncate(LIMIT);
    }
    placed.sort_unstable_by(first);
    placed.into_iter().map(|(_, scored)| scored).collect()
}

/// The rows a search part answered with, or the rows it showed before when the request
/// failed. The failure is logged and recorded in `trouble`.
fn salvaged<T>(found: Result<Vec<T>>, kept: Vec<T>, trouble: &mut Vec<String>) -> Vec<T> {
    match found {
        Ok(found) => found,
        Err(error) => {
            log::warn!("search: {error:#}");
            trouble.push(format!("{error:#}"));
            kept
        }
    }
}

/// Whether the library holds the song `id`. Only the provider's few answers are checked, so a
/// scan costs less than hashing every id the library holds when there is no index to ask.
fn kept(library: &[&[Track]], id: &TrackId) -> bool {
    library
        .iter()
        .copied()
        .flatten()
        .any(|kept| kept.id.as_ref() == Some(id))
}

/// How well a trimmed, folded `field` fits `term`. Direct matches on folded text outrank
/// punctuation- and spacing-tolerant word-start matches so exact punctuation keeps priority.
fn score_field(field: &str, term: &Term) -> u32 {
    let direct = score(field, &term.folded);
    if direct == EXACT || term.compact.is_empty() || (direct == 0 && term.single_direct) {
        return direct;
    }
    direct.max(score_compact(field, &term.compact).saturating_sub(LOOSE_PENALTY))
}

/// How well a trimmed, folded `value` fits `term`. Every closer fit also contains the term, so a
/// value without it is turned away before the costlier checks.
fn score(value: &str, term: &str) -> u32 {
    if !value.contains(term) {
        return 0;
    }
    if value == term {
        return EXACT;
    }
    if value.starts_with(term) {
        return PREFIX;
    }
    match value.split_whitespace().any(|word| word.starts_with(term)) {
        true => WORD,
        false => INSIDE,
    }
}

/// Scores `needle` (already folded and stripped of ignored separators) against a folded `field`
/// at word starts while skipping whitespace, apostrophes, and separator punctuation, so
/// `"daftpunk"` matches `"Daft Punk"` and `"Best of Daft Punk"` without `"daft"` spanning
/// `"Red Afternoon"`.
fn score_compact(field: &str, needle: &str) -> u32 {
    if field.len() < needle.len() {
        return 0;
    }
    let mut chars = needle.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    let tail = chars.as_str();
    let mut at_word = true;
    let mut seen_content = false;
    for (index, ch) in field.char_indices() {
        if ch == '\'' {
            continue;
        }
        if ch.is_whitespace() || is_separator_punctuation(ch) {
            at_word = true;
            continue;
        }
        if at_word {
            if ch == first && field.len() - index >= needle.len() {
                let after = &field[index + ch.len_utf8()..];
                let rest = match tail.is_empty() {
                    true => Some(after),
                    false => strip_compact_prefix(after, tail),
                };
                if let Some(rest) = rest {
                    if seen_content {
                        return WORD;
                    }
                    return match rest.chars().any(|ch| !is_ignored_char(ch)) {
                        true => PREFIX,
                        false => EXACT,
                    };
                }
            }
            at_word = false;
        }
        seen_content = true;
    }
    0
}

/// If `field` starts with `needle` when ignored characters are skipped, returns the remaining
/// suffix of `field` right after the last matched character.
fn strip_compact_prefix<'a>(field: &'a str, needle: &str) -> Option<&'a str> {
    let mut want = needle.chars();
    let mut next = want.next()?;
    for (index, ch) in field.char_indices() {
        if is_ignored_char(ch) {
            continue;
        }
        if ch != next {
            return None;
        }
        match want.next() {
            Some(ch) => next = ch,
            None => return Some(&field[index + ch.len_utf8()..]),
        }
    }
    None
}

fn fit(fields: &[(u32, &str)], query: &Query, folded: &mut Folded) -> Option<u32> {
    let ceiling = fields.iter().map(|(weight, _)| *weight).max()? * EXACT;
    // every term has to fit, so a row that cannot hold them all is turned away before folding
    if !query
        .terms
        .iter()
        .all(|term| fields.iter().any(|(_, value)| may_hold(value, term)))
    {
        return None;
    }
    let values = folded.fold(fields.iter().map(|(_, value)| *value));
    let best = |term: &Term| {
        fields
            .iter()
            .zip(values)
            .map(|((weight, _), value)| weight * score_field(value, term))
            .max()
            .unwrap_or(0)
    };

    let spread = query.terms.iter().try_fold(0, |total, term| {
        let hit = best(term);
        (hit > 0).then_some(total + hit)
    })?;
    let mean = spread * 100 / (ceiling * query.terms.len() as u32);

    // a single term is the whole query, so it would score the same again
    let whole = match query.terms.len() {
        1 => 0,
        _ => best(&query.whole) * 100 / ceiling,
    };
    Some(mean.max(whole).min(100))
}

/// Whether `value` could match `term`, told without folding `value` on the fast path.
/// A non-ASCII `term` never lies in an ASCII `value`.
fn may_hold(value: &str, term: &Term) -> bool {
    if !term.ascii {
        return !value.is_ascii();
    }
    if term.compact.is_empty() {
        return !value.is_ascii() || holds_ascii(value.as_bytes(), term.folded.as_bytes());
    }
    may_hold_ascii_compact(value, term.compact.as_bytes())
}

/// Whether `value` could match lowercased, separator-free ASCII `needle` after folding.
/// Checks ASCII runs directly and tests non-ASCII characters with `fold_non_ascii`, leaving
/// uncertain Unicode continuations to full folding.
fn may_hold_ascii_compact(value: &str, needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return false;
    };
    let bytes = value.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte.is_ascii() {
            at += 1;
            if byte.eq_ignore_ascii_case(&first)
                && (rest.is_empty() || ascii_compact_tail(&bytes[at..], rest))
            {
                return true;
            }
            continue;
        }
        let Some(ch) = value[at..].chars().next() else {
            break;
        };
        let mut starts = false;
        fold_non_ascii(ch, |part| {
            if part == char::from(first) {
                starts = true;
            }
        });
        if starts {
            return true;
        }
        at += ch.len_utf8();
    }
    false
}

/// Whether `tail` could continue a compact match for lowercased ASCII `rest`, stopping at
/// the first non-ASCII byte so folding decides uncertain Unicode continuations.
fn ascii_compact_tail(tail: &[u8], rest: &[u8]) -> bool {
    let mut need = 0;
    for &byte in tail {
        if !byte.is_ascii() {
            return true;
        }
        if byte.eq_ignore_ascii_case(&rest[need]) {
            need += 1;
            if need == rest.len() {
                return true;
            }
        } else if !is_ascii_ignored(byte) {
            return false;
        }
    }
    false
}

/// Whether `value` contains the ASCII `term`, ignoring ASCII case.
fn holds_ascii(value: &[u8], term: &[u8]) -> bool {
    !term.is_empty()
        && value
            .windows(term.len())
            .any(|window| window.eq_ignore_ascii_case(term))
}

/// ASCII punctuation treated as word separators in compact matching, leaving meaningful
/// symbols like `+`, `#`, `$`, `&`, and `=` intact.
fn is_ascii_separator(byte: u8) -> bool {
    matches!(
        byte,
        b'.' | b','
            | b'/'
            | b'\\'
            | b'-'
            | b'_'
            | b':'
            | b';'
            | b'"'
            | b'('
            | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'!'
            | b'?'
    )
}

fn is_ascii_ignored(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == b'\'' || is_ascii_separator(byte)
}

fn is_separator_punctuation(ch: char) -> bool {
    if ch.is_ascii() {
        return is_ascii_separator(ch as u8);
    }
    matches!(
        ch,
        '\u{201C}'
            | '\u{201D}'
            | '\u{2026}'
            | '\u{00B7}'
            | '\u{2022}'
            | '\u{2027}'
            | '\u{30FB}'
            | '\u{00A1}'
            | '\u{00BF}'
            | '\u{00AB}'
            | '\u{00BB}'
            | '\u{3001}'
            | '\u{3002}'
            | '\u{FF0C}'
            | '\u{FF0E}'
            | '\u{FF01}'
            | '\u{FF1F}'
            | '\u{FF1A}'
            | '\u{FF1B}'
            | '\u{FF0F}'
            | '\u{FF08}'
            | '\u{FF09}'
    )
}

fn is_ignored_char(ch: char) -> bool {
    if ch.is_ascii() {
        return is_ascii_ignored(ch as u8);
    }
    ch.is_whitespace() || is_separator_punctuation(ch)
}

fn named(value: &str, query: &Query, folded: &mut Folded) -> Option<u32> {
    fit(&[(NAME, value)], query, folded)
}

/// Fills missing `Hit::Artist` covers from non-empty cached portrait URLs, keeping any
/// existing provider cover. Returns whether any hit was updated.
fn fill_portraits(hits: &mut [Hit], portraits: &HashMap<String, String>) -> bool {
    let mut changed = false;
    for hit in hits {
        if let Hit::Artist(artist) = hit
            && artist.cover.is_none()
            && let Some(id) = &artist.id
            && let Some(url) = portraits.get(id.as_str()).filter(|url| !url.is_empty())
        {
            artist.cover = Some(url.clone());
            changed = true;
        }
    }
    changed
}

/// Records fetched portrait answers and fills missing `Hit::Artist` covers in `hits` and
/// `preview_hits` in place, returning whether any visible cover changed.
fn apply_portraits(
    portraits: &mut Portraits,
    answered: Vec<(Vec<String>, HashMap<String, String>)>,
    hits: &mut [Hit],
    preview_hits: Option<&mut [Hit]>,
) -> bool {
    for (asked, found) in answered {
        for id in asked {
            if !found.contains_key(&id) && !portraits.urls.contains_key(&id) {
                portraits.remember(id, String::new());
            }
        }
        for (id, url) in found {
            if !url.is_empty() || !portraits.urls.contains_key(&id) {
                portraits.remember(id, url);
            }
        }
    }
    let mut changed = portraits.fill(hits);
    if let Some(preview) = preview_hits {
        changed |= portraits.fill(preview);
    }
    changed
}

/// Copies non-empty cached portrait URLs for artist hits from `src` into `dst` and fills
/// missing covers in `hits` from the merged cache, skipping unrelated artists and empty misses
/// so full results can retry them.
fn adopt_portraits(dst: &mut Portraits, src: &Portraits, hits: &mut [Hit]) {
    for hit in hits.iter() {
        if let Hit::Artist(artist) = hit
            && let Some(id) = &artist.id
            && let Some(url) = src.urls.get(id.as_str()).filter(|url| !url.is_empty())
            && dst.urls.get(id.as_str()) != Some(url)
        {
            dst.remember(id.as_str().to_owned(), url.clone());
        }
    }
    dst.fill(hits);
}

#[cfg(test)]
mod tests {
    use music::TrackId;

    use super::*;

    mod replay;
    mod timing;

    fn rank(library: &[Track], albums: &[Album], catalog: &[Track], asked: &str) -> Vec<Hit> {
        let catalog = Catalog {
            tracks: catalog.to_vec(),
            ..Catalog::default()
        };

        super::rank(&[library], &[albums], &[], &catalog, &HashMap::new(), asked)
    }

    fn track(name: &str, artists: &str, album: &str) -> Track {
        Track {
            id: Some(TrackId::from(format!("{name}:{artists}"))),
            name: name.to_owned(),
            playable: true,
            artists: artists.into(),
            artist_refs: artists
                .split(", ")
                .map(|name| ArtistRef {
                    name: name.to_owned(),
                    id: None,
                    channel: false,
                })
                .collect(),
            album: album.into(),
            album_id: Some(ItemId::provider(album)),
            ..Default::default()
        }
    }

    fn liked(name: &str, artists: &str, album: &str, popularity: u32) -> Track {
        Track {
            popularity,
            ..track(name, artists, album)
        }
    }

    fn rhapsody() -> Track {
        track("Bohemian Rhapsody", "Queen", "A Night at the Opera")
    }

    fn dora() -> Track {
        track("Дорога", "Дора", "Дорадура")
    }

    fn titles(hits: &[Hit]) -> Vec<&str> {
        hits.iter()
            .filter_map(|hit| match hit {
                Hit::Song(track) => Some(track.name.as_str()),
                _ => None,
            })
            .collect()
    }

    fn count(hits: &[Hit], kind: Kind) -> usize {
        hits.iter().filter(|hit| hit.kind() == kind).count()
    }

    fn playlist(id: &str) -> Hit {
        Hit::Playlist(PlaylistHit {
            id: ItemId::provider(id),
            name: "Daft Punk".to_owned(),
            owner: String::new(),
            cover: None,
        })
    }

    fn artist_hit(name: &str, id: Option<ItemId>) -> Hit {
        Hit::Artist(ArtistHit {
            name: name.to_owned(),
            id,
            cover: None,
            saved: 0,
        })
    }

    fn credited_song(name: &str, artist: &str, id: Option<&ItemId>) -> Hit {
        let mut song = track(name, artist, "Album");
        Arc::make_mut(&mut song.artist_refs)[0].id = id.cloned();
        Hit::Song(Box::new(song))
    }

    fn hit_keys(hits: &[Hit]) -> Vec<String> {
        hits.iter().map(Hit::key).collect()
    }

    #[test]
    fn quick_search_reaches_past_matching_playlists_for_music() {
        let playlists = ["a", "b", "c", "d", "e"];
        let songs = ["One", "Two", "Three", "Four", "Five", "Six", "Seven"];
        let mut hits = Vec::from(playlists.map(playlist));
        hits.extend(songs.map(|name| Hit::Song(Box::new(track(name, "Daft Punk", "Discovery")))));

        let picks = shortlist(&hits, 7, "", &[], |_| false);
        assert_eq!(picks.len(), 7);
        assert_eq!(titles(&picks), songs[..6]);
        assert!(same_hit(&picks[6], &hits[0]));

        hits.rotate_left(playlists.len());
        let picks = shortlist(&hits, 7, "", &[], |_| false);
        assert_eq!(picks.len(), 7);
        assert_eq!(titles(&picks), songs);
    }

    #[test]
    fn quick_search_exempts_saved_playlists_and_fills_spare_rows_in_order() {
        let hits = [
            playlist("a"),
            playlist("b"),
            playlist("c"),
            playlist("d"),
            Hit::Song(Box::new(rhapsody())),
        ];
        let saved = [ItemId::provider("c"), ItemId::provider("d")];
        let is_saved = |hit: &Hit| matches!(hit, Hit::Playlist(list) if saved.contains(&list.id));
        let keys = |picks: Vec<Hit>| picks.iter().map(Hit::key).collect::<Vec<_>>();
        assert_eq!(
            keys(shortlist(&hits, 4, "", &[], is_saved)),
            [4, 0, 2, 3].map(|i| hits[i].key())
        );
        assert_eq!(
            keys(shortlist(&hits, 4, "", &[], |_| false)),
            [4, 0, 1, 2].map(|i| hits[i].key())
        );
        assert_eq!(
            keys(shortlist(&hits[..4], 7, "", &[], |_| false)),
            [0, 1, 2, 3].map(|i| hits[i].key())
        );
    }

    #[test]
    fn quick_search_promotes_credited_playable_songs_and_album_for_exact_artist() {
        let dp = ItemId::provider("daft-punk");
        let other = ItemId::provider("other");
        let custom = |name, artists, edit: fn(&mut Track)| {
            let mut song = track(name, artists, "Album");
            Arc::make_mut(&mut song.artist_refs)[0].id = Some(dp.clone());
            edit(&mut song);
            Hit::Song(Box::new(song))
        };
        let album = AlbumHit {
            id: ItemId::provider("discovery"),
            name: "Discovery".to_owned(),
            artists: "Daft Punk".to_owned(),
            artist_refs: vec![ArtistRef {
                name: "Daft Punk".to_owned(),
                id: Some(dp.clone()),
                channel: false,
            }],
            cover: None,
            year: 2001,
        };
        let catalog = [Album {
            id: album.id.clone(),
            artist_refs: album.artist_refs.clone(),
            ..Album::default()
        }];
        let hits = [
            artist_hit("Daft Punk", Some(dp.clone())),
            credited_song("Daft Punk", "Pentatonix", Some(&other)),
            playlist("daft-mix"),
            custom("Unplayable", "Daft Punk", |t| t.playable = false),
            credited_song("Name Only", "Daft Punk", None),
            custom("Fan Upload", "Daft Punk", |t| {
                Arc::make_mut(&mut t.artist_refs)[0].channel = true;
            }),
            custom("Get Lucky", "Daft Punk, Pharrell", |t| {
                Arc::make_mut(&mut t.artist_refs)[1].id = Some(ItemId::provider("pharrell"));
            }),
            Hit::Album(album),
            credited_song("One More Time", "Daft Punk", Some(&dp)),
        ];

        // Without an album response the displayed credits can come from just one track.
        assert_eq!(
            hit_keys(&shortlist(&hits, 4, "daft punk", &[], |_| false)),
            [0, 6, 8, 1].map(|i| hits[i].key())
        );
        assert_eq!(
            hit_keys(&shortlist(&hits, 4, "daft punk", &catalog, |_| false)),
            [0, 6, 7, 8].map(|i| hits[i].key())
        );
    }

    #[test]
    fn quick_search_keeps_saved_library_hits_ahead_of_promoted_catalog_items() {
        let dp = ItemId::provider("daft-punk");
        let other = ItemId::provider("other");
        let hits = [
            artist_hit("Daft Punk", Some(dp.clone())),
            credited_song("Daft Punk", "Pentatonix", Some(&other)),
            playlist("saved-list"),
            credited_song("Music", "Stardust", Some(&other)),
            credited_song("One", "Daft Punk", Some(&dp)),
            credited_song("Two", "Daft Punk", Some(&dp)),
        ];

        let picks = shortlist(&hits, 4, "daft punk", &[], |hit| {
            same_hit(hit, &hits[1]) || same_hit(hit, &hits[2])
        });
        assert_eq!(hit_keys(&picks), [0, 1, 4, 2].map(|i| hits[i].key()));
    }

    #[test]
    fn quick_search_guards_ambiguous_artists_and_non_exact_top_hits() {
        let (e1, e2) = (ItemId::provider("echo-1"), ItemId::provider("echo-2"));
        let (dp, local_dp) = (ItemId::provider("daft-punk"), ItemId::local("daft-punk"));
        let other = ItemId::provider("other");
        let cover = credited_song("Daft Punk", "Pentatonix", Some(&other));
        let lucky = credited_song("Get Lucky", "Daft Punk", Some(&dp));
        let cases = [
            (
                "echo",
                vec![
                    artist_hit("Echo", Some(e1.clone())),
                    credited_song("Echo", "Other", Some(&other)),
                    artist_hit("Echo", Some(e2)),
                    credited_song("Song", "Echo", Some(&e1)),
                ],
            ),
            (
                "daft punk",
                vec![
                    artist_hit("Daft Punk", Some(local_dp.clone())),
                    cover.clone(),
                    artist_hit("Daft Punk", Some(dp.clone())),
                    credited_song("Local", "Daft Punk", Some(&local_dp)),
                ],
            ),
            (
                "daft",
                vec![
                    artist_hit("Daft Punk", Some(dp)),
                    cover.clone(),
                    lucky.clone(),
                ],
            ),
            (
                "daft punk",
                vec![artist_hit("Daft Punk", None), cover, lucky],
            ),
        ];
        for (asked, hits) in cases {
            assert_eq!(
                hit_keys(&shortlist(&hits, hits.len(), asked, &[], |_| false)),
                hit_keys(&hits)
            );
        }
    }

    #[test]
    fn whole_string_query_matches() {
        let hits = rank(&[rhapsody()], &[], &[], "bohemian rhapsody");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
    }

    #[test]
    fn accents_and_decomposed_unicode_match() {
        let library = [
            track("Halo", "Beyoncé", "I Am... Sasha Fierce"),
            track("Single Ladies", "Beyonce\u{0301}", "I Am... Sasha Fierce"),
            track("Hyperballad", "Björk", "Post"),
        ];
        for (query, expected) in [
            ("beyonce", &["Halo", "Single Ladies"][..]),
            ("Beyonce\u{0301}", &["Halo", "Single Ladies"]),
            ("bjork", &["Hyperballad"]),
        ] {
            assert_eq!(titles(&rank(&library, &[], &[], query)), expected);
        }
    }

    #[test]
    fn punctuation_spacing_apostrophes_and_dashes_match() {
        let library = [
            track("Back in Black", "AC/DC", "Back in Black"),
            track("Get Lucky", "Daft Punk", "Random Access Memories"),
            track("Don\u{2019}t Stop Me Now", "Queen", "Jazz"),
            track("99 Problems", "Jay\u{2013}Z", "The Black Album"),
            track("Red Afternoon", "Nobody", "Album"),
        ];
        // compact matching stays aligned to word starts, so "daft" never spans "Red Afternoon"
        for (query, expected) in [
            ("acdc", "Back in Black"),
            ("ac dc", "Back in Black"),
            ("ac/dc", "Back in Black"),
            ("daftpunk", "Get Lucky"),
            ("daft", "Get Lucky"),
            ("don't stop", "Don\u{2019}t Stop Me Now"),
            ("dont stop", "Don\u{2019}t Stop Me Now"),
            ("jay-z", "99 Problems"),
            ("jay z", "99 Problems"),
            ("jayz", "99 Problems"),
        ] {
            assert_eq!(titles(&rank(&library, &[], &[], query)), [expected]);
        }
    }

    #[test]
    fn meaningful_symbols_punctuation_only_native_scripts_and_exact_priority() {
        let library = [
            track("When Your Heart Stops Beating", "+44", "Album"),
            track("44 More", "Logic", "Bobby Tarantino II"),
            track("Me and Giuliani", "!!!", "Louden Up Now"),
            track("AC/DC", "Artist", "One"),
            track("ACDC", "Artist", "Two"),
            track("がっこう", "Artist", "Three"),
            track("かっこう", "Artist", "Four"),
            dora(),
            rhapsody(),
        ];
        for (query, expected) in [
            ("+44", &["When Your Heart Stops Beating"][..]),
            ("!!!", &["Me and Giuliani"]),
            ("ac/dc", &["AC/DC", "ACDC"]),
            ("acdc", &["ACDC", "AC/DC"]),
            ("ac / dc", &["AC/DC", "ACDC"]),
            ("дорога", &["Дорога"]),
            ("か\u{3099}っこう", &["がっこう"]),
        ] {
            assert_eq!(titles(&rank(&library, &[], &[], query)), expected);
        }
    }

    #[test]
    fn cyrillic_short_i_keeps_its_breve_in_both_unicode_forms() {
        let library = [track("Мои", "Artist", ""), track("Мой", "Artist", "")];
        for query in ["Мой", "Мои\u{306}"] {
            assert_eq!(titles(&rank(&library, &[], &[], query)), ["Мой"]);
        }
    }

    #[test]
    fn exact_artist_tie_breaker_handles_accents_and_punctuation() {
        let names = ["Beyoncé", "AC/DC", "+44", "!!!"];
        let catalog = Catalog {
            tracks: Vec::from(names.map(|name| track(name, "Cover Band", "Covers"))),
            artists: names
                .into_iter()
                .enumerate()
                .map(|(i, name)| SavedArtist {
                    id: ItemId::provider(format!("artist-{i}")),
                    name: name.into(),
                    cover: None,
                    added_at: None,
                })
                .collect(),
            ..Catalog::default()
        };
        for (query, expected) in [
            ("beyonce", "Beyoncé"),
            ("Beyonce\u{0301}", "Beyoncé"),
            ("acdc", "AC/DC"),
            ("ac dc", "AC/DC"),
            ("+44", "+44"),
            ("!!!", "!!!"),
        ] {
            let hits = super::rank(&[], &[], &[], &catalog, &HashMap::new(), query);
            assert!(matches!(hits.first(), Some(Hit::Artist(artist)) if artist.name == expected));
        }
    }

    #[test]
    fn title_and_artist_terms_match_in_any_order() {
        let hits = rank(&[rhapsody()], &[], &[], "queen bohemian");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
    }

    #[test]
    fn every_term_must_match() {
        let hits = rank(&[rhapsody()], &[], &[], "queen zeppelin");
        assert!(hits.is_empty());
    }

    #[test]
    fn unmatched_catalog_entries_survive() {
        let hits = rank(&[], &[], &[dora()], "dora");
        assert_eq!(titles(&hits), ["Дорога"]);
        assert_eq!(count(&hits, Kind::Artist), 1);
        assert_eq!(count(&hits, Kind::Album), 1);
    }

    #[test]
    fn guest_songs_stay_songs_without_cards_while_kept_ones_lend_theirs() {
        let mut upload = track("Soulhack", "Forss", "Soulhack");
        upload.id = Some(TrackId::outside(music::SOUNDCLOUD, "291"));
        upload.album_id = Some(ItemId::soundcloud("291"));
        Arc::make_mut(&mut upload.artist_refs)[0].id = Some(ItemId::soundcloud("183"));

        let hits = rank(&[], &[], std::slice::from_ref(&upload), "forss");
        assert_eq!(titles(&hits), ["Soulhack"]);
        assert_eq!(count(&hits, Kind::Artist), 0);
        assert_eq!(count(&hits, Kind::Album), 0);
        // the song keeps its credit, so the uploader still opens from the row
        let Hit::Song(song) = &hits[0] else {
            panic!("expected the upload as a song");
        };
        assert_eq!(song.artist_refs[0].id, Some(ItemId::soundcloud("183")));

        let catalog = Catalog {
            tracks: vec![upload.clone()],
            ..Catalog::default()
        };
        assert!(!catalog.confirms(&artist_hit("Forss", Some(ItemId::soundcloud("183")))));

        let hits = rank(std::slice::from_ref(&upload), &[], &[], "forss");
        assert_eq!(count(&hits, Kind::Artist), 1);
        assert_eq!(count(&hits, Kind::Album), 1);
    }

    #[test]
    fn youtube_beats_exact_popular_and_saved_soundcloud_hits_in_both_search_views() {
        let mut upload = liked("Remix", "Producer", "Mix", u32::MAX);
        upload.id = Some(TrackId::outside(music::SOUNDCLOUD, "42"));
        upload.album_id = Some(ItemId::soundcloud("mix"));
        let catalog = [upload.clone(), rhapsody(), dora()];
        for library in [&[][..], std::slice::from_ref(&upload)] {
            let hits = rank(library, &[], &catalog, "remix");
            assert_eq!(titles(&hits), ["Bohemian Rhapsody", "Дорога", "Remix"]);
            // Artist and album cards compete for dropdown slots alongside songs.
            let primary_count = hits
                .iter()
                .take_while(|hit| hit.priority() == SearchPriority::Primary)
                .count();
            let quick = shortlist(&hits, primary_count, "remix", &[], |hit| {
                !library.is_empty() && hit.priority() == SearchPriority::SoundCloud
            });
            assert_eq!(quick.len(), primary_count);
            assert!(
                quick
                    .iter()
                    .all(|hit| hit.priority() == SearchPriority::Primary)
            );
            assert_eq!(titles(&quick), ["Bohemian Rhapsody", "Дорога"]);
        }
    }

    #[test]
    fn a_soundcloud_hit_cannot_crowd_out_a_youtube_song_at_the_result_limit() {
        let mut upload = track("Exact", "Someone", "Upload");
        upload.id = Some(TrackId::outside(music::SOUNDCLOUD, "42"));
        let mut catalog = vec![upload];
        catalog.extend((0..LIMIT).map(|i| track(&format!("Song {i}"), "Group", "Record")));
        let hits = rank(&[], &[], &catalog, "exact");
        assert_eq!(count(&hits, Kind::Song), LIMIT);
        assert!(!titles(&hits).contains(&"Exact"));
    }

    #[test]
    fn playable_guest_is_available_when_youtube_only_has_an_unavailable_copy() {
        let mut unavailable = rhapsody();
        unavailable.playable = false;
        let mut upload = track("Live upload", "Queen", "Live");
        upload.id = Some(TrackId::outside(music::SOUNDCLOUD, "42"));
        let hits = rank(&[], &[], &[unavailable, upload], "bohemian rhapsody");
        assert_eq!(titles(&hits), ["Live upload", "Bohemian Rhapsody"]);
    }

    #[test]
    fn saved_track_is_listed_once() {
        let saved = rhapsody();
        let library = [saved.clone()];
        let hits = rank(&library, &[], &[saved], "queen");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
    }

    #[test]
    fn catalog_keeps_the_order_it_answered_with() {
        let catalog = [
            track("First", "Nobody", "One"),
            track("Second", "Nobody", "Two"),
            track("Third", "Nobody", "Three"),
        ];
        let hits = rank(&[], &[], &catalog, "lyric phrase");
        assert_eq!(titles(&hits), ["First", "Second", "Third"]);
    }

    #[test]
    fn exact_artist_breaks_a_catalog_tie_but_does_not_displace_a_saved_song() {
        let song = track("Daft Punk", "Pentatonix", "PTX");
        let catalog = Catalog {
            tracks: vec![song.clone()],
            artists: vec![SavedArtist {
                id: ItemId::provider("duo"),
                name: "Daft Punk".into(),
                cover: None,
                added_at: None,
            }],
            ..Catalog::default()
        };
        let search = |library: &[Track]| {
            super::rank(&[library], &[], &[], &catalog, &HashMap::new(), "daft punk")
        };
        let hits = search(&[]);
        assert!(matches!(hits.first(), Some(Hit::Artist(_))));
        assert_eq!(titles(&hits), ["Daft Punk"]);
        assert!(matches!(search(&[song]).first(), Some(Hit::Song(_))));
    }

    #[test]
    fn library_exact_title_outranks_the_catalog_top() {
        let hits = rank(&[rhapsody()], &[], &[dora()], "bohemian rhapsody");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody", "Дорога"]);
    }

    #[test]
    fn a_library_hit_holds_its_place_when_the_catalog_answers() {
        let library = [rhapsody()];
        assert_eq!(
            titles(&rank(&library, &[], &[], "bohe")),
            ["Bohemian Rhapsody"]
        );
        assert_eq!(
            titles(&rank(&library, &[], &[dora()], "bohe")),
            ["Bohemian Rhapsody", "Дорога"]
        );
    }

    #[test]
    fn a_weak_library_hit_still_beats_the_catalog_top() {
        let hits = rank(&[rhapsody()], &[], &[dora()], "hapsod");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody", "Дорога"]);
    }

    #[test]
    fn popularity_breaks_ties() {
        let library = [
            liked("Fever", "Bullet For My Valentine", "Fever", 10),
            liked("Fever", "Peggy Lee", "Black Coffee", 80),
        ];
        let hits = rank(&library, &[], &[], "fever");
        let Some(Hit::Song(first)) = hits.first() else {
            panic!("expected a song first");
        };
        assert_eq!(&*first.artists, "Peggy Lee");
    }

    #[test]
    fn library_songs_are_counted_for_artists() {
        let hits = rank(&[rhapsody()], &[], &[rhapsody()], "queen");
        let Some(Hit::Artist(artist)) = hits.iter().find(|hit| hit.kind() == Kind::Artist) else {
            panic!("expected an artist hit");
        };
        assert_eq!(artist.saved, 1);
    }

    #[test]
    fn artists_with_the_same_name_keep_separate_ids() {
        let mut first = track("One", "Echo", "First");
        Arc::make_mut(&mut first.artist_refs)[0].id = Some(ItemId::provider("artist-one"));
        let mut second = track("Two", "Echo", "Second");
        Arc::make_mut(&mut second.artist_refs)[0].id = Some(ItemId::provider("artist-two"));

        let hits = rank(&[], &[], &[first, second], "echo");
        let ids: Vec<_> = hits
            .iter()
            .filter_map(|hit| match hit {
                Hit::Artist(artist) => artist.id.as_ref().map(ItemId::as_str),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"artist-one"));
        assert!(ids.contains(&"artist-two"));
    }

    #[test]
    fn artist_pictures_come_from_portraits() {
        let mut portrait = track("One", "Echo", "First");
        Arc::make_mut(&mut portrait.artist_refs)[0].id = Some(ItemId::provider("artist-one"));
        portrait.cover = Some("https://album-cover".into());

        let portraits = HashMap::from([("artist-one".to_owned(), "https://portrait".to_owned())]);
        let hits = super::rank(
            &[&[portrait]],
            &[],
            &[],
            &Catalog::default(),
            &portraits,
            "echo",
        );

        let Some(Hit::Artist(artist)) = hits.iter().find(|hit| hit.kind() == Kind::Artist) else {
            panic!("expected an artist hit");
        };
        assert_eq!(artist.cover.as_deref(), Some("https://portrait"));
    }

    fn local_album(id: &str, name: &str, artists: &str) -> Album {
        Album {
            id: ItemId::local(id),
            name: name.to_owned(),
            artists: artists.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn local_matching_finds_a_song_of_its_kind() {
        let library = [rhapsody()];
        let hits = matching(&library, &[], &[], "rhapsody", Kind::Song, 1);
        assert_eq!(titles(&hits), vec!["Bohemian Rhapsody"]);
    }

    #[test]
    fn local_matching_finds_an_album_of_its_kind() {
        let albums = [local_album("album-a", "A Night at the Opera", "Queen")];
        let hits = matching(&[], &albums, &[], "night opera", Kind::Album, 1);
        assert_eq!(count(&hits, Kind::Album), 1);
        assert!(matches!(&hits[0], Hit::Album(album) if album.id.as_str() == "album-a"));
    }

    #[test]
    fn local_matching_finds_an_artist_of_its_kind() {
        let library = [rhapsody()];
        let hits = matching(&library, &[], &[], "queen", Kind::Artist, 1);
        assert!(matches!(&hits[0], Hit::Artist(artist) if artist.name == "Queen"));
    }

    #[test]
    fn local_matching_leaves_out_other_kinds() {
        let library = [rhapsody()];
        let hits = matching(&library, &[], &[], "queen", Kind::Album, 20);
        assert!(hits.iter().all(|hit| hit.kind() == Kind::Album));
    }

    #[test]
    fn local_matching_takes_at_most_the_asked_number() {
        let library = [
            track("Night Train", "Echo", "One"),
            track("Night Owl", "Echo", "Two"),
        ];
        let hits = matching(&library, &[], &[], "night", Kind::Song, 1);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn local_matching_is_empty_when_nothing_fits() {
        let library = [rhapsody()];
        let albums = [local_album("album-a", "A Night at the Opera", "Queen")];
        assert!(matching(&library, &albums, &[], "zzzz", Kind::Song, 20).is_empty());
        assert!(matching(&library, &albums, &[], "zzzz", Kind::Album, 20).is_empty());
        assert!(matching(&library, &albums, &[], "zzzz", Kind::Artist, 20).is_empty());
    }

    #[test]
    fn changed_query_resets_catalog_and_served_across_a_b_a() {
        let mut current = "queen".to_owned();
        let mut served = Some("queen".to_owned());
        let mut catalog = Arc::new(Catalog {
            tracks: vec![rhapsody()],
            albums: vec![local_album("a", "A Night at the Opera", "Queen")],
            ..Catalog::default()
        });
        let mut hits = vec![Hit::Song(Box::new(rhapsody()))];

        let same = Search::begin_query(
            &mut current,
            &mut served,
            &mut catalog,
            &mut hits,
            false,
            "  queen  ",
        );
        assert!(same.is_none());
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
        let next = Search::begin_query(
            &mut current,
            &mut served,
            &mut catalog,
            &mut hits,
            false,
            "дора",
        );
        assert_eq!(next.as_deref(), Some("дора"));
        assert!(served.is_none() && catalog.is_empty() && hits.is_empty());
        let local = super::rank(&[&[dora()]], &[], &[], &catalog, &HashMap::new(), &current);
        assert_eq!(titles(&local), ["Дорога"]);
        hits = local;

        // rapid A -> B -> A resets served, and an unfinished A stays retryable
        let back = Search::begin_query(
            &mut current,
            &mut served,
            &mut catalog,
            &mut hits,
            true,
            "queen",
        );
        assert_eq!(back.as_deref(), Some("queen"));
        assert!(served.is_none() && hits.is_empty());
        hits = vec![Hit::Song(Box::new(rhapsody()))];
        let retry = Search::begin_query(
            &mut current,
            &mut served,
            &mut catalog,
            &mut hits,
            false,
            "queen",
        );
        assert_eq!(retry.as_deref(), Some("queen"));
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);
    }

    #[test]
    fn provider_failure_never_hides_local_or_late_outside_matches() {
        let mut sections = [Section {
            outside: Outside {
                kind: "guest",
                name: "Guest",
            },
            answer: Answer::Waiting,
        }];
        assert!(!has_matches(&[], &sections));
        assert!(has_matches(&[Hit::Song(Box::new(rhapsody()))], &sections));
        sections[0].answer = Answer::Found(Vec::new());
        assert!(!has_matches(&[], &sections));
        sections[0].answer = Answer::Found(vec![rhapsody()]);
        assert!(has_matches(&[], &sections));
    }

    #[test]
    fn same_query_adoption_prefers_strictly_newer_revision() {
        let all_ok = || Found {
            tracks: Ok(Vec::new()),
            albums: Ok(Vec::new()),
            playlists: Ok(Vec::new()),
            artists: Ok(Vec::new()),
        };

        // An older quick request that finishes late must not overwrite a newer full-page
        // answer (partial or complete) that started after it.
        let older_quick_start = next_answer_revision();
        let page_start = next_answer_revision();
        let mut page_query = "queen".to_owned();
        let mut page_served = None;
        let mut page_rev = None;
        let mut catalog = Arc::<Catalog>::default();
        let mut hits = Vec::new();
        record_answer(
            "queen",
            page_start,
            &Found {
                tracks: Ok(Vec::new()),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
            &mut page_served,
            &mut page_rev,
        );
        assert!(page_served.is_none());

        let mut quick_served = None;
        let mut quick_rev = None;
        record_answer(
            "queen",
            older_quick_start,
            &all_ok(),
            &mut quick_served,
            &mut quick_rev,
        );
        assert_eq!(quick_served.as_deref(), Some("queen"));
        assert!(can_adopt_answer(None, quick_rev));
        assert!(!can_adopt_answer(quick_rev, quick_rev));
        assert!(!can_adopt_answer(None, None));
        assert!(page_rev > quick_rev);
        assert!(!can_adopt_answer(page_rev, quick_rev));

        // Retrying the same unfinished query stays allowed and a complete failure preserves the
        // partial answer's revision.
        assert_eq!(
            Search::begin_query(
                &mut page_query,
                &mut page_served,
                &mut catalog,
                &mut hits,
                false,
                "queen",
            )
            .as_deref(),
            Some("queen")
        );
        let preserved = page_rev;
        let failed_retry_start = next_answer_revision();
        record_answer(
            "queen",
            failed_retry_start,
            &Found::failed(anyhow::anyhow!("offline")),
            &mut page_served,
            &mut page_rev,
        );
        assert!(page_served.is_none());
        assert_eq!(page_rev, preserved);
        assert!(!can_adopt_answer(page_rev, quick_rev));

        // A full page answer also blocks a late older quick answer.
        let full_page_start = next_answer_revision();
        let mut full_served = None;
        let mut full_rev = None;
        record_answer(
            "queen",
            full_page_start,
            &all_ok(),
            &mut full_served,
            &mut full_rev,
        );
        assert_eq!(full_served.as_deref(), Some("queen"));
        assert!(!can_adopt_answer(full_rev, quick_rev));

        // A strictly newer completed quick request started later can still be adopted.
        let newer_quick_start = next_answer_revision();
        record_answer(
            "queen",
            newer_quick_start,
            &all_ok(),
            &mut quick_served,
            &mut quick_rev,
        );
        assert!(quick_rev > page_rev);
        assert!(can_adopt_answer(page_rev, quick_rev));
        assert!(can_adopt_answer(full_rev, quick_rev));
    }

    #[test]
    fn outside_retry_resets_only_failed_sections() {
        let outside = |kind, name| Outside { kind, name };
        let mut sections = vec![
            Section {
                outside: outside("found", "Found"),
                answer: Answer::Found(vec![rhapsody()]),
            },
            Section {
                outside: outside("waiting", "Waiting"),
                answer: Answer::Waiting,
            },
            Section {
                outside: outside("failed", "Failed"),
                answer: Answer::Failed,
            },
        ];

        assert!(!retry_outside_section(
            &mut sections,
            outside("found", "Found")
        ));
        assert!(!retry_outside_section(
            &mut sections,
            outside("waiting", "Waiting")
        ));
        assert!(!retry_outside_section(
            &mut sections,
            outside("missing", "Missing")
        ));
        assert!(retry_outside_section(
            &mut sections,
            outside("failed", "Failed")
        ));
        assert!(!retry_outside_section(
            &mut sections,
            outside("failed", "Failed")
        ));
        assert!(matches!(&sections[0].answer, Answer::Found(tracks) if tracks.len() == 1));
        assert!(matches!(&sections[1].answer, Answer::Waiting));
        assert!(matches!(&sections[2].answer, Answer::Waiting));
    }

    #[test]
    fn outside_search_requires_online_client_even_after_authorization() {
        assert!(outside_online(false, false, true));
        assert!(!outside_online(true, false, true));
        assert!(!outside_online(false, false, false));
        assert!(!outside_online(false, true, true));
    }

    #[test]
    fn outside_setting_action_re_requests_when_offline_mode_turns_off() {
        // Offline Mode turning on clears sections, and turning it off re-requests when opted in.
        let (allowed, action) = outside_setting_action(true, true, true);
        assert_eq!((allowed, action), (false, OutsideAction::Clear));
        let (allowed, action) = outside_setting_action(allowed, true, false);
        assert_eq!((allowed, action), (true, OutsideAction::Ask));
        // Unrelated setting changes avoid duplicate outside requests.
        assert_eq!(
            outside_setting_action(allowed, true, false),
            (true, OutsideAction::Keep)
        );
        // Privacy is respected when Offline Mode turns off while outside search is disabled.
        assert_eq!(
            outside_setting_action(false, false, false),
            (false, OutsideAction::Clear)
        );
        // Opting in while still in Offline Mode waits until Offline Mode turns off.
        assert_eq!(
            outside_setting_action(false, true, true),
            (false, OutsideAction::Clear)
        );
        // Turning outside search off while online clears immediately.
        assert_eq!(
            outside_setting_action(true, false, false),
            (false, OutsideAction::Clear)
        );
    }
    #[test]
    fn following_an_album_preview_keeps_the_pages_own_songs_until_tracks_answer() {
        let retained = Catalog {
            tracks: vec![
                rhapsody(),
                track("Killer Queen", "Queen", "Sheer Heart Attack"),
            ],
            ..Catalog::default()
        };
        let quick = Catalog {
            tracks: vec![dora()],
            ..Catalog::default()
        };
        let mut stream = Arc::new(PreviewParts::default());
        Arc::make_mut(&mut stream).apply_part(SearchPart::Albums(vec![local_album(
            "a", "Queen II", "Queen",
        )]));
        let following = stream.clone();
        let preview = following.over(&retained);
        let hits = super::rank(&[], &[], &[], &preview, &HashMap::new(), "queen");
        assert_eq!(titles(&hits), ["Bohemian Rhapsody", "Killer Queen"]);
        assert!(
            hits.iter()
                .any(|hit| matches!(hit, Hit::Album(album) if album.name == "Queen II"))
        );
        assert_eq!(stream.over(&quick).tracks[0].name, dora().name);

        Arc::make_mut(&mut stream).apply_part(SearchPart::Tracks(Vec::new()));
        assert!(!Arc::ptr_eq(&following, &stream));
        let updated = stream.over(&retained);
        assert!(updated.tracks.is_empty());
        assert_eq!(updated.albums.len(), 1);
        assert_eq!(following.over(&retained).tracks.len(), 2);
    }

    #[test]
    fn changed_query_isolates_previews_and_failed_categories() {
        let mut current = "queen".to_owned();
        let mut served = Some("queen".to_owned());
        let mut catalog = Arc::new(Catalog {
            tracks: vec![rhapsody()],
            albums: vec![local_album("a", "A Night at the Opera", "Queen")],
            ..Catalog::default()
        });
        let mut hits = Vec::new();

        Search::begin_query(
            &mut current,
            &mut served,
            &mut catalog,
            &mut hits,
            false,
            "дора",
        );
        let mut parts = PreviewParts::default();
        parts.apply_part(SearchPart::Tracks(vec![dora()]));
        let pending = parts.over(&catalog);
        let preview = super::rank(&[], &[], &[], &pending, &HashMap::new(), &current);
        assert!(pending.albums.is_empty());
        assert_eq!(titles(&preview), ["Дорога"]);

        let trouble = Arc::make_mut(&mut catalog).merge(Found {
            tracks: Ok(vec![dora()]),
            ..Found::failed(anyhow::anyhow!("failed"))
        });
        assert_eq!((trouble.len(), catalog.tracks.len()), (3, 1));
        assert!(catalog.albums.is_empty());

        Search::begin_query(
            &mut current,
            &mut served,
            &mut catalog,
            &mut hits,
            false,
            "radiohead",
        );
        let failed = Arc::make_mut(&mut catalog).merge(Found::failed(anyhow::anyhow!("offline")));
        assert!(!failed.is_empty() && catalog.is_empty());
    }

    #[test]
    fn retrying_same_query_preserves_and_salvages_current_query_catalog() {
        let mut current = "дора".to_owned();
        let mut served = None;
        let mut catalog = Arc::<Catalog>::default();
        let mut hits = vec![Hit::Song(Box::new(rhapsody()))];
        let mut preview = Some(Ranked {
            hits: vec![Hit::Song(Box::new(dora()))],
            library_keys: HashSet::new(),
        });
        let linked = artist_hit("Дора", Some(ItemId::provider("dora")));

        let empty = HashSet::new();
        let trouble = Search::accept_catalog(
            Arc::make_mut(&mut catalog),
            &mut hits,
            &empty,
            &mut preview,
            Some(&linked),
            |_| false,
            Found {
                tracks: Ok(vec![dora()]),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        assert_eq!(trouble.len(), 3);
        let retained = preview
            .as_ref()
            .expect("confirmed preview track should stay selectable until final rank");
        assert!(
            retained
                .hits
                .first()
                .is_some_and(|hit| same_hit(hit, &linked))
        );
        assert_eq!(titles(&retained.hits), ["Дорога"]);
        assert_eq!(titles(&hits), ["Bohemian Rhapsody"]);

        let retry = Search::begin_query(
            &mut current,
            &mut served,
            &mut catalog,
            &mut hits,
            false,
            "дора",
        );
        assert_eq!(retry.as_deref(), Some("дора"));

        let mut parts = PreviewParts::default();
        parts.apply_part(SearchPart::Albums(vec![local_album(
            "a",
            "Дорадура",
            "Дора",
        )]));
        let pending = parts.over(&catalog);
        assert_eq!((pending.tracks.len(), pending.albums.len()), (1, 1));

        hits.push(Hit::Song(Box::new(dora())));
        preview = Some(Ranked {
            hits: vec![Hit::Song(Box::new(dora()))],
            library_keys: HashSet::new(),
        });
        let trouble = Search::accept_catalog(
            Arc::make_mut(&mut catalog),
            &mut hits,
            &empty,
            &mut preview,
            Some(&linked),
            |_| false,
            Found {
                albums: Ok(vec![local_album("a", "Дорадура", "Дора")]),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        assert_eq!((trouble.len(), catalog.albums.len()), (3, 1));
        assert_eq!(catalog.tracks[0].name, "Дорога");
        let retained = preview
            .as_ref()
            .expect("salvaged catalog track should stay selectable until final rank");
        assert!(
            retained
                .hits
                .first()
                .is_some_and(|hit| same_hit(hit, &linked))
        );
        assert_eq!(titles(&retained.hits), ["Дорога"]);
        assert_eq!(titles(&hits), ["Bohemian Rhapsody", "Дорога"]);

        // Retrying a populated category keeps library hits (including saved streaming songs both
        // shared with the catalog and absent from it), local rows and the linked pin,
        // while dropping superseded provider-only hits.
        let shared_song = track("Дорадура", "Дора", "Дорадура");
        let saved_only = track("Дора Saved", "Дора", "Saved");
        let mut local_song = track("Local Dora", "Дора", "Local");
        local_song.id = Some(TrackId::Local(std::path::PathBuf::from("/music/dora.flac")));
        Arc::make_mut(&mut catalog).tracks.push(shared_song.clone());
        let Ranked {
            mut hits,
            library_keys,
        } = RankJob {
            tracks: vec![Arc::new(vec![
                shared_song.clone(),
                saved_only.clone(),
                local_song.clone(),
            ])],
            favorite_tracks: None,
            visible_songs: Vec::new(),
            albums: Vec::new(),
            playlists: Vec::new(),
            catalog: catalog.clone(),
            asked: "дора".to_owned(),
        }
        .run(None)
        .expect("uncancelled job should finish");
        assert!(titles(&hits).contains(&"Дорога"));

        preview = Some(Ranked {
            hits: vec![Hit::Song(Box::new(dora()))],
            library_keys: library_keys.clone(),
        });
        let trouble = Search::accept_catalog(
            Arc::make_mut(&mut catalog),
            &mut hits,
            &library_keys,
            &mut preview,
            Some(&linked),
            |_| false,
            Found {
                tracks: Ok(Vec::new()),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        assert_eq!(trouble.len(), 3);
        assert!(catalog.tracks.is_empty());
        assert_eq!(catalog.albums.len(), 1);
        assert!(preview.is_none());
        assert!(hits.first().is_some_and(|hit| same_hit(hit, &linked)));
        let remaining_songs = titles(&hits);
        assert!(remaining_songs.contains(&shared_song.name.as_str()));
        assert!(remaining_songs.contains(&saved_only.name.as_str()));
        assert!(remaining_songs.contains(&local_song.name.as_str()));
        assert!(!remaining_songs.contains(&"Дорога"));
    }

    #[test]
    fn mixed_partial_retry_preserves_salvaged_categories_and_withdraws_replaced_rows() {
        let artist = SavedArtist {
            id: ItemId::provider("dora"),
            name: "Дора".into(),
            ..Default::default()
        };
        let mut catalog = Catalog {
            artists: vec![artist.clone()],
            tracks: vec![dora()],
            albums: vec![Album {
                id: ItemId::provider("studio"),
                name: "Дора Studio".into(),
                ..Default::default()
            }],
            ..Catalog::default()
        };
        let mut hits = super::rank(&[], &[], &[], &catalog, &HashMap::new(), "дора");
        assert_eq!(titles(&hits), ["Дорога"]);
        assert_eq!(count(&hits, Kind::Album), 2);

        // The album response drops the studio album. Tracks failed, so the song and
        // the album and artist credited on that song still belong to the answer.
        Search::accept_catalog(
            &mut catalog,
            &mut hits,
            &HashSet::new(),
            &mut None,
            None,
            |_| false,
            Found {
                albums: Ok(Vec::new()),
                artists: Ok(vec![artist]),
                ..Found::failed(anyhow::anyhow!("offline"))
            },
        );
        assert_eq!(titles(&hits), ["Дорога"]);
        assert_eq!(count(&hits, Kind::Album), 1);
        assert!(
            hits.iter()
                .any(|hit| matches!(hit, Hit::Album(album) if album.name == "Дорадура"))
        );
        assert_eq!(count(&hits, Kind::Artist), 1);
    }
    #[test]
    fn hidden_local_tracks_drop_from_hits_and_catalog() {
        let deleted_id = TrackId::Local(std::path::PathBuf::from("/music/deleted.flac"));
        let kept_id = TrackId::Local(std::path::PathBuf::from("/music/kept.flac"));
        let mut deleted = track("Deleted", "Artist", "Album");
        deleted.id = Some(deleted_id.clone());
        let mut kept = track("Kept", "Artist", "Album");
        kept.id = Some(kept_id);

        let mut hits = vec![
            Hit::Song(Box::new(deleted.clone())),
            Hit::Song(Box::new(kept.clone())),
            Hit::Song(Box::new(rhapsody())),
        ];
        let mut catalog = Catalog {
            tracks: vec![deleted, kept, rhapsody()],
            ..Catalog::default()
        };

        drop_hidden_songs(&mut hits, |id| id == &deleted_id);
        catalog.drop_hidden_tracks(|id| id == &deleted_id);

        assert_eq!(titles(&hits), ["Kept", "Bohemian Rhapsody"]);
        assert_eq!(
            catalog
                .tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["Kept", "Bohemian Rhapsody"]
        );
    }

    #[test]
    fn repeated_song_fields_keep_the_same_scores_as_full_matching() {
        let tracks = [
            track("Halo", "Beyoncé", "Live"),
            track("Live", "Beyoncé", "Live"),
            track("Intro", "AC/DC", "Live"),
            track("Outro", "AC/DC", "Back in Black"),
        ];
        for asked in ["live", "beyonce", "acdc", "black", "a", "missing"] {
            let query = Query::new(asked);
            let mut folded = Folded::default();
            let hits = songs(&[&tracks], &|_| false, &[], &query, &mut folded, None).unwrap();
            for track in &tracks {
                let fields = [
                    (TITLE, track.name.as_str()),
                    (ARTIST, &*track.artists),
                    (ALBUM, &*track.album),
                ];
                let expected = favored(fit(&fields, &query, &mut folded), None);
                let actual = hits
                    .iter()
                    .find(|row| hit_name(&row.hit) == track.name)
                    .map(|row| row.score);
                assert_eq!(actual, expected, "{asked} on {}", track.name);
            }
        }
    }

    #[test]
    fn same_recording_is_conservative_across_versions_isrc_credits_and_duration() {
        let make = |name: &str, album: &str, secs: u64, isrc: Option<&str>| {
            let mut row = track(name, "Queen", album);
            Arc::make_mut(&mut row.artist_refs)[0].id = Some(ItemId::provider("queen"));
            row.duration = Duration::from_secs(secs);
            if let Some(code) = isrc {
                row.meta.edit(|meta| meta.isrc = Some(code.to_owned()));
            }
            row
        };
        let edit = |base: &Track, f: fn(&mut Track)| {
            let mut row = base.clone();
            f(&mut row);
            row
        };

        let studio = make("Hero", "Opera", 200, None);
        let hits = make("  hero ", "Hits", 202, None);
        let isrc = make("Hero", "A", 200, Some("USRC1"));
        assert!(same_recording(&studio, &hits));
        assert!(same_recording(
            &make("Hero (Live)", "Live at Wembley", 210, Some("USRC1")),
            &make("hero (live)", "Live Anthology", 0, Some(" usrc1 ")),
        ));

        for (left, right) in [
            (make("   ", "A", 200, None), make("   ", "B", 200, None)),
            (
                studio.clone(),
                make("Hero (Radio Edit)", "Single", 200, None),
            ),
            (studio.clone(), make("Hero", "Live at Wembley", 200, None)),
            (
                studio.clone(),
                make("Hero", "Opera 2011 Remaster", 200, None),
            ),
            (
                studio.clone(),
                make("Hero", "Opera - Radio Remix", 200, None),
            ),
            (studio.clone(), edit(&hits, |t| t.explicit = true)),
            (
                isrc.clone(),
                make("Hero", "Live at Wembley", 200, Some("USRC1")),
            ),
            (isrc, make("Hero", "B", 200, Some("USRC2"))),
            (
                make("Hero (Live)", "Wembley", 210, None),
                make("Hero (Live)", "Montreal", 211, None),
            ),
            (
                studio.clone(),
                edit(&hits, |t| {
                    Arc::make_mut(&mut t.artist_refs)[0].channel = true
                }),
            ),
            (
                studio.clone(),
                edit(&hits, |t| Arc::make_mut(&mut t.artist_refs)[0].id = None),
            ),
            (studio, make("Hero", "Hits", 203, None)),
            (make("Hero", "A", 0, None), make("Hero", "B", 0, None)),
        ] {
            assert!(!same_recording(&left, &right));
        }
    }

    #[test]
    fn quick_results_keep_cached_portraits_and_accept_late_artwork_in_place() {
        fn cover(hit: &Hit) -> Option<&str> {
            let Hit::Artist(artist) = hit else {
                panic!("expected artist")
            };
            artist.cover.as_deref()
        }

        let mut quick = Portraits::default();
        quick.remember("queen".into(), "quick".into());
        quick.remember("muse".into(), String::new());
        quick.remember("blur".into(), String::new());
        let mut page = Portraits::default();
        page.remember("muse".into(), "cached".into());
        let artist = |name: &str| artist_hit(name, Some(ItemId::provider(name)));
        let mut hits = [artist("queen"), artist("muse"), artist("blur")];
        let mut preview = [artist("blur")];
        let keys = hit_keys(&hits);

        adopt_portraits(&mut page, &quick, &mut hits);
        assert_eq!(
            hits.each_ref().map(cover),
            [Some("quick"), Some("cached"), None]
        );
        assert!(!page.urls.contains_key("blur"));

        let found = HashMap::from([
            ("blur".into(), "late".into()),
            ("queen".into(), "other".into()),
        ]);
        let answers = vec![(vec!["blur".into(), "queen".into()], found)];
        assert!(apply_portraits(
            &mut page,
            answers,
            &mut hits,
            Some(&mut preview)
        ));
        assert_eq!(
            hits.each_ref().map(cover),
            [Some("quick"), Some("cached"), Some("late")]
        );
        assert_eq!(cover(&preview[0]), Some("late"));
        assert_eq!(hit_keys(&hits), keys);
    }

    #[test]
    fn rank_job_matches_sync_rank_and_deduplicates_catalog_tracks() {
        let saved = rhapsody();
        let other = track("Another One Bites the Dust", "Queen", "The Game");
        let library = vec![saved.clone()];
        let albums = vec![local_album("opera", "A Night at the Opera", "Queen")];
        let catalog = Catalog {
            tracks: vec![saved, other],
            ..Catalog::default()
        };
        let portraits = HashMap::new();

        let job = RankJob {
            tracks: vec![Arc::new(library.clone())],
            favorite_tracks: None,
            visible_songs: Vec::new(),
            albums: vec![Arc::new(albums.clone())],
            playlists: Vec::new(),
            catalog: Arc::new(catalog.clone()),
            asked: "queen".to_owned(),
        };
        let expected = super::rank(&[&library], &[&albums], &[], &catalog, &portraits, "queen");
        let actual = job.run(None).expect("uncancelled job should finish");
        assert_eq!(hit_keys(&actual.hits), hit_keys(&expected));
        assert_eq!(
            titles(&actual.hits),
            ["Bohemian Rhapsody", "Another One Bites the Dust"]
        );
        assert!(
            actual
                .library_keys
                .contains(&Hit::Song(Box::new(rhapsody())).key())
        );
        assert!(
            !actual
                .library_keys
                .contains(&Hit::Song(Box::new(catalog.tracks[1].clone())).key())
        );
    }

    #[test]
    fn rank_job_marks_catalog_favorite_tracks_for_retry_without_changing_ranking() {
        let favorite = track("Дорадура", "Дора", "Дорадура");

        let mut catalog = Catalog {
            tracks: vec![favorite.clone(), dora()],
            ..Catalog::default()
        };
        let mut job = RankJob {
            tracks: Vec::new(),
            favorite_tracks: None,
            visible_songs: Vec::new(),
            albums: Vec::new(),
            playlists: Vec::new(),
            catalog: Arc::new(catalog.clone()),
            asked: "дора".to_owned(),
        };
        let baseline = job.run(None).unwrap();
        let preview_only = track("Preview", "Дора", "Other");
        let preview_key = Hit::Song(Box::new(preview_only.clone())).key();
        job.visible_songs
            .push((preview_only.id.clone().unwrap(), preview_key.clone()));
        job.favorite_tracks = Some(Arc::new(vec![favorite.clone(), preview_only]));
        let mut ranked = job.run(None).unwrap();
        assert!(ranked.library_keys.contains(&preview_key));
        assert_eq!(hit_keys(&ranked.hits), hit_keys(&baseline.hits));
        assert_eq!(titles(&ranked.hits).len(), 2);
        let mut preview = None;
        Search::accept_catalog(
            &mut catalog,
            &mut ranked.hits,
            &ranked.library_keys,
            &mut preview,
            None,
            |_| false,
            Found {
                tracks: Ok(Vec::new()),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        assert_eq!(titles(&ranked.hits), [favorite.name.as_str()]);
    }

    #[test]
    fn rank_job_stops_when_cancelled() {
        let stop = AtomicBool::new(true);
        let job = RankJob {
            tracks: vec![Arc::new(vec![rhapsody()])],
            favorite_tracks: None,
            visible_songs: Vec::new(),
            albums: Vec::new(),
            playlists: Vec::new(),
            catalog: Arc::new(Catalog {
                tracks: vec![dora()],
                ..Catalog::default()
            }),
            asked: "queen".to_owned(),
        };
        assert!(job.run(Some(&stop)).is_none());

        let library_only = RankJob {
            catalog: Arc::default(),
            ..job
        };
        assert!(library_only.run(Some(&stop)).is_none());
    }

    #[test]
    fn accept_catalog_retains_confirmed_preview_and_drops_superseded_or_hidden_rows() {
        let kept = track("Kept", "Artist", "Album");
        let superseded = track("Superseded", "Artist", "Album");
        let library_song = track("Saved", "Artist", "Album");
        let deleted_id = TrackId::Local(std::path::PathBuf::from("/music/deleted.flac"));
        let mut deleted = track("Deleted", "Artist", "Album");
        deleted.id = Some(deleted_id.clone());
        let linked = artist_hit("Artist", Some(ItemId::provider("artist")));

        let library_hit = Hit::Song(Box::new(library_song));
        let library_keys = HashSet::from([library_hit.key()]);
        let mut catalog = Catalog::default();
        let mut hits = vec![
            linked.clone(),
            library_hit.clone(),
            Hit::Song(Box::new(deleted.clone())),
        ];
        let mut preview = Some(Ranked {
            hits: vec![
                linked.clone(),
                library_hit.clone(),
                Hit::Song(Box::new(kept.clone())),
                Hit::Song(Box::new(superseded.clone())),
                Hit::Song(Box::new(deleted.clone())),
            ],
            library_keys: library_keys.clone(),
        });

        Search::accept_catalog(
            &mut catalog,
            &mut hits,
            &library_keys,
            &mut preview,
            Some(&linked),
            |id| id == &deleted_id,
            Found {
                tracks: Ok(vec![kept.clone(), deleted]),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        let retained = preview
            .as_ref()
            .expect("confirmed preview track should stay selectable until final rank");
        assert!(
            retained
                .hits
                .first()
                .is_some_and(|hit| same_hit(hit, &linked))
        );
        assert_eq!(titles(&retained.hits), ["Saved", "Kept"]);
        assert_eq!(titles(&hits), ["Saved"]);
        assert_eq!(
            catalog
                .tracks
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["Kept"]
        );

        // Stale or empty previews without confirmed catalog rows clear to None so library hits stand.
        preview = Some(Ranked {
            hits: vec![library_hit, Hit::Song(Box::new(superseded))],
            library_keys: library_keys.clone(),
        });
        Search::accept_catalog(
            &mut catalog,
            &mut hits,
            &library_keys,
            &mut preview,
            Some(&linked),
            |_| false,
            Found {
                tracks: Ok(Vec::new()),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        assert!(preview.is_none());

        preview = Some(Ranked::default());
        Search::accept_catalog(
            &mut catalog,
            &mut hits,
            &library_keys,
            &mut preview,
            Some(&linked),
            |_| false,
            Found {
                tracks: Ok(vec![kept]),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        assert!(preview.is_none());
    }

    #[test]
    fn deleted_only_local_scan_with_failed_playlists_reports_error_for_retry() {
        let deleted_id = TrackId::Local(std::path::PathBuf::from("/music/deleted.flac"));
        let mut deleted = track("Deleted", "Artist", "Album");
        deleted.id = Some(deleted_id.clone());

        let mut catalog = Catalog::default();
        let mut hits = vec![Hit::Song(Box::new(deleted.clone()))];
        let mut preview = Some(Ranked {
            hits: vec![Hit::Song(Box::new(deleted.clone()))],
            library_keys: HashSet::new(),
        });
        let trouble = Search::accept_catalog(
            &mut catalog,
            &mut hits,
            &HashSet::new(),
            &mut preview,
            None,
            |id| id == &deleted_id,
            Found {
                tracks: Ok(vec![deleted]),
                albums: Ok(Vec::new()),
                artists: Ok(Vec::new()),
                playlists: Err(anyhow::anyhow!("playlists failed")),
            },
        );
        let error = catalog_error(trouble);

        assert!(catalog.is_empty());
        assert!(hits.is_empty());
        assert!(preview.is_none());
        assert_eq!(error.as_deref(), Some("playlists failed"));
    }

    #[test]
    fn stored_category_error_surfaces_retry_after_last_match_is_deleted() {
        let kept_id = TrackId::Local(std::path::PathBuf::from("/music/only.flac"));
        let mut only = track("Only", "Artist", "Album");
        only.id = Some(kept_id.clone());

        let mut catalog = Catalog::default();
        let mut hits = vec![Hit::Song(Box::new(only.clone()))];
        let mut preview = None;
        let trouble = Search::accept_catalog(
            &mut catalog,
            &mut hits,
            &HashSet::new(),
            &mut preview,
            None,
            |_| false,
            Found {
                tracks: Ok(vec![only]),
                albums: Ok(Vec::new()),
                artists: Ok(Vec::new()),
                playlists: Err(anyhow::anyhow!("playlists failed")),
            },
        );
        let error = catalog_error(trouble);
        assert!(!catalog.is_empty());
        assert_eq!(error.as_deref(), Some("playlists failed"));
        assert_eq!(visible_error(error.as_deref(), false, &hits, &[]), None);

        drop_hidden_songs(&mut hits, |id| id == &kept_id);
        catalog.drop_hidden_tracks(|id| id == &kept_id);
        assert!(hits.is_empty() && catalog.is_empty());
        assert_eq!(visible_error(error.as_deref(), true, &hits, &[]), None);
        assert_eq!(
            visible_error(error.as_deref(), false, &hits, &[]),
            Some("playlists failed")
        );

        let outside = [Section {
            outside: Outside {
                kind: "guest",
                name: "Guest",
            },
            answer: Answer::Found(vec![rhapsody()]),
        }];
        assert_eq!(
            visible_error(error.as_deref(), false, &hits, &outside),
            None
        );
    }

    #[test]
    fn accept_catalog_uses_the_newest_library_snapshot_in_either_completion_order() {
        let superseded = track("Superseded", "Artist", "Album");
        let confirmed = track("Confirmed", "Artist", "Album");
        let saved = track("Saved", "Artist", "Album");
        let superseded_hit = Hit::Song(Box::new(superseded.clone()));
        let confirmed_hit = Hit::Song(Box::new(confirmed.clone()));
        let saved_hit = Hit::Song(Box::new(saved));
        let stale_base_keys = HashSet::from([superseded_hit.key(), saved_hit.key()]);
        let fresh_preview_keys = HashSet::from([saved_hit.key()]);

        // Either worker can finish first after the listener unsaves a song.
        for (generation, preview_keys, base_keys) in [
            (2, &fresh_preview_keys, &stale_base_keys),
            (1, &stale_base_keys, &fresh_preview_keys),
        ] {
            let mut catalog = Catalog {
                tracks: vec![superseded.clone()],
                ..Catalog::default()
            };
            let mut hits = vec![superseded_hit.clone(), saved_hit.clone()];
            let mut preview = Some(Ranked {
                hits: vec![
                    superseded_hit.clone(),
                    saved_hit.clone(),
                    confirmed_hit.clone(),
                ],
                library_keys: preview_keys.clone(),
            });
            preview
                .as_mut()
                .unwrap()
                .refresh_library_keys(generation, 2, base_keys);
            Search::accept_catalog(
                &mut catalog,
                &mut hits,
                base_keys,
                &mut preview,
                None,
                |_| false,
                Found {
                    tracks: Ok(vec![confirmed.clone()]),
                    ..Found::failed(anyhow::anyhow!("failed"))
                },
            );
            let retained = preview
                .as_ref()
                .expect("confirmed preview track should stay selectable until final rank");
            assert_eq!(titles(&retained.hits), ["Saved", "Confirmed"]);
            assert_eq!(titles(&hits), ["Saved"]);
        }

        // Falling back to base hits when preview has no confirmed provider row must not let
        // obsolete provider rows survive via stale base library_keys.
        let mut catalog = Catalog::default();
        let mut hits = vec![superseded_hit.clone(), saved_hit.clone()];
        let mut preview = Some(Ranked {
            hits: vec![superseded_hit, saved_hit],
            library_keys: fresh_preview_keys,
        });
        Search::accept_catalog(
            &mut catalog,
            &mut hits,
            &stale_base_keys,
            &mut preview,
            None,
            |_| false,
            Found {
                tracks: Ok(Vec::new()),
                ..Found::failed(anyhow::anyhow!("failed"))
            },
        );
        assert!(preview.is_none());
        assert_eq!(titles(&hits), ["Saved"]);
    }

    #[test]
    fn guest_link_lookup_distinguishes_hits_empty_results_and_errors() {
        let found_track = Found {
            tracks: Ok(vec![rhapsody()]),
            albums: Ok(Vec::new()),
            playlists: Ok(Vec::new()),
            artists: Ok(Vec::new()),
        };
        let hit = guest_hit(found_track).unwrap().unwrap();
        assert_eq!(hit_name(&hit), "Bohemian Rhapsody");

        let empty = Found {
            tracks: Ok(Vec::new()),
            albums: Ok(Vec::new()),
            playlists: Ok(Vec::new()),
            artists: Ok(Vec::new()),
        };
        assert!(guest_hit(empty).unwrap().is_none());

        let failed = Found::failed(anyhow::anyhow!("cannot resolve SoundCloud URL"));
        let err = guest_hit(failed).unwrap_err();
        assert!(format!("{err:#}").contains("cannot resolve SoundCloud URL"));
    }

    fn answer(title: &str) -> Found {
        Found {
            tracks: Ok(vec![track(title, "Artist", "Album")]),
            albums: Ok(Vec::new()),
            playlists: Ok(Vec::new()),
            artists: Ok(Vec::new()),
        }
    }

    fn kept_title(
        recent: &mut RecentAnswers<u8>,
        client: &Arc<u8>,
        query: &str,
        now: Instant,
    ) -> Option<String> {
        recent
            .get(client, query, now)
            .map(|answer| answer.catalog.tracks[0].name.clone())
    }

    #[test]
    fn recent_answers_expire_and_never_cross_clients() {
        let start = Instant::now();
        let account = Arc::new(1u8);
        let other = Arc::new(2u8);
        let mut recent = RecentAnswers::<u8>::default();
        recent.keep(&account, "queen", 1, &answer("Bohemian"), start);

        let later = start + RECENT_FOR - Duration::from_secs(1);
        assert_eq!(
            kept_title(&mut recent, &account, "queen", later).as_deref(),
            Some("Bohemian")
        );
        assert_eq!(kept_title(&mut recent, &account, "queens", later), None);
        assert_eq!(kept_title(&mut recent, &other, "queen", later), None);
        assert_eq!(
            kept_title(&mut recent, &account, "queen", start + RECENT_FOR),
            None
        );

        // An answer from another client drops everything the first one answered.
        recent.keep(&account, "queen", 2, &answer("Bohemian"), start);
        recent.keep(&other, "abba", 3, &answer("Waterloo"), start);
        assert_eq!(kept_title(&mut recent, &account, "queen", start), None);
        assert_eq!(
            kept_title(&mut recent, &other, "abba", start).as_deref(),
            Some("Waterloo")
        );

        recent.clear();
        assert_eq!(kept_title(&mut recent, &other, "abba", start), None);
    }

    #[test]
    fn recent_answers_keep_the_newest_revision_within_their_bound() {
        let now = Instant::now();
        let client = Arc::new(0u8);
        let mut recent = RecentAnswers::<u8>::default();
        recent.keep(&client, "queen", 5, &answer("Newer"), now);
        recent.keep(&client, "queen", 4, &answer("Older"), now);
        assert_eq!(
            recent
                .get(&client, "queen", now)
                .map(|answer| answer.revision),
            Some(5)
        );

        for at in 0..RECENT_ANSWERS {
            recent.keep(&client, &format!("query {at}"), 10, &answer("Filler"), now);
        }
        assert_eq!(recent.answers.len(), RECENT_ANSWERS);
        assert!(recent.get(&client, "queen", now).is_none());
        assert!(recent.get(&client, "query 0", now).is_some());
    }

    #[test]
    fn partial_retries_only_replace_categories_that_answered() {
        let mut recent = RecentAnswers::<u8>::default();
        let client = Arc::new(0u8);
        let now = Instant::now();
        let songs = Found {
            tracks: Ok(vec![dora()]),
            ..Found::failed(anyhow::anyhow!("refused"))
        };
        let albums = Found {
            albums: Ok(vec![local_album("a", "Дорадура", "Дора")]),
            ..Found::failed(anyhow::anyhow!("refused"))
        };
        recent.keep(&client, "dora", 1, &songs, now);
        let later = now + Duration::from_secs(1);
        recent.keep(&client, "dora", 2, &albums, later);
        let preview = recent.get(&client, "dora", later).unwrap();
        assert!(!preview.complete);
        assert_eq!(preview.catalog.tracks.len(), 1);
        assert_eq!(preview.catalog.albums.len(), 1);

        let expired = now + RECENT_FOR;
        recent.keep(&client, "dora", 3, &albums, expired);
        let preview = recent.get(&client, "dora", expired).unwrap();
        assert!(preview.catalog.tracks.is_empty());
        assert_eq!(preview.catalog.albums.len(), 1);
    }

    #[test]
    fn an_empty_success_clears_cached_songs_even_if_every_other_category_failed() {
        let mut recent = RecentAnswers::<u8>::default();
        let client = Arc::new(0u8);
        let now = Instant::now();
        recent.keep(&client, "dora", 1, &answer("Dora"), now);
        let empty = Found {
            tracks: Ok(Vec::new()),
            ..Found::failed(anyhow::anyhow!("refused"))
        };
        recent.keep(&client, "dora", 2, &empty, now);
        let preview = recent.get(&client, "dora", now).unwrap();
        assert!(!preview.complete);
        assert!(preview.catalog.is_empty());
        assert_eq!(preview.revision, 2);
    }

    #[test]
    fn partial_answers_preview_immediately_but_stay_retryable_until_complete() {
        let mut recent = RecentAnswers::<u8>::default();
        let client = Arc::new(0u8);
        let now = Instant::now();
        let partial = Found {
            tracks: Ok(vec![dora()]),
            ..Found::failed(anyhow::anyhow!("refused"))
        };
        recent.keep(&client, "dora", 1, &partial, now);
        let preview = recent.get(&client, "dora", now).unwrap();
        assert!(!preview.complete);
        assert_eq!(preview.catalog.tracks.len(), 1);

        let failed = Found::failed(anyhow::anyhow!("still refused"));
        recent.keep(&client, "dora", 2, &failed, now);
        assert_eq!(recent.get(&client, "dora", now).unwrap().revision, 1);
        recent.keep(&client, "other", 3, &failed, now);
        assert!(recent.get(&client, "other", now).is_none());

        let empty = Found {
            tracks: Ok(Vec::new()),
            ..answer("unused")
        };
        recent.keep(&client, "dora", 4, &empty, now);
        let final_answer = recent.get(&client, "dora", now).unwrap();
        assert!(final_answer.complete);
        assert!(final_answer.catalog.is_empty());
    }

    fn leader(query: &str) -> Progress<'_> {
        Progress {
            query,
            linked: false,
            served: None,
            answer_revision: None,
            asking: false,
            busy: false,
        }
    }

    #[test]
    fn enter_waits_on_the_same_request_until_its_complete_answer_is_ranked() {
        // waiting out the typing pause, then streaming the provider's answer
        let asking = Progress {
            asking: true,
            busy: true,
            ..leader("queen")
        };
        assert_eq!(asking.handoff("queen", None), Handoff::Wait);
        // the complete answer is in and still ranking, or ranking again as library pages land
        let ranking = Progress {
            served: Some("queen"),
            answer_revision: Some(7),
            busy: true,
            ..leader("queen")
        };
        assert_eq!(ranking.handoff("queen", None), Handoff::Wait);
        let ranked = Progress {
            busy: false,
            ..ranking
        };
        assert_eq!(ranked.handoff("queen", None), Handoff::Adopt);
        assert_eq!(ranked.handoff("queen", Some(6)), Handoff::Adopt);
    }

    #[test]
    fn enter_asks_itself_once_the_followed_request_cannot_answer() {
        let ranked = Progress {
            served: Some("queen"),
            answer_revision: Some(7),
            ..leader("queen")
        };
        // a newer answer of its own is never swapped for an older one, nor waited on forever
        assert_eq!(ranked.handoff("queen", Some(9)), Handoff::TakeOver);
        // a partial answer leaves the query unserved, so Enter asks again for all of it
        let partial = Progress {
            answer_revision: Some(7),
            ..leader("queen")
        };
        assert_eq!(partial.handoff("queen", None), Handoff::TakeOver);
        let ranking_partial = Progress {
            busy: true,
            ..partial
        };
        assert_eq!(ranking_partial.handoff("queen", None), Handoff::TakeOver);
        assert_eq!(leader("queen").handoff("queen", None), Handoff::TakeOver);
        // the quick search moved on to another query, a link, or was emptied
        let moved_on = Progress {
            asking: true,
            busy: true,
            ..leader("queens")
        };
        assert_eq!(moved_on.handoff("queen", None), Handoff::TakeOver);
        let linked = Progress {
            linked: true,
            ..moved_on
        };
        assert_eq!(linked.handoff("queens", None), Handoff::TakeOver);
        assert_eq!(leader("").handoff("", None), Handoff::TakeOver);
    }

    #[test]
    fn a_hurry_ends_the_typing_pause_even_when_sent_before_it_begins() {
        use futures::FutureExt as _;

        let hurry = Notify::new();
        hurry.notify_one();
        assert!(
            pause_unless_hurried(std::future::pending(), &hurry)
                .now_or_never()
                .is_some()
        );

        let hurry = Notify::new();
        let mut pausing = std::pin::pin!(pause_unless_hurried(std::future::pending(), &hurry));
        assert!(pausing.as_mut().now_or_never().is_none());
        hurry.notify_one();
        assert!(pausing.as_mut().now_or_never().is_some());

        let unhurried = Notify::new();
        assert!(
            pause_unless_hurried(std::future::ready(()), &unhurried)
                .now_or_never()
                .is_some()
        );
    }
}
