//! Public SoundCloud guest catalog backed by SoundCloud's api-v2 endpoints.
//!
//! All items preserve SoundCloud provenance (`TrackId::outside(music::SOUNDCLOUD, …)` and
//! `ItemId::soundcloud(…)`). Previews, encrypted-only streams, blocked entries and private items
//! are filtered out before returning catalog models.

mod comments;
mod links;
mod page;
mod uploads;
mod wire;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use futures::{StreamExt as _, TryStreamExt as _};
use music::features::{Comments, GuestCatalog, ReleasePages, SongPages};
use music::{
    Album, AlbumDetail, Artist, ArtistCatalogue, ArtistRef, Found, ItemId, MediaKind, Page,
    PlaybackFactory, Playlist, PlaylistDetail, SavedArtist, Track, calendar, share_text,
};
use reqwest::Url;
use serde::de::DeserializeOwned;

use crate::Client;
use links::{CanonicalLink, LinkKind, ParsedLink};
use page::Noted;
pub(crate) use page::Notes;
pub(crate) use wire::WireTrack;
use wire::{WireCollection, WireLikeEntry, WireSet, WireUser};

const SEARCH_TRACK_LIMIT: &str = "25";
const SEARCH_COLLECTION_LIMIT: &str = "20";
const ARTIST_TOP_LIMIT: &str = "20";
const ARTIST_TRACK_LIMIT: &str = "50";
const ARTIST_ALBUM_LIMIT: &str = "50";
/// How many pages of an artist's releases the page reads beyond its overview at most.
const ARTIST_RELEASE_PAGES: usize = 20;
/// How many playlists an artist page lists, and how many pages it reads at most to find them.
/// SoundCloud leaves the albums out of a page after filling it, so a page can come back short.
const ARTIST_PLAYLISTS: usize = 50;
const ARTIST_PLAYLIST_PAGES: usize = 5;
const RELATED_LIMIT: &str = "25";
const FEED_PAGE_SIZE: &str = "200";
/// Bound requests even if a broken cursor keeps returning only unavailable rows. Reaching it
/// fails the whole list rather than returning the pages read so far.
const MAX_FEED_PAGES: usize = 128;
/// The most stubs one list sends for hydration. Playlist capacity is not this crate's rule: the
/// destination refuses an import it cannot hold whole before writing anything.
const MAX_HYDRATION_IDS: usize = 5_000;
const STUB_CHUNK_SIZE: usize = 50;
/// Cap batch retries across a set so a degraded endpoint cannot double every chunk.
const MAX_HYDRATION_RETRY_CHUNKS: usize = 4;
const MAX_HYDRATION_RETRY_IDS: usize = MAX_HYDRATION_RETRY_CHUNKS * STUB_CHUNK_SIZE;
/// Individual lookups in flight at once for stubs still missing after batch retry. Their
/// number is bounded by `MAX_HYDRATION_RETRY_IDS`.
const MISSING_STUB_PROBES: usize = 4;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(6);
const SHARE_URL_LIMIT: usize = 4_096;

/// Distinct cache key per SoundCloud resource kind so identical numeric ids never collide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ShareKey {
    Track(u64),
    Artist(u64),
    Album(u64),
    Playlist(u64),
    Likes(u64),
}

impl ShareKey {
    fn parse(kind: MediaKind, id: &str) -> Option<Self> {
        match kind {
            MediaKind::Track => Some(Self::Track(parse_numeric_id(id, "track").ok()?)),
            MediaKind::Artist => Some(Self::Artist(parse_numeric_id(id, "artist").ok()?)),
            MediaKind::Album => match parse_album_id(id).ok()? {
                AlbumTarget::Set(id) => Some(Self::Album(id)),
                // a single is its track, and has the track's page
                AlbumTarget::Single(id) => Some(Self::Track(id)),
            },
            MediaKind::Playlist => match parse_playlist_id(id).ok()? {
                PlaylistTarget::Set(id) => Some(Self::Playlist(id)),
                PlaylistTarget::Likes(user_id) => Some(Self::Likes(user_id)),
            },
        }
    }
}

/// Bounded per-client memory of validated canonical public SoundCloud links.
pub(crate) struct ShareUrls {
    limit: usize,
    next_seq: u64,
    entries: HashMap<ShareKey, (u64, String)>,
    order: VecDeque<(u64, ShareKey)>,
}

impl Default for ShareUrls {
    fn default() -> Self {
        Self::with_limit(SHARE_URL_LIMIT)
    }
}

impl ShareUrls {
    fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            next_seq: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: ShareKey, url: String) {
        if self.limit == 0 {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.insert(key, (seq, url));
        self.order.push_back((seq, key));
        while self.entries.len() > self.limit {
            let Some((old_seq, old_key)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&old_key)
                .is_some_and(|(current_seq, _)| *current_seq == old_seq)
            {
                self.entries.remove(&old_key);
            }
        }
        if self.order.len() > self.limit.saturating_mul(2) {
            self.order.retain(|(entry_seq, entry_key)| {
                self.entries
                    .get(entry_key)
                    .is_some_and(|(current_seq, _)| current_seq == entry_seq)
            });
        }
    }

    pub(crate) fn lookup(&self, kind: MediaKind, id: &str) -> Option<String> {
        let key = ShareKey::parse(kind, id)?;
        self.entries.get(&key).map(|(_, url)| url.clone())
    }
}

/// A validated target for [`GuestCatalog::playlist`]: a numeric set id or a synthetic likes id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaylistTarget {
    Set(u64),
    Likes(u64),
}

/// A validated target for [`GuestCatalog::album`]: a numeric set id, or a loose upload standing
/// as a single of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlbumTarget {
    Set(u64),
    Single(u64),
}

/// A playable track from a set paired with its 0-based slot in the original set listing.
struct SetTrack {
    position: usize,
    track: Track,
}

/// Transport seam separating catalog logic from live HTTP so tests run offline.
#[async_trait]
trait Transport: Send + Sync {
    /// Ensures guest application credentials are ready using discovery's own bounded budget.
    async fn prepare(&self) -> Result<()> {
        Ok(())
    }
    async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value>;
    async fn expand_short_url(&self, url: Url) -> Result<Url>;
    fn remember_share_url(&self, key: ShareKey, url: String);
    /// Keeps what a track read one by one noted for its page, which reads it next.
    fn remember_page(&self, _track: u64, _noted: Noted) {}
    /// Waits for SoundCloud's spacing alone, before a request sent inside a turn its caller
    /// already holds, which may not take a second slot.
    async fn space(&self) {}
}

impl Client {
    /// Caches validated canonical public permalinks from a verified track payload.
    pub(crate) fn remember_track(&self, wire: &WireTrack) {
        remember_track(self, wire);
    }
}

#[async_trait]
impl Transport for Client {
    async fn prepare(&self) -> Result<()> {
        tokio::time::timeout(crate::DISCOVERY_TIMEOUT, self.application(None))
            .await
            .context("timed out identifying the soundcloud guest application")??;
        Ok(())
    }

    async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value> {
        self.get(path, query).await
    }

    async fn space(&self) {
        music::pace::Host::SoundCloud.pace().space().await;
    }

    async fn expand_short_url(&self, url: Url) -> Result<Url> {
        self.expand(url).await
    }

    fn remember_share_url(&self, key: ShareKey, url: String) {
        self.links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, url);
    }

    fn remember_page(&self, track: u64, noted: Noted) {
        self.notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keep(track, noted);
    }
}

#[async_trait]
impl GuestCatalog for Client {
    fn service(&self) -> &'static str {
        music::SOUNDCLOUD
    }

    fn playback(&self) -> Arc<dyn PlaybackFactory> {
        crate::playback::factory(self.clone())
    }

    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        self.links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lookup(kind, id)
    }

    async fn search(&self, query: &str) -> Found {
        search(self, query).await
    }

    async fn search_tracks(&self, query: &str) -> Result<Vec<Track>> {
        text_tracks(self, query, SEARCH_TIMEOUT).await
    }

    async fn track(&self, id: &str) -> Result<Track> {
        track(self, id).await
    }

    async fn artist(&self, id: &str) -> Result<Artist> {
        artist(self, id).await
    }

    async fn artist_tracks(&self, id: &str) -> Result<Vec<Track>> {
        let user_id = parse_numeric_id(id, "artist")?;
        user_tracks(self, user_id, Feed::Uploads).await
    }

    async fn album(&self, id: &str) -> Result<AlbumDetail> {
        album(self, id).await
    }

    async fn playlist(&self, id: &str) -> Result<PlaylistDetail> {
        playlist(self, id).await
    }

    async fn whole_playlist(&self, id: &str) -> Result<PlaylistDetail> {
        whole_playlist(self, id).await
    }

    async fn related(&self, id: &str) -> Result<Vec<Track>> {
        related(self, id).await
    }

    fn comments(&self) -> Option<Arc<dyn Comments>> {
        Some(Arc::new(self.clone()))
    }

    fn song_pages(&self) -> Option<Arc<dyn SongPages>> {
        Some(Arc::new(self.clone()))
    }

    fn songs_stand_alone(&self) -> bool {
        true
    }

    async fn artist_catalogue(&self, id: &str) -> Result<ArtistCatalogue> {
        artist_catalogue(self, id).await
    }

    async fn artist_releases(&self, id: &str) -> Result<Option<ReleasePages>> {
        let user_id = parse_numeric_id(id, "artist")?;
        Ok(Some(release_pages(Arc::new(self.clone()), user_id)))
    }
}

async fn search(transport: &(impl Transport + ?Sized), query: &str) -> Found {
    search_with_timeout(transport, query, SEARCH_TIMEOUT).await
}

async fn search_with_timeout(
    transport: &(impl Transport + ?Sized),
    query: &str,
    timeout: Duration,
) -> Found {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return empty_found();
    }
    if let Some(parsed) = links::parse_query_link(trimmed) {
        return resolve_or_fail(resolve_link(transport, parsed, timeout).await);
    }

    if music::link::soundcloud(trimmed) {
        return empty_found();
    }
    if let Err(error) = transport.prepare().await {
        return Found::failed(error);
    }
    let (tracks, albums, playlists, artists) = futures::join!(
        bounded_search(timeout, "tracks", search_tracks(transport, trimmed)),
        bounded_search(timeout, "albums", search_albums(transport, trimmed)),
        bounded_search(timeout, "playlists", search_playlists(transport, trimmed)),
        bounded_search(timeout, "artists", search_artists(transport, trimmed)),
    );
    Found {
        tracks,
        albums,
        playlists,
        artists,
    }
}

/// Only the songs for a typed query, so an ordinary search sends SoundCloud one request rather
/// than four. A link still resolves in full and keeps the songs it found.
async fn text_tracks(
    transport: &(impl Transport + ?Sized),
    query: &str,
    timeout: Duration,
) -> Result<Vec<Track>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if links::parse_query_link(trimmed).is_some() || music::link::soundcloud(trimmed) {
        return search_with_timeout(transport, trimmed, timeout)
            .await
            .tracks;
    }
    transport.prepare().await?;
    bounded_search(timeout, "tracks", search_tracks(transport, trimmed)).await
}

async fn bounded_search<T>(
    limit: Duration,
    category: &str,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(limit, future).await {
        Ok(result) => result,
        Err(_) => bail!("timed out searching SoundCloud {category}"),
    }
}

/// Resolves a parsed SoundCloud link while keeping guest application discovery on its own
/// bounded budget and preserving one deadline across short-link expansion and `/resolve`.
async fn resolve_link(
    transport: &(impl Transport + ?Sized),
    parsed: ParsedLink,
    timeout: Duration,
) -> Result<Found> {
    let (link, remaining) = match parsed {
        ParsedLink::Ignored => return Ok(empty_found()),
        ParsedLink::Canonical(link) => (link, timeout),
        ParsedLink::Short(short_url) => {
            let started = tokio::time::Instant::now();
            let expanded =
                bounded_search(timeout, "link", expand_short_link(transport, short_url)).await?;
            let remaining = timeout.saturating_sub(started.elapsed());
            match expanded {
                ParsedLink::Canonical(link) => (link, remaining),
                ParsedLink::Ignored => return Ok(empty_found()),
                ParsedLink::Short(_) => {
                    bail!("SoundCloud short link did not expand to a public SoundCloud URL")
                }
            }
        }
    };
    if remaining.is_zero() {
        bail!("timed out searching SoundCloud link");
    }
    transport.prepare().await?;
    bounded_search(remaining, "link", resolve_canonical(transport, &link)).await
}

async fn expand_short_link(
    transport: &(impl Transport + ?Sized),
    short_url: Url,
) -> Result<ParsedLink> {
    let expanded = transport
        .expand_short_url(short_url)
        .await
        .context("cannot expand SoundCloud short link")?;
    links::parse_expanded_url(&expanded)
        .context("SoundCloud short link did not expand to a public SoundCloud URL")
}

async fn resolve_canonical(
    transport: &(impl Transport + ?Sized),
    link: &CanonicalLink,
) -> Result<Found> {
    let value = transport
        .get_json("/resolve", &[("url", link.url.as_str())])
        .await
        .context("cannot resolve SoundCloud URL")?;
    let kind = value
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let mut found = empty_found();

    match (link.kind, kind) {
        (LinkKind::UserLikes, "user") => {
            let user: WireUser =
                serde_json::from_value(value).context("cannot decode resolved SoundCloud user")?;
            let count = user
                .likes_count
                .map(|count| count.min(u64::from(u32::MAX)) as u32)
                .unwrap_or(0);
            if let Some(playlist) = user.to_likes_playlist(None, None, count, None) {
                remember_likes(transport, &user, None);
                found.playlists = Ok(vec![playlist]);
            }
        }
        (LinkKind::Resource, "track") => {
            let track: WireTrack =
                serde_json::from_value(value).context("cannot decode resolved SoundCloud track")?;
            if let Some(mapped) = track.to_track() {
                remember_track(transport, &track);
                found.tracks = Ok(vec![mapped]);
            }
        }
        (LinkKind::Resource, "user") => {
            let user: WireUser =
                serde_json::from_value(value).context("cannot decode resolved SoundCloud user")?;
            if let Some(artist) = user.to_saved_artist() {
                remember_user(transport, &user);
                found.artists = Ok(vec![artist]);
            }
        }
        (LinkKind::Resource, "playlist") => {
            let set: WireSet = serde_json::from_value(value)
                .context("cannot decode resolved SoundCloud playlist")?;
            if set.is_public() && set.has_potentially_playable_tracks() {
                if set.is_album_release() {
                    if let Some(album) = set.to_album(None, None) {
                        remember_set(transport, &set, None, true);
                        found.albums = Ok(vec![album]);
                    }
                } else if let Some(playlist) = set.to_playlist(None, None) {
                    remember_set(transport, &set, None, false);
                    found.playlists = Ok(vec![playlist]);
                }
            }
        }
        _ => {}
    }

    Ok(found)
}

async fn search_tracks(transport: &(impl Transport + ?Sized), query: &str) -> Result<Vec<Track>> {
    let page = fetch_collection(
        transport,
        "/search/tracks",
        &[("q", query), ("limit", SEARCH_TRACK_LIMIT)],
    )
    .await
    .context("cannot search SoundCloud tracks")?;
    let mut tracks = collect_playable_tracks(transport, page.collection);
    share_text(&mut tracks);
    Ok(tracks)
}

async fn search_albums(transport: &(impl Transport + ?Sized), query: &str) -> Result<Vec<Album>> {
    let page = fetch_collection(
        transport,
        "/search/albums",
        &[("q", query), ("limit", SEARCH_COLLECTION_LIMIT)],
    )
    .await
    .context("cannot search SoundCloud albums")?;
    Ok(page
        .collection
        .into_iter()
        .filter_map(|item| serde_json::from_value::<WireSet>(item).ok())
        .filter(|set| set.is_public() && set.has_potentially_playable_tracks())
        .filter_map(|set| {
            let album = set.to_album(None, None)?;
            remember_set(transport, &set, None, true);
            Some(album)
        })
        .collect())
}

async fn search_playlists(
    transport: &(impl Transport + ?Sized),
    query: &str,
) -> Result<Vec<Playlist>> {
    let page = fetch_collection(
        transport,
        "/search/playlists_without_albums",
        &[("q", query), ("limit", SEARCH_COLLECTION_LIMIT)],
    )
    .await
    .context("cannot search SoundCloud playlists")?;
    Ok(page
        .collection
        .into_iter()
        .filter_map(|item| serde_json::from_value::<WireSet>(item).ok())
        .filter(|set| set.is_public() && set.has_potentially_playable_tracks())
        .filter_map(|set| {
            let playlist = set.to_playlist(None, None)?;
            remember_set(transport, &set, None, false);
            Some(playlist)
        })
        .collect())
}

async fn search_artists(
    transport: &(impl Transport + ?Sized),
    query: &str,
) -> Result<Vec<SavedArtist>> {
    let page = fetch_collection(
        transport,
        "/search/users",
        &[("q", query), ("limit", SEARCH_COLLECTION_LIMIT)],
    )
    .await
    .context("cannot search SoundCloud artists")?;
    Ok(page
        .collection
        .into_iter()
        .filter_map(|item| serde_json::from_value::<WireUser>(item).ok())
        .filter_map(|user| {
            let artist = user.to_saved_artist()?;
            remember_user(transport, &user);
            Some(artist)
        })
        .collect())
}

async fn track(transport: &(impl Transport + ?Sized), id: &str) -> Result<Track> {
    let track_id = parse_numeric_id(id, "track")?;
    let wire_track: WireTrack = fetch(transport, &format!("/tracks/{track_id}"), &[])
        .await
        .context("cannot load SoundCloud track")?;
    if wire_track.numeric_id() != Some(track_id) {
        bail!("unexpected soundcloud recording");
    }
    let mapped = wire_track
        .to_track()
        .context("unavailable soundcloud track")?;
    remember_track(transport, &wire_track);
    transport.remember_page(track_id, Noted::of(&wire_track));
    Ok(mapped)
}

async fn artist(transport: &(impl Transport + ?Sized), id: &str) -> Result<Artist> {
    let user_id = parse_numeric_id(id, "artist")?;
    let user_path = format!("/users/{user_id}");
    let top_path = format!("/users/{user_id}/toptracks");
    let tracks_path = format!("/users/{user_id}/tracks");
    let albums_path = format!("/users/{user_id}/albums");

    let (user_res, top_res, tracks_res, albums_res) = futures::join!(
        fetch::<WireUser>(transport, &user_path, &[]),
        fetch_collection(transport, &top_path, &[("limit", ARTIST_TOP_LIMIT)]),
        fetch_collection(transport, &tracks_path, &[("limit", ARTIST_TRACK_LIMIT)]),
        fetch_collection(transport, &albums_path, &[("limit", ARTIST_ALBUM_LIMIT)]),
    );

    let user = user_res.context("cannot load SoundCloud artist")?;
    anyhow::ensure!(
        user.numeric_id() == Some(user_id),
        "unexpected soundcloud artist"
    );
    let name = user
        .display_name()
        .context("SoundCloud artist was not found")?;
    let artist_ref = ArtistRef {
        name: name.clone(),
        id: Some(ItemId::soundcloud(&user_id.to_string())),
        channel: false,
    };

    // A failed request must not read as an artist with nothing in that section. Either track
    // listing alone still fills the songs.
    let pages = match (top_res, tracks_res) {
        (Err(error), Err(_)) => return Err(error.context("cannot load SoundCloud artist tracks")),
        (top, tracks) => [top.ok(), tracks.ok()],
    };
    let albums = albums_res.context("cannot load SoundCloud artist albums")?;
    let mut seen = HashSet::new();
    let mut top_tracks = Vec::new();
    for page in pages.into_iter().flatten() {
        for item in page.collection {
            let Ok(wire_track) = serde_json::from_value::<WireTrack>(item) else {
                continue;
            };
            let Some(track_id) = wire_track.numeric_id() else {
                continue;
            };
            let Some(track) = wire_track.to_track() else {
                continue;
            };
            if seen.insert(track_id) {
                remember_track(transport, &wire_track);
                top_tracks.push(track);
            }
        }
    }
    share_text(&mut top_tracks);

    let albums = albums
        .collection
        .into_iter()
        .filter_map(|item| serde_json::from_value::<WireSet>(item).ok())
        .filter(|set| set.is_public() && set.has_potentially_playable_tracks())
        .filter_map(|set| {
            let album = set.to_album(None, None)?;
            remember_set(transport, &set, None, true);
            Some(album)
        })
        .map(|album| album.credit(&artist_ref))
        .collect();
    remember_user(transport, &user);

    Ok(Artist {
        name,
        cover_large: wire::artwork_url(user.avatar_url.as_deref()),
        banner: user.banner_url(),
        biography: wire::trimmed(user.description.as_deref()).map(str::to_owned),
        biography_credit: None,
        monthly_listeners: None,
        followers: user.followers_count,
        top_tracks,
        albums,
        upcoming_release: None,
    })
}

/// What an artist page fills in behind the overview: the playlists the artist put together,
/// read a page at a time until `ARTIST_PLAYLISTS` are found or the listing ends. A page that
/// breaks after the first leaves the playlists read so far.
async fn artist_catalogue(
    transport: &(impl Transport + ?Sized),
    id: &str,
) -> Result<ArtistCatalogue> {
    let user_id = parse_numeric_id(id, "artist")?;
    let path = format!("/users/{user_id}/playlists_without_albums");
    let mut playlists = Vec::new();
    let mut next: Option<String> = None;
    let mut seen = HashSet::new();
    for read in 0..ARTIST_PLAYLIST_PAGES {
        let page = match next.as_deref() {
            None => {
                fetch_collection(
                    transport,
                    &path,
                    &[("limit", ARTIST_ALBUM_LIMIT), ("linked_partitioning", "1")],
                )
                .await
            }
            Some(next) => fetch_collection(transport, next, &[]).await,
        };
        let page = match page {
            Ok(page) => page,
            Err(error) if read == 0 => {
                return Err(error.context("cannot load SoundCloud artist playlists"));
            }
            Err(error) => {
                log::warn!(
                    "soundcloud: cannot read more artist playlists: {}",
                    music::trouble::log_category(&error)
                );
                break;
            }
        };
        for set in page
            .collection
            .into_iter()
            .filter_map(|item| serde_json::from_value::<WireSet>(item).ok())
            .filter(|set| set.is_public() && set.has_potentially_playable_tracks())
        {
            let Some(playlist) = set.to_playlist(None, None) else {
                continue;
            };
            if seen.insert(playlist.id.clone()) {
                remember_set(transport, &set, None, false);
                playlists.push(playlist);
            }
        }
        next = page
            .next_href
            .as_deref()
            .and_then(|href| links::validate_next_href(href, &path));
        if next.is_none() || playlists.len() >= ARTIST_PLAYLISTS {
            break;
        }
    }
    playlists.truncate(ARTIST_PLAYLISTS);
    Ok(ArtistCatalogue {
        playlists,
        ..ArtistCatalogue::default()
    })
}

/// Where a read of an artist's releases has got to, between the pages its reader asks for.
struct Releases<T: ?Sized> {
    transport: Arc<T>,
    user_id: u64,
    /// Which listing is read: the artist's sets, then the tracks they uploaded on their own.
    listing: Listing,
    /// The page to ask for next: `None` before a listing's first, then the cursor the last one
    /// ended on.
    next: Option<String>,
    /// How many pages of each listing were asked for, each up to `ARTIST_RELEASE_PAGES`.
    sets_read: usize,
    singles_read: usize,
    /// What the sets read so far hold, so their songs stay out of the singles.
    shelved: Shelved,
}

/// The listing of an artist's releases a read is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listing {
    Sets,
    Singles,
    Done,
}

/// What an artist's sets hold, so an upload of one of their songs stays out of their singles.
#[derive(Default)]
struct Shelved {
    /// The ids of every track a set lists, stubs included.
    ids: HashSet<u64>,
    /// The sets' titles, plain.
    titles: HashSet<String>,
    /// The plain titles of the songs the sets list in full, and of the singles listed so far.
    songs: HashSet<String>,
}

impl Shelved {
    fn hold(&mut self, set: &WireSet) {
        if let Some(title) = set.title.as_deref() {
            self.titles.insert(wire::plain(title));
        }
        for track in set.tracks.iter().flatten() {
            if let Some(id) = track.numeric_id() {
                self.ids.insert(id);
            }
            self.songs.extend(song_titles(track));
        }
    }

    /// Whether the upload `track` is a song a set holds, or a single listed already: the very
    /// track, one uploaded again that names a set's title as its release without naming another
    /// version of the song, or one with the same title. A promotional note in brackets after an
    /// old upload's title, or the uploader's name ahead of it, does not tell it apart.
    fn holds(&self, track: &WireTrack) -> bool {
        if track.numeric_id().is_some_and(|id| self.ids.contains(&id)) {
            return true;
        }
        let title = track.title.as_deref().unwrap_or_default();
        if track
            .album_title()
            .is_some_and(|album| self.titles.contains(&wire::plain(album)))
            && !wire::versioned(title)
        {
            return true;
        }
        song_titles(track)
            .iter()
            .any(|title| self.songs.contains(title))
    }

    /// Keeps the single `track` stands as, so another upload of the same song stays out.
    fn list(&mut self, track: &WireTrack) {
        self.songs.extend(song_titles(track));
    }
}

/// The releases of `user_id`, a page at a time: their sets, from the first, then the tracks they
/// uploaded outside them as singles. A page is read only when the reader asks for it, so nothing
/// is fetched ahead, and dropping the pages drops the request on its way.
fn release_pages<T: Transport + ?Sized + 'static>(transport: Arc<T>, user_id: u64) -> ReleasePages {
    let releases = Releases {
        transport,
        user_id,
        listing: Listing::Sets,
        next: None,
        sets_read: 0,
        singles_read: 0,
        shelved: Shelved::default(),
    };
    futures::stream::unfold(releases, |mut releases| async move {
        let page = releases.page().await?;
        Some((page, releases))
    })
    .boxed()
}

impl<T: Transport + ?Sized> Releases<T> {
    /// Reads the next page, or `None` once the listings ended or broke. The page that ends the
    /// sets carries the first of the singles too, so an artist with a page of sets or fewer
    /// shows their singles with the first read.
    async fn page(&mut self) -> Option<Result<Page<Album>>> {
        if self.listing == Listing::Done {
            return None;
        }
        let mut items = Vec::new();
        if self.listing == Listing::Sets {
            match self.sets().await {
                Ok(sets) => items = sets,
                Err(error) => return Some(Err(self.broke(error))),
            }
            if self.listing == Listing::Sets {
                return Some(Ok(Page { total: None, items }));
            }
        }
        match self.singles().await {
            Ok(singles) => items.extend(singles),
            // the sets read stand, and the next read asks for the singles again
            Err(error) if !items.is_empty() => {
                log::warn!(
                    "soundcloud: cannot read the artist's singles: {}",
                    music::trouble::log_category(&error)
                );
            }
            Err(error) => return Some(Err(self.broke(error))),
        }
        if items.is_empty() && self.listing == Listing::Done {
            return None;
        }
        Some(Ok(Page { total: None, items }))
    }

    /// Ends the read on `error`.
    fn broke(&mut self, error: anyhow::Error) -> anyhow::Error {
        self.listing = Listing::Done;
        error.context("cannot load more SoundCloud releases")
    }

    /// Reads a page of the artist's sets, keeping what each holds. Reaching their end, or as
    /// many pages as are read of them, moves the read on to the singles.
    async fn sets(&mut self) -> Result<Vec<Album>> {
        self.sets_read += 1;
        let path = format!("/users/{}/albums", self.user_id);
        let page = self.listing_page(&path).await?;
        let mut albums = Vec::new();
        for set in page
            .collection
            .into_iter()
            .filter_map(|item| serde_json::from_value::<WireSet>(item).ok())
        {
            if !set.is_public() || !set.has_potentially_playable_tracks() {
                continue;
            }
            let Some(album) = set.to_album(None, None) else {
                continue;
            };
            // only a set that shows keeps its songs out of the singles
            self.shelved.hold(&set);
            remember_set(self.transport.as_ref(), &set, None, true);
            let credited = set.user.as_ref().and_then(WireUser::artist_ref);
            albums.push(match credited {
                Some(artist) => album.credit(&artist),
                None => album,
            });
        }
        self.next = page
            .next_href
            .as_deref()
            .and_then(|href| links::validate_next_href(href, &path));
        if self.next.is_none() || self.sets_read >= ARTIST_RELEASE_PAGES {
            self.next = None;
            self.listing = Listing::Singles;
        }
        Ok(albums)
    }

    /// Reads a page of the tracks the artist uploaded, as singles where no set holds them. A
    /// page that failed may be asked for again, within the pages read of the singles.
    async fn singles(&mut self) -> Result<Vec<Album>> {
        if self.singles_read >= ARTIST_RELEASE_PAGES {
            self.listing = Listing::Done;
            return Ok(Vec::new());
        }
        self.singles_read += 1;
        let path = format!("/users/{}/tracks", self.user_id);
        let page = self.listing_page(&path).await?;
        let mut singles = Vec::new();
        for track in page
            .collection
            .into_iter()
            .filter_map(|item| serde_json::from_value::<WireTrack>(item).ok())
        {
            if self.shelved.holds(&track) {
                continue;
            }
            let Some(single) = track.to_single() else {
                continue;
            };
            // the listing is newest first, so the newest upload of a song stands for it
            self.shelved.list(&track);
            remember_track(self.transport.as_ref(), &track);
            singles.push(single);
        }
        self.next = page
            .next_href
            .as_deref()
            .and_then(|href| links::validate_next_href(href, &path));
        if self.next.is_none() || self.singles_read >= ARTIST_RELEASE_PAGES {
            self.listing = Listing::Done;
        }
        Ok(singles)
    }

    /// The next page of the listing at `path`, from its first while no cursor is held.
    async fn listing_page(&self, path: &str) -> Result<WireCollection> {
        match self.next.as_deref() {
            None => {
                let query = [("limit", ARTIST_ALBUM_LIMIT), ("linked_partitioning", "1")];
                fetch_collection(self.transport.as_ref(), path, &query).await
            }
            Some(next) => fetch_collection(self.transport.as_ref(), next, &[]).await,
        }
    }
}

async fn album(transport: &(impl Transport + ?Sized), id: &str) -> Result<AlbumDetail> {
    let album_id = match parse_album_id(id)? {
        AlbumTarget::Set(album_id) => album_id,
        AlbumTarget::Single(track_id) => return single(transport, track_id).await,
    };
    let (set, set_tracks) = load_set(transport, album_id, "album").await?;
    let fallback_cover = set_tracks
        .iter()
        .find_map(|entry| entry.track.cover.as_deref());
    let mut album = set
        .to_album(Some(album_id), fallback_cover)
        .context("SoundCloud album was not found")?;
    remember_set(transport, &set, Some(album_id), true);
    let mut tracks = Vec::with_capacity(set_tracks.len());
    for mut entry in set_tracks {
        wire::shelve_track(&mut entry.track, &album, entry.position);
        tracks.push(entry.track);
    }
    album.date_tracks(&mut tracks);
    album.track_count = tracks.len().min(u32::MAX as usize) as u32;
    share_text(&mut tracks);

    Ok(AlbumDetail {
        album,
        tracks,
        release_at: None,
    })
}

/// A track uploaded outside the artist's sets, as a release of its own with the track as its
/// one song.
async fn single(transport: &(impl Transport + ?Sized), track_id: u64) -> Result<AlbumDetail> {
    let wire_track: WireTrack = fetch(transport, &format!("/tracks/{track_id}"), &[])
        .await
        .context("cannot load SoundCloud single")?;
    if wire_track.numeric_id() != Some(track_id) {
        bail!("unexpected soundcloud single");
    }
    let album = wire_track
        .to_single()
        .context("SoundCloud single was not found")?;
    let mut track = wire_track
        .to_track()
        .context("unavailable soundcloud single")?;
    remember_track(transport, &wire_track);
    transport.remember_page(track_id, Noted::of(&wire_track));
    // the single, not a release the publisher names elsewhere, is what the track came out on
    track.album = album.name.as_str().into();
    wire::shelve_track(&mut track, &album, 0);
    let mut tracks = vec![track];
    share_text(&mut tracks);
    Ok(AlbumDetail {
        album,
        tracks,
        release_at: None,
    })
}

async fn playlist(transport: &(impl Transport + ?Sized), id: &str) -> Result<PlaylistDetail> {
    match parse_playlist_id(id)? {
        PlaylistTarget::Likes(user_id) => likes_playlist(transport, user_id).await,
        PlaylistTarget::Set(playlist_id) => {
            let (set, set_tracks) = load_set(transport, playlist_id, "playlist").await?;
            let mut tracks: Vec<Track> = set_tracks.into_iter().map(|entry| entry.track).collect();
            let fallback_cover = tracks.iter().find_map(|track| track.cover.as_deref());
            let mut playlist = set
                .to_playlist(Some(playlist_id), fallback_cover)
                .context("SoundCloud playlist was not found")?;
            remember_set(transport, &set, Some(playlist_id), false);
            playlist.track_count = tracks.len().min(u32::MAX as usize) as u32;
            share_text(&mut tracks);
            Ok(PlaylistDetail {
                playlist,
                tracks,
                continuation: None,
            })
        }
    }
}

/// A set or likes list read whole for an import: every row in its place, an unplayable one
/// kept with `playable` false, and the length the service states rather than the rows that
/// play.
async fn whole_playlist(transport: &(impl Transport + ?Sized), id: &str) -> Result<PlaylistDetail> {
    match parse_playlist_id(id)? {
        PlaylistTarget::Likes(user_id) => {
            let user_path = format!("/users/{user_id}");
            let (user, tracks) = futures::try_join!(
                fetch::<WireUser>(transport, &user_path, &[]),
                user_rows(transport, user_id, Feed::Likes, Rows::Every),
            )?;
            if user.numeric_id() != Some(user_id) || user.display_name().is_none() {
                bail!("SoundCloud user was not found");
            }
            let cover = tracks
                .iter()
                .find_map(|track| track.cover.as_deref().map(str::to_owned));
            let stated = user
                .likes_count
                .unwrap_or(tracks.len() as u64)
                .min(u64::from(u32::MAX)) as u32;
            let playlist = user
                .to_likes_playlist(Some(user_id), cover, stated, None)
                .context("SoundCloud user was not found")?;
            Ok(PlaylistDetail {
                playlist,
                tracks,
                continuation: None,
            })
        }
        PlaylistTarget::Set(playlist_id) => {
            let (set, set_tracks) =
                load_set_rows(transport, playlist_id, "playlist", Rows::Every).await?;
            let mut tracks: Vec<Track> = set_tracks.into_iter().map(|entry| entry.track).collect();
            let fallback_cover = tracks.iter().find_map(|track| track.cover.as_deref());
            let mut playlist = set
                .to_playlist(Some(playlist_id), fallback_cover)
                .context("SoundCloud playlist was not found")?;
            playlist.track_count = set
                .track_count
                .unwrap_or_else(|| tracks.len().min(u32::MAX as usize) as u32);
            share_text(&mut tracks);
            Ok(PlaylistDetail {
                playlist,
                tracks,
                continuation: None,
            })
        }
    }
}

/// Which rows of a list a read keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rows {
    /// Only the ones that play, as a page shows them.
    Playable,
    /// Every one in its place, for an import that reports what it could not bring over.
    Every,
}

#[derive(Clone, Copy)]
enum Feed {
    Uploads,
    Likes,
}

/// Every page of a user's uploads or likes, however long. A broken cursor, incomplete row, or
/// request limit fails the list rather than turning a partial one into success, so an import
/// gets the whole list and its destination decides whether it fits.
async fn user_tracks(
    transport: &(impl Transport + ?Sized),
    user_id: u64,
    feed: Feed,
) -> Result<Vec<Track>> {
    user_rows(transport, user_id, feed, Rows::Playable).await
}

/// [`user_tracks`], keeping the rows `rows` asks for.
async fn user_rows(
    transport: &(impl Transport + ?Sized),
    user_id: u64,
    feed: Feed,
    rows: Rows,
) -> Result<Vec<Track>> {
    let path = match feed {
        Feed::Uploads => format!("/users/{user_id}/tracks"),
        Feed::Likes => format!("/users/{user_id}/track_likes"),
    };
    let mut page = fetch_collection(
        transport,
        &path,
        &[("limit", FEED_PAGE_SIZE), ("linked_partitioning", "1")],
    )
    .await?;
    let mut entries = Vec::new();
    // a stub waiting for its full row, with the row an import keeps should none come
    let mut pending: HashMap<u64, (usize, Option<i64>, Option<Track>)> = HashMap::new();
    let mut pending_order = Vec::new();
    let mut seen = HashSet::new();
    let mut cursors = HashSet::new();

    loop {
        for item in page.collection {
            let (wire, added_at) = match feed {
                Feed::Uploads => (serde_json::from_value::<WireTrack>(item)?, None),
                Feed::Likes => {
                    let entry = serde_json::from_value::<WireLikeEntry>(item)?;
                    let Some(track) = entry.track else {
                        if rows == Rows::Every {
                            entries.push(Some(Track::default()));
                        }
                        continue;
                    };
                    (
                        track,
                        entry.created_at.as_deref().and_then(calendar::seconds),
                    )
                }
            };
            if !wire.may_be_playable_metadata() {
                // a feed lists each track once, so one met again on a later page is the same row,
                // whether it plays or not; a row with no id stays a place of its own
                if rows == Rows::Every && wire.numeric_id().is_none_or(|id| seen.insert(id)) {
                    entries.push(Some(wire.unplayable()));
                }
                continue;
            }
            let id = validated_track_id(&wire)?;
            if let Some(mut track) = wire.to_track() {
                let target = pending
                    .remove(&id)
                    .map(|(index, original_added_at, _)| (Some(index), original_added_at))
                    .or_else(|| seen.insert(id).then_some((None, added_at)));
                if let Some((slot, slot_added_at)) = target {
                    remember_track(transport, &wire);
                    track.added_at = slot_added_at;
                    match slot {
                        Some(index) => entries[index] = Some(track),
                        None => entries.push(Some(track)),
                    }
                }
            } else if rows == Rows::Every && !wire.needs_hydration() {
                if seen.insert(id) {
                    entries.push(Some(wire.unplayable()));
                }
            } else if wire.needs_hydration() && seen.insert(id) {
                anyhow::ensure!(
                    pending.len() < MAX_HYDRATION_IDS,
                    "too many soundcloud tracks to hydrate"
                );
                let stub = (rows == Rows::Every).then(|| wire.unplayable());
                pending.insert(id, (entries.len(), added_at, stub));
                pending_order.push(id);
                entries.push(None);
            }
        }
        let Some(href) = page.next_href else { break };
        let next = links::validate_next_href(&href, &path)
            .context("invalid soundcloud collection cursor")?;
        anyhow::ensure!(
            cursors.len() + 1 < MAX_FEED_PAGES && cursors.insert(next.clone()),
            "incomplete soundcloud collection"
        );
        page = fetch_collection(transport, &next, &[]).await?;
    }

    let pending_ids: Vec<u64> = pending_order
        .into_iter()
        .filter(|id| pending.contains_key(id))
        .collect();
    let hydrated = hydrate_track_ids(transport, &pending_ids).await?;
    for id in pending_ids {
        let Some((index, added_at, stub)) = pending.remove(&id) else {
            continue;
        };
        // a row its lookup confirms gone keeps its place for an import, as a set's does
        let Some(wire) = hydrated.get(&id) else {
            entries[index] = stub;
            continue;
        };
        if let Some(mut track) = wire.to_track() {
            remember_track(transport, wire);
            track.added_at = added_at;
            entries[index] = Some(track);
        } else if rows == Rows::Every {
            entries[index] = Some(wire.unplayable());
        }
    }
    let mut tracks: Vec<_> = entries.into_iter().flatten().collect();
    share_text(&mut tracks);
    Ok(tracks)
}

async fn likes_playlist(
    transport: &(impl Transport + ?Sized),
    user_id: u64,
) -> Result<PlaylistDetail> {
    let user_path = format!("/users/{user_id}");
    let (user, tracks) = futures::try_join!(
        fetch::<WireUser>(transport, &user_path, &[]),
        user_tracks(transport, user_id, Feed::Likes),
    )?;
    if user.numeric_id() != Some(user_id) || user.display_name().is_none() {
        bail!("SoundCloud user was not found");
    }

    let cover_override = tracks
        .iter()
        .find_map(|track| track.cover.as_deref().map(str::to_owned));
    let modified_at = tracks.first().and_then(|track| track.added_at);
    let playlist = user
        .to_likes_playlist(
            Some(user_id),
            cover_override,
            tracks.len().min(u32::MAX as usize) as u32,
            modified_at,
        )
        .context("SoundCloud user was not found")?;
    remember_likes(transport, &user, Some(user_id));

    Ok(PlaylistDetail {
        playlist,
        tracks,
        continuation: None,
    })
}

async fn related(transport: &(impl Transport + ?Sized), id: &str) -> Result<Vec<Track>> {
    let seed_id = parse_numeric_id(id, "track")?;
    let page = fetch_collection(
        transport,
        &format!("/tracks/{seed_id}/related"),
        &[("limit", RELATED_LIMIT)],
    )
    .await
    .context("cannot load related SoundCloud tracks")?;

    let mut seen = HashSet::from([seed_id]);
    let mut tracks = Vec::new();
    for item in page.collection {
        let Ok(wire_track) = serde_json::from_value::<WireTrack>(item) else {
            continue;
        };
        let Some(track_id) = wire_track.numeric_id() else {
            continue;
        };
        let Some(track) = wire_track.to_track() else {
            continue;
        };
        if seen.insert(track_id) {
            remember_track(transport, &wire_track);
            tracks.push(track);
        }
    }
    share_text(&mut tracks);
    Ok(tracks)
}

async fn load_set(
    transport: &(impl Transport + ?Sized),
    set_id: u64,
    kind: &str,
) -> Result<(WireSet, Vec<SetTrack>)> {
    load_set_rows(transport, set_id, kind, Rows::Playable).await
}

/// [`load_set`], keeping the rows `rows` asks for.
async fn load_set_rows(
    transport: &(impl Transport + ?Sized),
    set_id: u64,
    kind: &str,
    rows: Rows,
) -> Result<(WireSet, Vec<SetTrack>)> {
    let path = format!("/playlists/{set_id}");
    let set: WireSet = fetch(transport, &path, &[("representation", "full")])
        .await
        .with_context(|| format!("cannot load SoundCloud {kind}"))?;
    if !set.is_public() {
        bail!("SoundCloud {kind} is not public");
    }
    anyhow::ensure!(
        set.numeric_id() == Some(set_id),
        "unexpected soundcloud set"
    );
    let tracks = {
        let raw_tracks = set
            .tracks
            .as_deref()
            .with_context(|| format!("incomplete soundcloud {kind} track listing"))?;
        if let Some(declared) = set.track_count {
            anyhow::ensure!(
                raw_tracks.len() as u64 >= u64::from(declared),
                "incomplete soundcloud {kind} track listing"
            );
        }
        let complete = complete_set_rows(raw_tracks)?;
        let hydrated = hydrate_missing_stubs(transport, raw_tracks, &complete).await?;
        let mut tracks = Vec::with_capacity(raw_tracks.len());
        for (position, entry) in raw_tracks.iter().enumerate() {
            let source = match entry.needs_hydration() {
                true => entry
                    .numeric_id()
                    .and_then(|id| complete.get(&id).copied().or_else(|| hydrated.get(&id))),
                false => Some(entry),
            };
            if let Some(wire) = source
                && let Some(track) = wire.to_track()
            {
                remember_track(transport, wire);
                tracks.push(SetTrack { position, track });
            } else if rows == Rows::Every {
                let track = source.unwrap_or(entry).unplayable();
                tracks.push(SetTrack { position, track });
            }
        }
        tracks
    };
    Ok((set, tracks))
}

/// Collects complete eligible rows already present in a set, preferring playable rows when the
/// same track id appears more than once.
fn complete_set_rows(entries: &[WireTrack]) -> Result<HashMap<u64, &WireTrack>> {
    let mut complete: HashMap<u64, &WireTrack> = HashMap::new();
    for entry in entries {
        if !entry.may_be_playable_metadata() {
            continue;
        }
        let id = validated_track_id(entry)?;
        if !entry.needs_hydration() {
            complete
                .entry(id)
                .and_modify(|existing| {
                    if !existing.is_playable_public() && entry.is_playable_public() {
                        *existing = entry;
                    }
                })
                .or_insert(entry);
        }
    }
    Ok(complete)
}

/// Hydrates every eligible stub in `entries`, retrying omitted ids in bounded batches and probing
/// any remaining gaps individually so unresolved tracks fail instead of disappearing silently.
#[cfg(test)]
async fn hydrate_stubs(
    transport: &(impl Transport + ?Sized),
    entries: &[WireTrack],
) -> Result<HashMap<u64, WireTrack>> {
    let complete = complete_set_rows(entries)?;
    hydrate_missing_stubs(transport, entries, &complete).await
}

/// Hydrates eligible stubs in `entries` that are not already satisfied by a complete row in
/// `complete`.
async fn hydrate_missing_stubs(
    transport: &(impl Transport + ?Sized),
    entries: &[WireTrack],
    complete: &HashMap<u64, &WireTrack>,
) -> Result<HashMap<u64, WireTrack>> {
    let mut seen = HashSet::new();
    let mut stub_ids = Vec::new();
    for entry in entries {
        if !entry.may_be_playable_metadata() {
            continue;
        }
        let id = validated_track_id(entry)?;
        if entry.needs_hydration() && !complete.contains_key(&id) && seen.insert(id) {
            stub_ids.push(id);
            anyhow::ensure!(
                stub_ids.len() <= MAX_HYDRATION_IDS,
                "too many soundcloud tracks to hydrate"
            );
        }
    }

    hydrate_track_ids(transport, &stub_ids).await
}

/// Hydrates every unique track id in `ids`, retrying omitted ids in bounded batches and probing
/// any remaining gaps individually so unresolved tracks fail instead of disappearing silently.
/// Only a track its own lookup confirms gone is left out.
async fn hydrate_track_ids(
    transport: &(impl Transport + ?Sized),
    ids: &[u64],
) -> Result<HashMap<u64, WireTrack>> {
    let mut hydrated = HashMap::new();
    if ids.is_empty() {
        return Ok(hydrated);
    }
    let mut missing = Vec::new();
    // Bound both the parallel requests and the work started before the omission
    // limit is checked. The caller restores the original order by recording id.
    for group in ids.chunks(4 * STUB_CHUNK_SIZE) {
        let batches = group.chunks(STUB_CHUNK_SIZE).map(|chunk| async move {
            let mut rows = HashMap::new();
            let omitted = fetch_track_batch(transport, chunk, &mut rows).await?;
            Ok::<_, anyhow::Error>((rows, omitted))
        });
        for (rows, omitted) in futures::future::try_join_all(batches).await? {
            hydrated.extend(rows);
            missing.extend(omitted);
        }
        anyhow::ensure!(
            missing.len() <= MAX_HYDRATION_RETRY_IDS,
            "incomplete soundcloud track hydration"
        );
    }

    if missing.len() > 1 {
        for chunk in std::mem::take(&mut missing).chunks(STUB_CHUNK_SIZE) {
            missing.extend(fetch_track_batch(transport, chunk, &mut hydrated).await?);
        }
    }
    let probes = futures::stream::iter(missing)
        .map(|id| async move {
            // the probes run inside a turn already held, so each is spaced without a slot
            transport.space().await;
            let path = format!("/tracks/{id}");
            let track: WireTrack = match fetch(transport, &path, &[]).await {
                Ok(track) => track,
                Err(error) if error.is::<crate::MissingResource>() => return Ok(None),
                Err(error) => return Err(error.context("cannot verify omitted SoundCloud track")),
            };
            anyhow::ensure!(
                validated_track_id(&track)? == id && !track.needs_hydration(),
                "unexpected hydrated SoundCloud track"
            );
            Ok(Some((id, track)))
        })
        .buffer_unordered(MISSING_STUB_PROBES);
    let found: Vec<_> = probes.try_collect().await?;
    hydrated.extend(found.into_iter().flatten());

    Ok(hydrated)
}

/// Requests one `/tracks?ids=` batch, inserts validated tracks, and returns any omitted ids.
async fn fetch_track_batch(
    transport: &(impl Transport + ?Sized),
    ids: &[u64],
    hydrated: &mut HashMap<u64, WireTrack>,
) -> Result<Vec<u64>> {
    let ids_csv = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let items: Vec<WireTrack> = fetch(transport, "/tracks", &[("ids", ids_csv.as_str())])
        .await
        .context("cannot decode hydrated SoundCloud tracks")?;
    for track in items {
        let id = validated_track_id(&track)?;
        anyhow::ensure!(ids.contains(&id), "unexpected hydrated SoundCloud track");
        if !track.needs_hydration() {
            if let Some(previous) = hydrated.get(&id) {
                anyhow::ensure!(
                    previous.is_playable_public() == track.is_playable_public(),
                    "conflicting SoundCloud track availability"
                );
            } else {
                hydrated.insert(id, track);
            }
        }
    }
    Ok(ids
        .iter()
        .copied()
        .filter(|id| !hydrated.contains_key(id))
        .collect())
}

fn validated_track_id(track: &WireTrack) -> Result<u64> {
    track
        .numeric_id()
        .filter(|_| track.kind.as_deref().is_none_or(|kind| kind == "track"))
        .context("malformed SoundCloud track")
}

async fn fetch<T: DeserializeOwned>(
    transport: &(impl Transport + ?Sized),
    path: &str,
    query: &[(&str, &str)],
) -> Result<T> {
    let value = transport.get_json(path, query).await?;
    serde_json::from_value(value).context("cannot decode SoundCloud response")
}

async fn fetch_collection(
    transport: &(impl Transport + ?Sized),
    path: &str,
    query: &[(&str, &str)],
) -> Result<WireCollection> {
    fetch(transport, path, query).await
}

fn collect_playable_tracks(
    transport: &(impl Transport + ?Sized),
    items: Vec<serde_json::Value>,
) -> Vec<Track> {
    items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<WireTrack>(item).ok())
        .filter_map(|wire| {
            let track = wire.to_track()?;
            remember_track(transport, &wire);
            Some(track)
        })
        .collect()
}

fn remember_track(transport: &(impl Transport + ?Sized), wire: &WireTrack) {
    if let Some(id) = wire.numeric_id()
        && let Some(url) = wire
            .permalink_url
            .as_deref()
            .and_then(links::canonical_track_permalink)
    {
        transport.remember_share_url(ShareKey::Track(id), url);
    }
    if let Some(user) = wire.user.as_ref() {
        remember_user(transport, user);
    }
}

fn remember_user(transport: &(impl Transport + ?Sized), wire: &WireUser) {
    if let Some(id) = wire.numeric_id()
        && let Some(url) = wire
            .permalink_url
            .as_deref()
            .and_then(links::canonical_user_permalink)
    {
        transport.remember_share_url(ShareKey::Artist(id), url);
    }
}

fn remember_likes(
    transport: &(impl Transport + ?Sized),
    wire: &WireUser,
    fallback_id: Option<u64>,
) {
    if let Some(id) = wire.numeric_id().or(fallback_id)
        && let Some(url) = wire
            .permalink_url
            .as_deref()
            .and_then(links::canonical_likes_permalink)
    {
        transport.remember_share_url(ShareKey::Likes(id), url);
    }
    remember_user(transport, wire);
}

fn remember_set(
    transport: &(impl Transport + ?Sized),
    wire: &WireSet,
    fallback_id: Option<u64>,
    is_album: bool,
) {
    if let Some(id) = wire.numeric_id().or(fallback_id)
        && let Some(url) = wire
            .permalink_url
            .as_deref()
            .and_then(links::canonical_set_permalink)
    {
        let key = match is_album {
            true => ShareKey::Album(id),
            false => ShareKey::Playlist(id),
        };
        transport.remember_share_url(key, url);
    }
    if let Some(user) = wire.user.as_ref() {
        remember_user(transport, user);
    }
}

fn parse_numeric_id(raw: &str, kind: &str) -> Result<u64> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid SoundCloud {kind} id");
    }
    let id: u64 = raw
        .parse()
        .with_context(|| format!("invalid SoundCloud {kind} id"))?;
    if id == 0 {
        bail!("invalid SoundCloud {kind} id");
    }
    Ok(id)
}

/// The plain titles an upload may carry its song's under: as written, without a note in
/// brackets at its end, and without its uploader's name ahead of it, as in "ODESZA - Home".
fn song_titles(track: &WireTrack) -> Vec<String> {
    let title = wire::plain(track.title.as_deref().unwrap_or_default());
    let mut titles = vec![wire::bare(&title).to_owned()];
    let unsigned = track
        .user
        .as_ref()
        .and_then(WireUser::display_name)
        .and_then(|name| {
            let rest = title.strip_prefix(&wire::plain(&name))?.trim_start();
            let rest = rest
                .strip_prefix(['-', '\u{2013}', '\u{2014}'])?
                .trim_start();
            (!rest.is_empty()).then(|| wire::bare(rest).to_owned())
        });
    titles.extend(unsigned);
    titles.push(title);
    titles.dedup();
    titles
}

fn parse_album_id(raw: &str) -> Result<AlbumTarget> {
    match raw.strip_prefix(wire::SINGLE_PREFIX) {
        Some(track_id) => Ok(AlbumTarget::Single(parse_numeric_id(track_id, "single")?)),
        None => Ok(AlbumTarget::Set(parse_numeric_id(raw, "album")?)),
    }
}

fn parse_playlist_id(raw: &str) -> Result<PlaylistTarget> {
    match raw.strip_prefix(wire::LIKES_PREFIX) {
        Some(user_id) => Ok(PlaylistTarget::Likes(parse_numeric_id(
            user_id,
            "likes user",
        )?)),
        None => Ok(PlaylistTarget::Set(parse_numeric_id(raw, "playlist")?)),
    }
}

fn empty_found() -> Found {
    Found {
        tracks: Ok(Vec::new()),
        albums: Ok(Vec::new()),
        playlists: Ok(Vec::new()),
        artists: Ok(Vec::new()),
    }
}

fn resolve_or_fail(outcome: Result<Found>) -> Found {
    match outcome {
        Ok(found) => found,
        Err(error) => Found::failed(error),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::anyhow;
    use music::{ReleaseDate, ReleaseType, TrackId};
    use serde_json::{Value, json};

    use super::*;

    type Responder = Box<dyn Fn(&str, &[(&str, &str)]) -> Result<Value> + Send + Sync>;
    type Expander = Box<dyn Fn(Url) -> Result<Url> + Send + Sync>;

    struct StubTransport {
        on_get: Responder,
        on_expand: Expander,
        requests: Mutex<Vec<String>>,
        links: Mutex<ShareUrls>,
        /// How many requests waited for the spacing alone.
        spaced: AtomicUsize,
    }

    impl StubTransport {
        fn new(
            on_get: impl Fn(&str, &[(&str, &str)]) -> Result<Value> + Send + Sync + 'static,
        ) -> Self {
            Self {
                on_get: Box::new(on_get),
                on_expand: Box::new(|url| Err(anyhow!("unexpected expand: {url}"))),
                requests: Mutex::new(Vec::new()),
                links: Mutex::new(ShareUrls::default()),
                spaced: AtomicUsize::new(0),
            }
        }

        fn with_expand(
            mut self,
            on_expand: impl Fn(Url) -> Result<Url> + Send + Sync + 'static,
        ) -> Self {
            self.on_expand = Box::new(on_expand);
            self
        }

        fn recorded(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }

        fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
            self.links.lock().unwrap().lookup(kind, id)
        }
    }

    #[async_trait]
    impl Transport for StubTransport {
        async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
            self.requests.lock().unwrap().push(path.to_owned());
            (self.on_get)(path, query)
        }

        async fn expand_short_url(&self, url: Url) -> Result<Url> {
            (self.on_expand)(url)
        }

        fn remember_share_url(&self, key: ShareKey, url: String) {
            self.links.lock().unwrap().insert(key, url);
        }

        async fn space(&self) {
            self.spaced.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct SlowTransport {
        stalled_path: &'static str,
        inner: StubTransport,
    }

    #[async_trait]
    impl Transport for SlowTransport {
        async fn prepare(&self) -> Result<()> {
            tokio::time::sleep(Duration::from_millis(40)).await;
            Ok(())
        }

        async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
            if path == self.stalled_path {
                std::future::pending::<()>().await;
            }
            self.inner.get_json(path, query).await
        }

        async fn expand_short_url(&self, url: Url) -> Result<Url> {
            self.inner.expand_short_url(url).await
        }

        fn remember_share_url(&self, key: ShareKey, url: String) {
            self.inner.remember_share_url(key, url);
        }
    }

    fn clear_track(id: u64, title: &str, user_id: u64, username: &str) -> Value {
        json!({
            "kind": "track",
            "id": id,
            "title": title,
            "duration": 180_000,
            "full_duration": 180_000,
            "artwork_url": format!("https://i1.sndcdn.com/artworks-{id}-large.jpg"),
            "public": true,
            "sharing": "public",
            "state": "finished",
            "streamable": true,
            "policy": "ALLOW",
            "user": {
                "kind": "user",
                "id": user_id,
                "username": username,
                "avatar_url": format!("https://i1.sndcdn.com/avatars-{user_id}-large.jpg")
            },
            "media": {
                "transcodings": [
                    {
                        "url": format!("https://api-v2.soundcloud.com/media/soundcloud:tracks:{id}/a/stream/hls"),
                        "preset": "aac_160k",
                        "snipped": false,
                        "format": {
                            "protocol": "hls",
                            "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""
                        }
                    }
                ]
            }
        })
    }

    fn preview_track(id: u64, title: &str) -> Value {
        json!({
            "kind": "track",
            "id": id,
            "title": title,
            "duration": 30_000,
            "full_duration": 210_000,
            "public": true,
            "sharing": "public",
            "streamable": true,
            "policy": "SNIP",
            "media": {
                "transcodings": [
                    {
                        "url": format!("https://api-v2.soundcloud.com/media/soundcloud:tracks:{id}/p/preview/hls"),
                        "snipped": true,
                        "format": { "protocol": "hls", "mime_type": "audio/mpeg" }
                    }
                ]
            }
        })
    }

    fn encrypted_track(id: u64, title: &str) -> Value {
        json!({
            "kind": "track",
            "id": id,
            "title": title,
            "duration": 200_000,
            "full_duration": 200_000,
            "public": true,
            "sharing": "public",
            "streamable": true,
            "policy": "ALLOW",
            "media": {
                "transcodings": [
                    {
                        "url": format!("https://api-v2.soundcloud.com/media/soundcloud:tracks:{id}/e/stream/hls"),
                        "snipped": false,
                        "format": { "protocol": "cbc-encrypted-hls", "mime_type": "audio/mp4" }
                    }
                ]
            }
        })
    }

    fn private_track(id: u64, title: &str) -> Value {
        let mut track = clear_track(id, title, 183, "Forss");
        track["sharing"] = json!("private");
        track["public"] = json!(false);
        track
    }

    #[tokio::test]
    async fn search_keeps_category_failures_independent_and_filters_tracks() {
        let transport = StubTransport::new(|path, _| match path {
            "/search/tracks" => Ok(json!({
                "collection": [
                    clear_track(10, "Playable", 183, "Forss"),
                    preview_track(11, "Preview"),
                    encrypted_track(12, "Encrypted"),
                    private_track(13, "Private")
                ]
            })),
            "/search/albums" => Err(anyhow!("albums upstream 500")),
            "/search/playlists_without_albums" => Ok(json!({
                "collection": [
                    {
                        "kind": "playlist",
                        "id": 900,
                        "title": "Public Mix",
                        "public": true,
                        "sharing": "public",
                        "track_count": 4,
                        "user": { "id": 183, "username": "Forss" },
                        "tracks": []
                    }
                ]
            })),
            "/search/users" => Ok(json!({
                "collection": [
                    {
                        "kind": "user",
                        "id": 183,
                        "username": "Forss",
                        "avatar_url": "https://i1.sndcdn.com/avatars-183-large.jpg"
                    }
                ]
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let found = search(&transport, "forss").await;
        let tracks = found.tracks.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].id,
            Some(TrackId::outside(music::SOUNDCLOUD, "10"))
        );
        assert!(found.albums.is_err());
        let playlists = found.playlists.unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].id, ItemId::soundcloud("900"));
        let artists = found.artists.unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].id, ItemId::soundcloud("183"));
    }

    #[tokio::test]
    async fn search_resolves_public_urls_short_links_and_synthetic_likes_playlists() {
        let transport = StubTransport::new(|path, query| {
            assert_eq!(path, "/resolve");
            let url = query
                .iter()
                .find(|(k, _)| *k == "url")
                .map(|(_, v)| *v)
                .unwrap_or_default();
            match url {
                "https://soundcloud.com/forss" => Ok(json!({
                    "kind": "user",
                    "id": 183,
                    "username": "Forss",
                    "likes_count": 42,
                    "avatar_url": "https://i1.sndcdn.com/avatars-183-large.jpg"
                })),
                "https://soundcloud.com/forss/soulhack" => {
                    Ok(clear_track(291, "Soulhack", 183, "Forss"))
                }
                "https://soundcloud.com/forss/sets/ecclesia" => Ok(json!({
                    "kind": "playlist",
                    "id": 1815863,
                    "title": "Ecclesia",
                    "is_album": true,
                    "set_type": "album",
                    "public": true,
                    "sharing": "public",
                    "release_date": "2012-06-12T00:00:00Z",
                    "user": { "id": 183, "username": "Forss" },
                    "tracks": []
                })),
                other => Err(anyhow!("unexpected resolve url: {other}")),
            }
        })
        .with_expand(|url| {
            assert_eq!(url.as_str(), "https://on.soundcloud.com/likes-short");
            Ok(Url::parse("https://soundcloud.com/forss/likes?si=xyz").unwrap())
        });

        let likes_found = search(&transport, "https://on.soundcloud.com/likes-short").await;
        let likes_playlists = likes_found.playlists.unwrap();
        assert_eq!(likes_playlists.len(), 1);
        assert_eq!(likes_playlists[0].id, ItemId::soundcloud("likes:183"));
        assert_eq!(likes_playlists[0].track_count, 42);
        assert!(likes_found.tracks.unwrap().is_empty());

        let track_found = search(&transport, "https://soundcloud.com/forss/soulhack?si=1").await;
        assert_eq!(
            track_found.tracks.unwrap()[0].id,
            Some(TrackId::outside(music::SOUNDCLOUD, "291"))
        );

        let album_found = search(&transport, "soundcloud.com/forss/sets/ecclesia").await;
        let albums = album_found.albums.unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].id, ItemId::soundcloud("1815863"));
        assert_eq!(albums[0].release_type, ReleaseType::Album);

        // Private share link must not even reach `/resolve`.
        let before = transport.recorded().len();
        let private_found =
            search(&transport, "https://soundcloud.com/forss/secret/s-tok123").await;
        assert!(private_found.tracks.unwrap().is_empty());
        assert_eq!(transport.recorded().len(), before);
    }

    #[tokio::test]
    async fn short_link_expanding_off_soundcloud_is_rejected() {
        let transport = StubTransport::new(|_, _| Err(anyhow!("should not call api")))
            .with_expand(|_| Ok(Url::parse("https://evil.example/forss").unwrap()));

        let found = search(&transport, "https://on.soundcloud.com/bad").await;
        assert!(found.is_failed());
        assert!(transport.recorded().is_empty());
    }

    #[tokio::test]
    async fn artist_merges_and_deduplicates_tracks_and_credits_albums() {
        let transport = StubTransport::new(|path, _| match path {
            "/users/183" => Ok(json!({
                "id": 183,
                "username": "Forss",
                "description": "Electronic musician",
                "followers_count": 132_109,
                "avatar_url": "https://i1.sndcdn.com/avatars-183-large.jpg",
                "visuals": {
                    "enabled": true,
                    "visuals": [{ "visual_url": "https://i1.sndcdn.com/visuals-183-original.jpg" }]
                }
            })),
            "/users/183/toptracks" => Ok(json!({
                "collection": [
                    clear_track(291, "Soulhack", 183, "Forss"),
                    preview_track(999, "Snipped Hit")
                ]
            })),
            "/users/183/tracks" => Ok(json!({
                "collection": [
                    clear_track(291, "Soulhack", 183, "Forss"),
                    clear_track(290, "City Ports", 183, "Forss")
                ]
            })),
            "/users/183/albums" => Ok(json!({
                "collection": [
                    {
                        "id": 18,
                        "title": "Soulhack",
                        "is_album": true,
                        "set_type": "ep",
                        "public": true,
                        "sharing": "public",
                        "release_date": "2003-06-02T00:00:00Z",
                        "tracks": []
                    }
                ]
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = artist(&transport, "183").await.unwrap();
        assert_eq!(detail.name, "Forss");
        assert_eq!(detail.followers, Some(132_109));
        assert_eq!(
            detail.banner.as_deref(),
            Some("https://i1.sndcdn.com/visuals-183-original.jpg")
        );
        let ids: Vec<TrackId> = detail.top_tracks.into_iter().filter_map(|t| t.id).collect();
        assert_eq!(
            ids,
            vec![
                TrackId::outside(music::SOUNDCLOUD, "291"),
                TrackId::outside(music::SOUNDCLOUD, "290"),
            ]
        );
        assert_eq!(detail.albums.len(), 1);
        assert_eq!(detail.albums[0].id, ItemId::soundcloud("18"));
        assert_eq!(detail.albums[0].artists, "Forss");
        assert_eq!(detail.albums[0].release_type, ReleaseType::Ep);
        assert_eq!(
            detail.albums[0].artist_refs[0].id,
            Some(ItemId::soundcloud("183"))
        );
    }

    fn public_set(id: u64, title: &str, set_type: &str) -> Value {
        json!({
            "id": id,
            "title": title,
            "is_album": !set_type.is_empty(),
            "set_type": set_type,
            "public": true,
            "sharing": "public",
            "track_count": 3,
            "user": { "id": 183, "username": "Forss" },
            "tracks": []
        })
    }

    #[tokio::test]
    async fn artist_playlists_read_on_and_keep_what_earlier_pages_found() {
        const NEXT: &str =
            "https://api-v2.soundcloud.com/users/183/playlists_without_albums?offset=50&limit=50";
        let transport = StubTransport::new(|path, query| match path {
            "/users/183/playlists_without_albums" => {
                assert!(query.contains(&("linked_partitioning", "1")));
                Ok(json!({
                    "collection": [public_set(2050462, "Ecclesia Inspiration", "")],
                    "next_href": NEXT
                }))
            }
            NEXT => Err(anyhow!("soundcloud returned 503")),
            other => Err(anyhow!("unexpected path: {other}")),
        });
        let catalogue = artist_catalogue(&transport, "183").await.unwrap();
        let names: Vec<&str> = catalogue
            .playlists
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, ["Ecclesia Inspiration"]);
        assert_eq!(catalogue.playlists[0].id, ItemId::soundcloud("2050462"));
        assert!(catalogue.albums.is_empty() && catalogue.top_tracks.is_empty());

        let refused = StubTransport::new(|_, _| Err(anyhow!("soundcloud returned 503")));
        assert!(artist_catalogue(&refused, "183").await.is_err());
        assert!(artist_catalogue(&refused, "not-a-number").await.is_err());
    }

    #[tokio::test]
    async fn releases_follow_the_sets_cursor_then_list_loose_uploads_as_singles() {
        const NEXT: &str = "https://api-v2.soundcloud.com/users/183/albums?offset=50&limit=50";
        const TRACKS_NEXT: &str = "https://api-v2.soundcloud.com/users/183/tracks?offset=50";
        const AWAY: &str = "https://example.com/users/183/tracks?offset=100";
        let transport = Arc::new(StubTransport::new(|path, query| match path {
            "/users/183/albums" => {
                assert!(query.contains(&("linked_partitioning", "1")));
                assert!(!query.iter().any(|(key, _)| *key == "offset"));
                Ok(json!({
                    "collection": [public_set(18, "Soulhack", "single")],
                    "next_href": NEXT
                }))
            }
            NEXT => {
                let mut set = public_set(19, "Ecclesia", "album");
                set["tracks"] =
                    json!([{ "id": 401 }, clear_track(402, "Flickermood", 183, "Forss")]);
                Ok(json!({ "collection": [set], "next_href": null }))
            }
            "/users/183/tracks" => {
                let mut renamed = clear_track(404, "Night Moves", 183, "Forss");
                renamed["publisher_metadata"] = json!({ "album_title": "ecclesia" });
                Ok(json!({
                    "collection": [
                        // the very track a set lists by its id alone
                        clear_track(401, "Anything", 183, "Forss"),
                        // uploaded again with an old note after its title
                        clear_track(403, "Flickermood (NOW on iTunes)", 183, "Forss"),
                        // uploaded again naming its set as its release
                        renamed,
                        clear_track(405, "Loose", 183, "Forss"),
                    ],
                    "next_href": TRACKS_NEXT
                }))
            }
            TRACKS_NEXT => Ok(json!({
                "collection": [clear_track(406, "Later", 183, "Forss")],
                "next_href": AWAY
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        }));
        let mut pages = release_pages(transport.clone(), 183);
        // nothing is asked before the first page is awaited
        assert!(transport.recorded().is_empty());
        let first = pages.next().await.unwrap().unwrap();
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].release_type, ReleaseType::Single);
        assert_eq!(
            first.items[0].artist_refs[0].id,
            Some(ItemId::soundcloud("183"))
        );
        // the page that ends the sets carries the first singles along
        let second = pages.next().await.unwrap().unwrap();
        let ids: Vec<_> = second.items.iter().map(|album| album.id.clone()).collect();
        assert_eq!(
            ids,
            [ItemId::soundcloud("19"), ItemId::soundcloud("tracks:405")]
        );
        let single = &second.items[1];
        assert_eq!(single.release_type, ReleaseType::Single);
        assert_eq!((single.name.as_str(), single.track_count), ("Loose", 1));
        let third = pages.next().await.unwrap().unwrap();
        assert_eq!(third.items[0].id, ItemId::soundcloud("tracks:406"));
        // a cursor that leaves SoundCloud's api ends the listing
        assert!(pages.next().await.is_none());
        assert_eq!(transport.recorded().len(), 4);
    }

    #[test]
    fn a_song_uploaded_again_stays_out_of_the_singles_but_a_remix_of_it_does_not() {
        let upload = |id: u64, title: &str| {
            serde_json::from_value::<WireTrack>(clear_track(id, title, 183, "Forss")).unwrap()
        };
        let mut set: WireSet = serde_json::from_value(public_set(18, "Soulhack", "album")).unwrap();
        set.tracks = Some(vec![upload(1, "Flickermood")]);
        let mut shelved = Shelved::default();
        shelved.hold(&set);

        assert!(shelved.holds(&upload(1, "Renamed")));
        assert!(shelved.holds(&upload(2, "flickermood")));
        assert!(shelved.holds(&upload(3, "Forss - Flickermood")));
        assert!(shelved.holds(&upload(4, "Forss \u{2013} Flickermood [FREE DOWNLOAD]")));
        assert!(!shelved.holds(&upload(5, "Flickermood (Slope Remix)")));
        assert!(!shelved.holds(&upload(6, "Forss - Flickermood (Live)")));
        assert!(!shelved.holds(&upload(7, "Forssa - Flickermood")));

        // the newest upload of a loose song stands for it
        assert!(!shelved.holds(&upload(8, "Forss - Home")));
        shelved.list(&upload(8, "Forss - Home"));
        assert!(shelved.holds(&upload(9, "Home")));

        // a note that is not promotion names a version of its own
        assert!(!shelved.holds(&upload(10, "Flickermood (Demo)")));
        assert!(!shelved.holds(&upload(11, "Flickermood (Piano)")));
    }

    #[test]
    fn a_release_named_by_an_upload_keeps_it_out_only_as_the_song_itself() {
        let naming = |id: u64, title: &str, album: &str| {
            let mut track = clear_track(id, title, 183, "Forss");
            track["publisher_metadata"] = json!({ "album_title": album });
            serde_json::from_value::<WireTrack>(track).unwrap()
        };
        let mut set: WireSet = serde_json::from_value(public_set(18, "Soulhack", "album")).unwrap();
        let prefixed = clear_track(1, "Forss - Home", 183, "Forss");
        set.tracks = Some(vec![serde_json::from_value(prefixed).unwrap()]);
        let mut shelved = Shelved::default();
        shelved.hold(&set);

        assert!(shelved.holds(&naming(2, "Anything", "Soulhack")));
        assert!(!shelved.holds(&naming(3, "Anything (Slope Remix)", "Soulhack")));
        assert!(!shelved.holds(&naming(7, "Anything (Demo)", "Soulhack")));
        // a set's song named with its uploader ahead matches an upload named without
        assert!(shelved.holds(&naming(4, "Home", "Elsewhere")));
        // two uploads naming a release the artist has no set for are still one song
        let first = naming(5, "Kosmos", "Elsewhere");
        assert!(!shelved.holds(&first));
        shelved.list(&first);
        assert!(shelved.holds(&naming(6, "Kosmos", "Elsewhere")));
    }

    #[tokio::test]
    async fn a_set_that_does_not_show_keeps_none_of_its_songs_out_of_the_singles() {
        let transport = Arc::new(StubTransport::new(|path, _| match path {
            "/users/183/albums" => {
                let mut hidden = public_set(18, "Soulhack", "album");
                hidden["public"] = json!(false);
                hidden["sharing"] = json!("private");
                hidden["tracks"] = json!([clear_track(1, "Home", 183, "Forss")]);
                Ok(json!({ "collection": [hidden], "next_href": null }))
            }
            "/users/183/tracks" => Ok(json!({
                "collection": [clear_track(2, "Home", 183, "Forss")],
                "next_href": null
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        }));
        let mut pages = release_pages(transport, 183);
        let first = pages.next().await.unwrap().unwrap();
        let ids: Vec<_> = first.items.iter().map(|album| album.id.clone()).collect();
        assert_eq!(ids, [ItemId::soundcloud("tracks:2")]);
    }

    #[tokio::test]
    async fn the_singles_are_read_after_as_many_pages_of_sets_as_are_read() {
        const NEXT: &str = "https://api-v2.soundcloud.com/users/183/albums?offset=50&limit=50";
        let transport = Arc::new(StubTransport::new(|path, _| match path {
            "/users/183/albums" | NEXT => Ok(json!({
                "collection": [public_set(18, "Soulhack", "album")],
                "next_href": NEXT
            })),
            "/users/183/tracks" => Ok(json!({
                "collection": [clear_track(405, "Loose", 183, "Forss")],
                "next_href": null
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        }));
        let pages: Vec<_> = release_pages(transport.clone(), 183)
            .map(|page| page.unwrap())
            .collect()
            .await;
        assert_eq!(pages.len(), ARTIST_RELEASE_PAGES);
        let last = pages.last().unwrap();
        assert_eq!(
            last.items.last().unwrap().id,
            ItemId::soundcloud("tracks:405")
        );
        assert_eq!(transport.recorded().len(), ARTIST_RELEASE_PAGES + 1);
    }

    #[tokio::test]
    async fn sets_read_stand_when_the_singles_fail_and_the_next_read_asks_again() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tries = attempts.clone();
        let transport = Arc::new(StubTransport::new(move |path, _| match path {
            "/users/183/albums" => Ok(json!({
                "collection": [public_set(18, "Soulhack", "album")],
                "next_href": null
            })),
            "/users/183/tracks" => match tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Err(anyhow!("soundcloud returned 503")),
                _ => Ok(json!({
                    "collection": [clear_track(405, "Loose", 183, "Forss")],
                    "next_href": null
                })),
            },
            other => Err(anyhow!("unexpected path: {other}")),
        }));
        let mut pages = release_pages(transport, 183);
        let first = pages.next().await.unwrap().unwrap();
        assert_eq!(first.items[0].id, ItemId::soundcloud("18"));
        let second = pages.next().await.unwrap().unwrap();
        assert_eq!(second.items[0].id, ItemId::soundcloud("tracks:405"));
        assert!(pages.next().await.is_none());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_broken_release_page_ends_the_listing_with_its_error() {
        let transport = Arc::new(StubTransport::new(|_, _| {
            Err(anyhow!("soundcloud returned 503"))
        }));
        let mut pages = release_pages(transport, 183);
        assert!(pages.next().await.unwrap().is_err());
        assert!(pages.next().await.is_none());
    }

    #[tokio::test]
    async fn a_single_opens_as_a_release_holding_its_track() {
        let transport = StubTransport::new(|path, _| match path {
            "/tracks/405" => {
                let mut track = clear_track(405, "Loose", 183, "Forss");
                track["permalink_url"] = json!("https://soundcloud.com/forss/loose");
                track["publisher_metadata"] = json!({ "album_title": "Somewhere Else" });
                Ok(track)
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });
        let detail = album(&transport, "tracks:405").await.unwrap();
        assert_eq!(detail.album.id, ItemId::soundcloud("tracks:405"));
        assert_eq!(detail.album.release_type, ReleaseType::Single);
        let [track] = detail.tracks.as_slice() else {
            panic!("a single holds one track");
        };
        assert_eq!(&*track.album, "Loose");
        assert_eq!(track.album_id, Some(ItemId::soundcloud("tracks:405")));
        assert_eq!(track.track_number, 1);
        // a single shares its track's page
        assert_eq!(
            transport
                .share_url(MediaKind::Album, "tracks:405")
                .as_deref(),
            Some("https://soundcloud.com/forss/loose")
        );

        assert!(album(&transport, "tracks:0").await.is_err());
        assert!(album(&transport, "tracks:abc").await.is_err());
    }

    #[tokio::test]
    async fn reading_a_track_notes_its_page() {
        let mut full = clear_track(293, "Flickermood", 183, "Forss");
        full["description"] = json!("From the Soulhack album");
        full["tag_list"] = json!("downtempo \"deep house\"");
        full["comment_count"] = json!(403);
        full["waveform_url"] = json!("https://wave.sndcdn.com/cWHNerOLlkUq_m.json");
        let noted = Noted::of(&serde_json::from_value::<WireTrack>(full).unwrap());
        let expected = music::SongNotes {
            description: Some("From the Soulhack album".to_owned()),
            tags: vec!["downtempo".to_owned(), "deep house".to_owned()],
            comments: Some(403),
        };
        assert_eq!(noted.notes(), &expected);
        assert!(noted.has_waveform());
    }

    #[tokio::test]
    async fn artist_fails_rather_than_showing_a_failed_section_as_empty() {
        let respond = |failing: &'static [&'static str]| {
            StubTransport::new(move |path, _| match path {
                _ if failing.contains(&path) => Err(anyhow!("soundcloud returned 503")),
                "/users/183" => Ok(json!({ "id": 183, "username": "Forss" })),
                "/users/183/toptracks" | "/users/183/tracks" => Ok(json!({
                    "collection": [clear_track(291, "Soulhack", 183, "Forss")]
                })),
                "/users/183/albums" => Ok(json!({ "collection": [] })),
                other => Err(anyhow!("unexpected path: {other}")),
            })
        };
        let one = artist(&respond(&["/users/183/toptracks"]), "183").await;
        assert_eq!(one.unwrap().top_tracks.len(), 1);
        let both = respond(&["/users/183/toptracks", "/users/183/tracks"]);
        assert!(artist(&both, "183").await.is_err());
        assert!(
            artist(&respond(&["/users/183/albums"]), "183")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn album_hydrates_stubs_in_order_and_applies_album_provenance() {
        let transport = StubTransport::new(|path, query| match path {
            "/playlists/18" => Ok(json!({
                "id": 18,
                "title": "Soulhack",
                "is_album": true,
                "set_type": "album",
                "public": true,
                "sharing": "public",
                "release_date": "2003-06-02T00:00:00Z",
                "artwork_url": "https://i1.sndcdn.com/artworks-18-large.jpg",
                "user": { "id": 183, "username": "Forss" },
                "tracks": [
                    clear_track(1, "First", 183, "Forss"),
                    { "id": 2, "kind": "track", "policy": "ALLOW" },
                    { "id": 2, "kind": "track", "policy": "SNIP" },
                    { "id": 3, "kind": "track", "policy": "SNIP" },
                    { "id": 4, "kind": "track", "policy": "ALLOW" },
                    { "id": 5, "kind": "track", "policy": "ALLOW" }
                ]
            })),
            "/tracks" => {
                // Stub 3 (`SNIP`) must not even be requested for hydration.
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                assert_eq!(ids, "2,4,5");
                // Return out of order to prove catalog preserves the set's original order.
                Ok(json!([
                    encrypted_track(4, "Encrypted"),
                    clear_track(5, "Last", 183, "Forss"),
                    clear_track(2, "Second", 183, "Forss")
                ]))
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = album(&transport, "18").await.unwrap();
        assert_eq!(detail.album.id, ItemId::soundcloud("18"));
        assert_eq!(detail.album.track_count, 3);
        let names: Vec<&str> = detail.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["First", "Second", "Last"]);
        let numbers: Vec<u32> = detail.tracks.iter().map(|t| t.track_number).collect();
        assert_eq!(numbers, [1, 2, 6]);
        assert_eq!(detail.tracks[1].album_id, Some(ItemId::soundcloud("18")));
        assert_eq!(&*detail.tracks[1].album, "Soulhack");
        assert_eq!(&*detail.tracks[1].album_artist, "Forss");
        assert_eq!(
            detail.tracks[1].release_date,
            ReleaseDate::from_parts(2003, 6, 2)
        );
    }

    #[tokio::test]
    async fn playlist_rejects_private_sets_and_bounds_long_stub_hydration() {
        let private_transport = StubTransport::new(|_, _| {
            Ok(json!({
                "id": 77,
                "title": "Secret Set",
                "public": false,
                "sharing": "private",
                "tracks": []
            }))
        });
        assert!(playlist(&private_transport, "77").await.is_err());

        // The final batch used to disappear after the first twenty requests.
        let stubs: Vec<Value> = (1..=1_050u64)
            .map(|id| json!({ "id": id, "kind": "track", "policy": "ALLOW" }))
            .collect();
        let long_transport = StubTransport::new(move |path, query| match path {
            "/playlists/500" => Ok(json!({
                "id": 500,
                "title": "Very Long Set",
                "public": true,
                "sharing": "public",
                "tracks": stubs
            })),
            "/tracks" => {
                let ids: Vec<u64> = query
                    .iter()
                    .find(|(k, _)| *k == "ids")
                    .unwrap()
                    .1
                    .split(',')
                    .map(|part| part.parse().unwrap())
                    .collect();
                assert!(ids.len() <= STUB_CHUNK_SIZE);
                Ok(Value::Array(
                    ids.into_iter()
                        .map(|id| clear_track(id, &format!("Track {id}"), 183, "Forss"))
                        .collect(),
                ))
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = playlist(&long_transport, "500").await.unwrap();
        let hydrate_calls = long_transport
            .recorded()
            .into_iter()
            .filter(|path| path == "/tracks")
            .count();
        assert_eq!(hydrate_calls, 21);
        assert_eq!(detail.tracks.len(), 1_050);
        assert_eq!(
            detail.tracks.first().unwrap().id,
            Some(TrackId::outside(music::SOUNDCLOUD, "1"))
        );
        assert_eq!(
            detail.tracks.last().unwrap().id,
            Some(TrackId::outside(music::SOUNDCLOUD, "1050"))
        );
    }

    #[tokio::test]
    async fn imports_refuse_ambiguous_availability_and_missing_like_payloads() {
        let transport = StubTransport::new(|_, _| {
            Ok(json!([
                {"id":10, "sharing":"private"}, clear_track(10, "Ten", 183, "Forss")
            ]))
        });
        assert!(
            fetch_track_batch(&transport, &[10], &mut HashMap::new())
                .await
                .is_err()
        );
        assert!(
            serde_json::from_value::<WireLikeEntry>(json!({"created_at":"2024-01-02"})).is_err()
        );
        assert!(
            serde_json::from_value::<WireLikeEntry>(json!({"track":null}))
                .unwrap()
                .track
                .is_none()
        );
    }

    #[tokio::test]
    async fn likes_playlist_paginates_with_bounds_preserves_order_and_guards_next_href() {
        let transport = StubTransport::new(|path, _| match path {
            "/users/183" => Ok(json!({
                "id": 183,
                "username": "Forss",
                "avatar_url": "https://i1.sndcdn.com/avatars-183-large.jpg"
            })),
            "/users/183/track_likes" => Ok(json!({
                "collection": [
                    {
                        "created_at": "2024-01-02T00:00:00Z",
                        "track": clear_track(100, "Newest", 10, "Artist A")
                    },
                    {
                        "created_at": "2024-01-01T00:00:00Z",
                        "track": preview_track(101, "Snipped")
                    }
                ],
                "next_href": "https://api-v2.soundcloud.com/users/183/track_likes?offset=page2&limit=200"
            })),
            "https://api-v2.soundcloud.com/users/183/track_likes?offset=page2&limit=200" => {
                Ok(json!({
                    "collection": [
                        {
                            "created_at": "2023-12-31T00:00:00Z",
                            "track": clear_track(102, "Older", 11, "Artist B")
                        },
                        {
                            "created_at": "2023-12-30T00:00:00Z",
                            "track": clear_track(100, "Duplicate Across Page", 10, "Artist A")
                        }
                    ],
                    "next_href": null
                }))
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = playlist(&transport, "likes:183").await.unwrap();
        assert_eq!(detail.playlist.id, ItemId::soundcloud("likes:183"));
        assert_eq!(detail.playlist.owner, "Forss");
        assert_eq!(detail.playlist.owner_id, "183");
        assert!(detail.playlist.read_only);
        assert_eq!(detail.playlist.track_count, 2);
        let ids: Vec<TrackId> = detail.tracks.iter().filter_map(|t| t.id.clone()).collect();
        assert_eq!(
            ids,
            vec![
                TrackId::outside(music::SOUNDCLOUD, "100"),
                TrackId::outside(music::SOUNDCLOUD, "102"),
            ]
        );
        assert!(detail.tracks[0].added_at.is_some());
    }

    #[tokio::test]
    async fn imports_follow_uploads_past_the_preview_and_likes_past_sparse_pages() {
        let transport = StubTransport::new(|path, _| match path {
            "/users/183/tracks" => Ok(json!({
                "collection": (1..=50).map(|i| clear_track(i, "Song", 183, "Artist")).collect::<Vec<_>>(),
                "next_href": "https://api-v2.soundcloud.com/users/183/tracks?offset=50"
            })),
            "https://api-v2.soundcloud.com/users/183/tracks?offset=50" => Ok(json!({
                "collection": [clear_track(50, "Duplicate", 183, "Artist"), clear_track(51, "Last", 183, "Artist")]
            })),
            _ => {
                let offset = path
                    .split_once("?offset=")
                    .map_or(0, |(_, n)| n.parse::<u32>().unwrap());
                if offset == 33 {
                    return Ok(
                        json!({"collection": [{"track": clear_track(80, "Older", 11, "Artist")}]}),
                    );
                }
                Ok(
                    json!({"collection": [], "next_href": format!("https://api-v2.soundcloud.com/users/183/track_likes?offset={}",offset+1)}),
                )
            }
        });
        let uploads = user_tracks(&transport, 183, Feed::Uploads).await.unwrap();
        assert_eq!(uploads.len(), 51);
        assert_eq!(uploads[50].name, "Last");
        let likes = user_tracks(&transport, 183, Feed::Likes).await.unwrap();
        assert_eq!(likes[0].name, "Older");
    }

    #[tokio::test]
    async fn a_like_gone_on_lookup_keeps_its_place_in_an_import_read() {
        let transport = StubTransport::new(|path, _| match path {
            "/users/183" => Ok(json!({ "id": 183, "username": "Forss" })),
            "/users/183/track_likes" => Ok(json!({
                "collection": [
                    {"track": clear_track(100, "First", 10, "Artist")},
                    {"track": { "id": 101, "kind": "track", "policy": "ALLOW" }},
                    {"track": clear_track(102, "Last", 10, "Artist")}
                ]
            })),
            "/tracks" => Ok(json!([])),
            "/tracks/101" => Err(crate::MissingResource.into()),
            other => Err(anyhow!("unexpected path: {other}")),
        });
        let detail = whole_playlist(&transport, "likes:183").await.unwrap();
        // with no stated length, the gone row still counts, so the read is not taken as whole
        // with a song short
        assert_eq!(detail.playlist.track_count, 3);
        let rows: Vec<(Option<TrackId>, bool)> = detail
            .tracks
            .iter()
            .map(|track| (track.id.clone(), track.playable))
            .collect();
        assert_eq!(
            rows,
            [
                (Some(TrackId::outside(music::SOUNDCLOUD, "100")), true),
                (Some(TrackId::outside(music::SOUNDCLOUD, "101")), false),
                (Some(TrackId::outside(music::SOUNDCLOUD, "102")), true),
            ]
        );
        // the listener's own view of the likes still leaves it out
        let playable = user_tracks(&transport, 183, Feed::Likes).await.unwrap();
        assert_eq!(playable.len(), 2);
    }

    #[tokio::test]
    async fn likes_past_a_playlist_capacity_open_in_full() {
        const PAGES: u64 = 26;
        let transport = StubTransport::new(|path, _| {
            let page = path
                .split_once("?offset=")
                .map_or(0, |(_, n)| n.parse::<u64>().unwrap());
            let first = page * 200 + 1;
            let mut body = json!({
                "collection": (first..first + 200)
                    .map(|id| json!({"track": clear_track(id, "Song", 11, "Artist")}))
                    .collect::<Vec<_>>(),
            });
            if page + 1 < PAGES {
                body["next_href"] = json!(format!(
                    "https://api-v2.soundcloud.com/users/183/track_likes?offset={}",
                    page + 1
                ));
            }
            Ok(body)
        });
        let likes = user_tracks(&transport, 183, Feed::Likes).await.unwrap();
        assert_eq!(likes.len() as u64, PAGES * 200);
    }

    #[tokio::test]
    async fn broken_cursors_never_return_a_partial_import() {
        for href in [
            "https://evil.example/users/183/track_likes",
            "https://api-v2.soundcloud.com/users/183/track_likes?offset=loop",
        ] {
            let transport = StubTransport::new(move |_, _| {
                Ok(json!({
                    "collection": [{"track": clear_track(1, "First", 183, "Artist")}], "next_href": href
                }))
            });
            assert!(user_tracks(&transport, 183, Feed::Likes).await.is_err());
            assert!(transport.recorded().len() <= 2);
        }
    }

    #[tokio::test]
    async fn related_filters_unplayable_and_excludes_seed_track() {
        let transport = StubTransport::new(|path, _| {
            assert_eq!(path, "/tracks/50/related");
            Ok(json!({
                "collection": [
                    clear_track(50, "Seed Echo", 183, "Forss"),
                    clear_track(51, "Neighbor", 184, "Peer"),
                    encrypted_track(52, "DRM Only"),
                    clear_track(51, "Duplicate Neighbor", 184, "Peer")
                ]
            }))
        });

        let tracks = related(&transport, "50").await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].id,
            Some(TrackId::outside(music::SOUNDCLOUD, "51"))
        );
    }

    #[tokio::test]
    async fn track_loads_playable_recording_and_rejects_unplayable_or_mismatched() {
        let transport = StubTransport::new(|path, _| match path {
            "/tracks/291" => Ok(clear_track(291, "Soulhack", 183, "Forss")),
            "/tracks/292" => Ok(preview_track(292, "Preview")),
            "/tracks/293" => Ok(clear_track(999, "Wrong Id", 183, "Forss")),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let loaded = track(&transport, "291").await.unwrap();
        assert_eq!(loaded.id, Some(TrackId::outside(music::SOUNDCLOUD, "291")));
        assert_eq!(loaded.name, "Soulhack");
        assert!(track(&transport, "292").await.is_err());
        assert!(track(&transport, "293").await.is_err());
    }

    #[tokio::test]
    async fn rejects_malformed_ids_before_touching_transport() {
        let transport = StubTransport::new(|path, _| Err(anyhow!("unexpected call: {path}")));
        for bad in [
            "",
            "0",
            "0123",
            "abc",
            "123/../../x",
            "123?foo=1",
            "likes:183",
        ] {
            assert!(track(&transport, bad).await.is_err(), "track({bad:?})");
            assert!(artist(&transport, bad).await.is_err(), "artist({bad:?})");
            assert!(album(&transport, bad).await.is_err(), "album({bad:?})");
            assert!(related(&transport, bad).await.is_err(), "related({bad:?})");
        }
        for bad in [
            "",
            "0",
            "likes:",
            "likes:0",
            "likes:012",
            "likes:abc",
            "12/34",
        ] {
            assert!(
                playlist(&transport, bad).await.is_err(),
                "playlist({bad:?})"
            );
        }
        assert!(transport.recorded().is_empty());
    }

    #[tokio::test]
    async fn share_urls_record_validated_links_across_search_resolve_and_detail_without_collisions()
    {
        // A fresh client never guesses a SoundCloud URL for an unseen id.
        let client = Client::new();
        assert_eq!(client.share_url(MediaKind::Track, "183"), None);
        assert_eq!(client.share_url(MediaKind::Playlist, "likes:183"), None);

        let transport = StubTransport::new(|path, query| match path {
            "/search/tracks" => {
                let mut valid = clear_track(183, "Same Id Track", 183, "Forss");
                valid["permalink_url"] = json!("https://www.soundcloud.com/forss/same-id-track");
                valid["user"]["permalink_url"] = json!("https://soundcloud.com/forss");

                let mut untrusted = clear_track(184, "Untrusted Link", 184, "Other");
                untrusted["permalink_url"] = json!("https://soundcloud.com/other/secret/s-tok123");
                untrusted["user"]["permalink_url"] = json!("https://evil.example/other");

                let mut preview = preview_track(185, "Preview Track");
                preview["permalink_url"] = json!("https://soundcloud.com/forss/preview");

                Ok(json!({ "collection": [valid, untrusted, preview] }))
            }
            "/search/albums" => Ok(json!({
                "collection": [{
                    "kind": "playlist",
                    "id": 183,
                    "title": "Same Id Album",
                    "permalink_url": "https://m.soundcloud.com/forss/sets/same-id-album/",
                    "is_album": true,
                    "set_type": "album",
                    "public": true,
                    "sharing": "public",
                    "tracks": []
                }]
            })),
            "/search/playlists_without_albums" => Ok(json!({
                "collection": [{
                    "kind": "playlist",
                    "id": 183,
                    "title": "Same Id Playlist",
                    "permalink_url": "https://soundcloud.com/forss/sets/same-id-playlist",
                    "public": true,
                    "sharing": "public",
                    "tracks": []
                }]
            })),
            "/search/users" => Ok(json!({
                "collection": [{
                    "kind": "user",
                    "id": 183,
                    "username": "Forss",
                    "permalink_url": "http://soundcloud.com/forss/"
                }]
            })),
            "/resolve" => {
                let url = query
                    .iter()
                    .find(|(k, _)| *k == "url")
                    .map(|(_, v)| *v)
                    .unwrap_or_default();
                assert_eq!(url, "https://soundcloud.com/forss");
                Ok(json!({
                    "kind": "user",
                    "id": 183,
                    "username": "Forss",
                    "permalink_url": "https://soundcloud.com/forss",
                    "likes_count": 7
                }))
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let found = search(&transport, "forss").await;
        assert_eq!(found.tracks.unwrap().len(), 2);
        assert_eq!(found.albums.unwrap().len(), 1);
        assert_eq!(found.playlists.unwrap().len(), 1);
        assert_eq!(found.artists.unwrap().len(), 1);

        assert_eq!(
            transport.share_url(MediaKind::Track, "183").as_deref(),
            Some("https://soundcloud.com/forss/same-id-track")
        );
        assert_eq!(
            transport.share_url(MediaKind::Album, "183").as_deref(),
            Some("https://soundcloud.com/forss/sets/same-id-album")
        );
        assert_eq!(
            transport.share_url(MediaKind::Playlist, "183").as_deref(),
            Some("https://soundcloud.com/forss/sets/same-id-playlist")
        );
        assert_eq!(
            transport.share_url(MediaKind::Artist, "183").as_deref(),
            Some("https://soundcloud.com/forss")
        );
        assert_eq!(transport.share_url(MediaKind::Playlist, "likes:183"), None);
        assert_eq!(transport.share_url(MediaKind::Track, "184"), None);
        assert_eq!(transport.share_url(MediaKind::Artist, "184"), None);
        assert_eq!(transport.share_url(MediaKind::Track, "185"), None);

        let resolved = search(&transport, "https://soundcloud.com/forss/likes").await;
        assert_eq!(
            resolved.playlists.unwrap()[0].id,
            ItemId::soundcloud("likes:183")
        );
        assert_eq!(
            transport
                .share_url(MediaKind::Playlist, "likes:183")
                .as_deref(),
            Some("https://soundcloud.com/forss/likes")
        );
        // Likes and numeric playlist/artist/album/track share keys remain distinct.
        assert_eq!(
            transport.share_url(MediaKind::Playlist, "183").as_deref(),
            Some("https://soundcloud.com/forss/sets/same-id-playlist")
        );
        assert_eq!(transport.share_url(MediaKind::Track, "likes:183"), None);
        assert_eq!(transport.share_url(MediaKind::Artist, "likes:183"), None);
        assert_eq!(transport.share_url(MediaKind::Album, "likes:183"), None);

        // Detail calls independently populate canonical links without prior search.
        let detail_transport = StubTransport::new(|path, _| match path {
            "/tracks/301" => {
                let mut item = clear_track(301, "Detail Track", 200, "Curator");
                item["permalink_url"] = json!("https://soundcloud.com/curator/detail-track");
                item["user"]["permalink_url"] = json!("https://soundcloud.com/curator");
                Ok(item)
            }
            "/playlists/401" => {
                let mut hydrated = clear_track(302, "Album Cut", 200, "Curator");
                hydrated["permalink_url"] = json!("https://soundcloud.com/curator/album-cut");
                Ok(json!({
                    "id": 401,
                    "title": "Detail Album",
                    "permalink_url": "https://soundcloud.com/curator/sets/detail-album",
                    "is_album": true,
                    "set_type": "album",
                    "public": true,
                    "sharing": "public",
                    "tracks": [hydrated]
                }))
            }
            "/users/200" => Ok(json!({
                "id": 200,
                "username": "Curator",
                "permalink_url": "https://soundcloud.com/curator"
            })),
            "/users/200/track_likes" => Ok(json!({ "collection": [] })),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        track(&detail_transport, "301").await.unwrap();
        album(&detail_transport, "401").await.unwrap();
        playlist(&detail_transport, "likes:200").await.unwrap();
        assert_eq!(
            detail_transport
                .share_url(MediaKind::Track, "301")
                .as_deref(),
            Some("https://soundcloud.com/curator/detail-track")
        );
        assert_eq!(
            detail_transport
                .share_url(MediaKind::Track, "302")
                .as_deref(),
            Some("https://soundcloud.com/curator/album-cut")
        );
        assert_eq!(
            detail_transport
                .share_url(MediaKind::Album, "401")
                .as_deref(),
            Some("https://soundcloud.com/curator/sets/detail-album")
        );
        assert_eq!(
            detail_transport
                .share_url(MediaKind::Artist, "200")
                .as_deref(),
            Some("https://soundcloud.com/curator")
        );
        assert_eq!(
            detail_transport
                .share_url(MediaKind::Playlist, "likes:200")
                .as_deref(),
            Some("https://soundcloud.com/curator/likes")
        );
    }

    #[test]
    fn share_url_cache_is_bounded_and_evicts_oldest_entries() {
        let mut cache = ShareUrls::with_limit(2);
        cache.insert(ShareKey::Track(1), "https://soundcloud.com/a/1".to_owned());
        cache.insert(ShareKey::Track(2), "https://soundcloud.com/a/2".to_owned());
        // Refreshing key 1 makes key 2 the oldest entry.
        cache.insert(
            ShareKey::Track(1),
            "https://soundcloud.com/a/1-updated".to_owned(),
        );
        cache.insert(ShareKey::Track(3), "https://soundcloud.com/a/3".to_owned());

        assert_eq!(
            cache.lookup(MediaKind::Track, "1").as_deref(),
            Some("https://soundcloud.com/a/1-updated")
        );
        assert_eq!(cache.lookup(MediaKind::Track, "2"), None);
        assert_eq!(
            cache.lookup(MediaKind::Track, "3").as_deref(),
            Some("https://soundcloud.com/a/3")
        );
        assert_eq!(cache.entries.len(), 2);

        for idx in 0..10 {
            cache.insert(
                ShareKey::Track(1),
                format!("https://soundcloud.com/a/1-v{idx}"),
            );
        }
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.order.len() <= 4);
    }

    #[tokio::test]
    async fn link_resolution_has_one_deadline() {
        let transport = SlowTransport {
            stalled_path: "/resolve",
            inner: StubTransport::new(|_, _| unreachable!()),
        };
        let result = search_with_timeout(
            &transport,
            "https://soundcloud.com/forss/soulhack",
            Duration::from_millis(10),
        )
        .await;
        assert!(result.tracks.is_err());
    }

    #[tokio::test]
    async fn search_timeout_is_independent_per_category_and_preserves_partial_results() {
        let transport = SlowTransport {
            stalled_path: "/search/albums",
            inner: StubTransport::new(|path, _| match path {
                "/search/tracks" => {
                    let mut item = clear_track(10, "Playable", 183, "Forss");
                    item["permalink_url"] = json!("https://soundcloud.com/forss/playable");
                    Ok(json!({ "collection": [item] }))
                }
                "/search/playlists_without_albums" => Ok(json!({
                    "collection": [{
                        "kind": "playlist",
                        "id": 900,
                        "title": "Public Mix",
                        "permalink_url": "https://soundcloud.com/forss/sets/public-mix",
                        "public": true,
                        "sharing": "public",
                        "tracks": []
                    }]
                })),
                "/search/users" => Ok(json!({
                    "collection": [{
                        "kind": "user",
                        "id": 183,
                        "username": "Forss",
                        "permalink_url": "https://soundcloud.com/forss"
                    }]
                })),
                other => Err(anyhow!("unexpected path: {other}")),
            }),
        };

        let found = search_with_timeout(&transport, "forss", Duration::from_millis(40)).await;
        assert!(found.albums.is_err());
        assert_eq!(found.tracks.unwrap().len(), 1);
        assert_eq!(found.playlists.unwrap().len(), 1);
        assert_eq!(found.artists.unwrap().len(), 1);
        assert_eq!(
            transport.inner.share_url(MediaKind::Track, "10").as_deref(),
            Some("https://soundcloud.com/forss/playable")
        );
        assert_eq!(
            transport
                .inner
                .share_url(MediaKind::Playlist, "900")
                .as_deref(),
            Some("https://soundcloud.com/forss/sets/public-mix")
        );
        assert_eq!(
            transport
                .inner
                .share_url(MediaKind::Artist, "183")
                .as_deref(),
            Some("https://soundcloud.com/forss")
        );
    }

    #[tokio::test]
    async fn hydration_propagates_malformed_rows_while_excluding_unavailable_tracks() {
        let missing_field = |field: &str| {
            let mut row = clear_track(4, "Incomplete", 183, "Forss");
            row.as_object_mut().unwrap().remove(field);
            row
        };
        let mut blank_title = clear_track(4, "Incomplete", 183, "Forss");
        blank_title["title"] = json!("   ");

        for (label, bad_row) in [
            ("non-object string", json!("corrupt")),
            ("null row", json!(null)),
            ("string id", json!({ "id": "bad", "kind": "track" })),
            ("bad field type", json!({ "id": 2, "duration": "bad" })),
            ("missing id", json!({})),
            ("zero id", json!({ "id": 0, "kind": "track" })),
            ("wrong kind", json!({ "id": 2, "kind": "user" })),
            ("unrequested id", clear_track(999, "Foreign", 183, "Forss")),
            ("media without title", missing_field("title")),
            ("media with blank title", blank_title),
            ("media without policy", missing_field("policy")),
            ("media without streamable", missing_field("streamable")),
            ("media without sharing", missing_field("sharing")),
            ("media without duration", missing_field("duration")),
        ] {
            let transport = StubTransport::new(move |path, _| match path {
                "/playlists/600" => Ok(json!({
                    "id": 600,
                    "title": "Hydration Check",
                    "public": true,
                    "sharing": "public",
                    "tracks": [
                        { "id": 2, "kind": "track", "policy": "ALLOW" },
                        { "id": 4, "kind": "track", "policy": "ALLOW" }
                    ]
                })),
                "/tracks" => Ok(json!([
                    clear_track(2, "Valid", 183, "Forss"),
                    bad_row.clone()
                ])),
                "/tracks/4" => Ok(bad_row.clone()),
                other => Err(anyhow!("unexpected path: {other}")),
            });
            assert!(
                playlist(&transport, "600").await.is_err(),
                "expected error for malformed row: {label}"
            );
        }

        // Well-formed blocked, private, preview and encrypted-only rows are ordinary unavailable tracks.
        let transport = StubTransport::new(|_, _| {
            Ok(json!([
                clear_track(2, "Playable", 183, "Forss"),
                private_track(4, "Private"),
                preview_track(5, "Preview"),
                encrypted_track(6, "Encrypted")
            ]))
        });
        let entries = serde_json::from_value::<Vec<WireTrack>>(
            json!([{"id": 2}, {"id": 4}, {"id": 5}, {"id": 6}]),
        )
        .unwrap();
        let hydrated = hydrate_stubs(&transport, &entries).await.unwrap();
        assert!(hydrated[&2].to_track().is_some());
        assert!(hydrated[&4].to_track().is_none());
        assert!(hydrated[&5].to_track().is_none());
        assert!(hydrated[&6].to_track().is_none());
    }

    #[tokio::test]
    async fn incomplete_set_entries_with_media_retry_while_unavailable_tracks_are_filtered() {
        let mut inline_without_title = clear_track(10, "Inline", 183, "Forss");
        inline_without_title
            .as_object_mut()
            .unwrap()
            .remove("title");
        let mut hydrated_without_title = clear_track(11, "Retried", 183, "Forss");
        hydrated_without_title
            .as_object_mut()
            .unwrap()
            .remove("title");

        let transport = StubTransport::new(move |path, query| match path {
            "/playlists/602" => Ok(json!({
                "id": 602,
                "title": "Mixed Completeness",
                "public": true,
                "sharing": "public",
                "tracks": [
                    inline_without_title.clone(),
                    { "id": 11, "kind": "track", "policy": "ALLOW" },
                    private_track(12, "Private"),
                    preview_track(13, "Preview"),
                    encrypted_track(14, "Encrypted"),
                    { "id": 15, "kind": "track", "policy": "BLOCK" },
                    { "id": 16, "kind": "track", "streamable": false }
                ]
            })),
            "/tracks" => {
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                assert_eq!(ids, "10,11");
                Ok(json!([
                    clear_track(10, "Inline Recovered", 183, "Forss"),
                    hydrated_without_title.clone()
                ]))
            }
            "/tracks/11" => Ok(clear_track(11, "Probe Recovered", 183, "Forss")),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = playlist(&transport, "602").await.unwrap();
        let names: Vec<&str> = detail.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Inline Recovered", "Probe Recovered"]);
        assert_eq!(detail.playlist.track_count, 2);
        assert_eq!(
            transport.recorded(),
            ["/playlists/602", "/tracks", "/tracks/11"]
        );
    }

    #[tokio::test]
    async fn album_preserves_original_track_numbers_past_private_unplayable_and_unavailable_stubs()
    {
        let transport = StubTransport::new(|path, query| match path {
            "/playlists/19" => Ok(json!({
                "id": 19,
                "title": "Gapped Release",
                "is_album": true,
                "set_type": "album",
                "public": true,
                "sharing": "public",
                "user": { "id": 183, "username": "Forss" },
                "tracks": [
                    private_track(10, "Private Opener"),
                    { "id": 11, "kind": "track", "policy": "ALLOW" },
                    clear_track(12, "Third", 183, "Forss"),
                    { "id": 13, "kind": "track", "policy": "SNIP" },
                    { "id": 14, "kind": "track", "policy": "ALLOW" },
                    { "id": 15, "kind": "track", "policy": "ALLOW" }
                ]
            })),
            "/tracks" => {
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                assert_eq!(ids, "11,14,15");
                // Omit 11 so hydration must verify it individually.
                Ok(json!([
                    encrypted_track(14, "Encrypted"),
                    clear_track(15, "Sixth", 183, "Forss")
                ]))
            }
            "/tracks/11" => Err(crate::MissingResource.into()),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = album(&transport, "19").await.unwrap();
        assert_eq!(detail.album.track_count, 2);
        let names: Vec<&str> = detail.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Third", "Sixth"]);
        let numbers: Vec<u32> = detail.tracks.iter().map(|t| t.track_number).collect();
        assert_eq!(numbers, [3, 6]);
        assert_eq!(
            transport.recorded(),
            ["/playlists/19", "/tracks", "/tracks/11"]
        );
    }

    #[tokio::test]
    async fn hydration_recovers_omitted_stubs_with_bounded_retry_and_probes() {
        let batch_calls = AtomicUsize::new(0);
        let transport = StubTransport::new(move |path, query| match path {
            "/playlists/601" => Ok(json!({
                "id": 601,
                "title": "Recovered Set",
                "public": true,
                "sharing": "public",
                "tracks": [
                    { "id": 10, "kind": "track", "policy": "ALLOW" },
                    { "id": 11, "kind": "track", "policy": "ALLOW" },
                    { "id": 12, "kind": "track", "policy": "ALLOW" },
                    { "id": 13, "kind": "track", "policy": "ALLOW" }
                ]
            })),
            "/tracks" => {
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                match batch_calls.fetch_add(1, Ordering::Relaxed) {
                    0 => {
                        assert_eq!(ids, "10,11,12,13");
                        // Duplicate row for 10 must not hide the omitted ids 11, 12 and 13.
                        Ok(json!([
                            clear_track(10, "Ten", 183, "Forss"),
                            clear_track(10, "Ten Duplicate", 183, "Forss")
                        ]))
                    }
                    1 => {
                        assert_eq!(ids, "11,12,13");
                        Ok(json!([clear_track(11, "Eleven", 183, "Forss")]))
                    }
                    other => Err(anyhow!("unexpected batch attempt: {other}")),
                }
            }
            "/tracks/12" => Ok(clear_track(12, "Twelve", 183, "Forss")),
            "/tracks/13" => Err(crate::MissingResource.into()),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = playlist(&transport, "601").await.unwrap();
        let names: Vec<&str> = detail.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Ten", "Eleven", "Twelve"]);
        assert_eq!(detail.playlist.track_count, 3);
        assert_eq!(
            transport.recorded(),
            [
                "/playlists/601",
                "/tracks",
                "/tracks",
                "/tracks/12",
                "/tracks/13",
            ]
        );
        // each probe of its own waits for SoundCloud's spacing
        assert_eq!(transport.spaced.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn many_gone_tracks_leave_the_rest_of_a_set_usable() {
        let stubs: Vec<_> = (1..=35u64)
            .map(|id| serde_json::from_value::<WireTrack>(json!({"id": id})).unwrap())
            .collect();
        let gone = |found: Option<&'static str>, failing: Option<&'static str>| {
            StubTransport::new(move |path, query| match path {
                "/tracks" => {
                    let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                    Ok(match ids.split(',').any(|id| id == "1") {
                        true => json!([clear_track(1, "Kept", 183, "Forss")]),
                        false => json!([]),
                    })
                }
                _ if Some(path) == found => Ok(clear_track(30, "Found", 183, "Forss")),
                _ if Some(path) == failing => Err(anyhow!("temporary failure")),
                _ => Err(crate::MissingResource.into()),
            })
        };
        let hydrated = hydrate_stubs(&gone(None, None), &stubs).await.unwrap();
        assert_eq!(hydrated.keys().copied().collect::<Vec<_>>(), [1]);
        // Every omitted track is looked up: one the batches left out is kept, not dropped.
        let hydrated = hydrate_stubs(&gone(Some("/tracks/30"), None), &stubs)
            .await
            .unwrap();
        let mut kept: Vec<_> = hydrated.keys().copied().collect();
        kept.sort_unstable();
        assert_eq!(kept, [1, 30]);
        // A track that cannot be confirmed gone fails the set rather than vanishing.
        let unconfirmed = gone(None, Some("/tracks/30"));
        assert!(hydrate_stubs(&unconfirmed, &stubs).await.is_err());
    }

    #[tokio::test]
    async fn incomplete_hydration_rejects_unverified_entries_and_bounds_recovery() {
        let stubs = |count| {
            (1..=count)
                .map(|id| serde_json::from_value::<WireTrack>(json!({"id": id})).unwrap())
                .collect::<Vec<_>>()
        };
        for count in [1, 26, MAX_HYDRATION_RETRY_IDS + 1] {
            let transport = StubTransport::new(|path, _| match path {
                "/tracks" => Ok(json!([])),
                "/tracks/1" => Err(anyhow!("temporary failure")),
                _ => Err(crate::MissingResource.into()),
            });
            assert!(hydrate_stubs(&transport, &stubs(count)).await.is_err());
            let calls = transport.recorded();
            if count <= MAX_HYDRATION_RETRY_IDS {
                assert!(calls.iter().any(|path| path == "/tracks/1"));
            } else {
                assert!(calls.iter().all(|path| path == "/tracks"));
                assert!(calls.len() <= MAX_HYDRATION_RETRY_CHUNKS + 1);
            }
        }
    }

    #[tokio::test]
    async fn cold_discovery_does_not_consume_the_search_or_link_deadline() {
        let transport = SlowTransport {
            stalled_path: "/search/albums",
            inner: StubTransport::new(|path, _| match path {
                "/search/tracks" => Ok(json!({"collection":[clear_track(10,"Song",183,"Forss")]})),
                "/resolve" => Ok(clear_track(291, "Soulhack", 183, "Forss")),
                _ => Ok(json!({"collection":[]})),
            })
            .with_expand(|_| Ok(Url::parse("https://soundcloud.com/forss/soulhack").unwrap())),
        };
        for query in [
            "song",
            "https://soundcloud.com/forss/soulhack",
            "https://on.soundcloud.com/abc123",
        ] {
            let found = search_with_timeout(&transport, query, Duration::from_millis(20)).await;
            assert_eq!(found.tracks.unwrap().len(), 1, "{query}");
        }
    }

    #[tokio::test]
    async fn text_search_asks_only_for_tracks_while_links_still_resolve() {
        let transport = StubTransport::new(|path, _| match path {
            "/search/tracks" => Ok(json!({"collection":[clear_track(10,"Song",183,"Forss")]})),
            "/resolve" => Ok(clear_track(291, "Soulhack", 183, "Forss")),
            other => Err(anyhow!("unexpected path: {other}")),
        });
        let tracks = text_tracks(&transport, " song ", SEARCH_TIMEOUT).await;
        assert_eq!(tracks.unwrap().len(), 1);
        assert_eq!(transport.recorded(), ["/search/tracks"]);

        let linked = text_tracks(
            &transport,
            "https://soundcloud.com/forss/soulhack",
            SEARCH_TIMEOUT,
        )
        .await;
        assert_eq!(linked.unwrap()[0].name, "Soulhack");
        assert!(
            text_tracks(&transport, "   ", SEARCH_TIMEOUT)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            transport
                .recorded()
                .iter()
                .all(|path| !path.starts_with("/search/") || path == "/search/tracks")
        );

        let stalled = SlowTransport {
            stalled_path: "/search/tracks",
            inner: StubTransport::new(|_, _| Ok(json!({"collection":[]}))),
        };
        assert!(
            text_tracks(&stalled, "song", Duration::from_millis(10))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn feed_imports_hydrate_incomplete_rows_filter_unavailable_and_fail_unrecoverable() {
        let mut missing_title = clear_track(20, "Recovered Batch", 183, "Forss");
        missing_title.as_object_mut().unwrap().remove("title");

        let batch_calls = AtomicUsize::new(0);
        let uploads_transport = StubTransport::new(move |path, query| match path {
            "/users/183/tracks" => Ok(json!({
                "collection": [
                    clear_track(10, "First", 183, "Forss"),
                    missing_title.clone(),
                    { "id": 21, "kind": "track", "policy": "ALLOW" },
                    { "id": 22, "kind": "track", "policy": "ALLOW" },
                    { "id": 23, "kind": "track", "policy": "ALLOW" },
                    private_track(30, "Private"),
                    preview_track(31, "Preview"),
                    encrypted_track(32, "Encrypted"),
                    { "id": 33, "kind": "track", "policy": "BLOCK" },
                    { "id": 34, "kind": "track", "streamable": false }
                ]
            })),
            "/tracks" => {
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                match batch_calls.fetch_add(1, Ordering::Relaxed) {
                    0 => {
                        assert_eq!(ids, "20,21,22,23");
                        Ok(json!([
                            clear_track(20, "Recovered Batch", 183, "Forss"),
                            private_track(23, "Now Private")
                        ]))
                    }
                    1 => {
                        assert_eq!(ids, "21,22");
                        Ok(json!([]))
                    }
                    other => Err(anyhow!("unexpected batch call: {other}")),
                }
            }
            "/tracks/21" => {
                let mut item = clear_track(21, "Recovered Probe", 183, "Forss");
                item["permalink_url"] = json!("https://soundcloud.com/forss/recovered-probe");
                Ok(item)
            }
            "/tracks/22" => Err(crate::MissingResource.into()),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let uploads = user_tracks(&uploads_transport, 183, Feed::Uploads)
            .await
            .unwrap();
        let names: Vec<&str> = uploads.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["First", "Recovered Batch", "Recovered Probe"]);
        assert_eq!(
            uploads_transport
                .share_url(MediaKind::Track, "21")
                .as_deref(),
            Some("https://soundcloud.com/forss/recovered-probe")
        );

        let mut liked_missing_title = clear_track(41, "Liked Incomplete", 183, "Forss");
        liked_missing_title.as_object_mut().unwrap().remove("title");
        let likes_transport = StubTransport::new(move |path, query| match path {
            "/users/183" => Ok(json!({ "id": 183, "username": "Forss" })),
            "/users/183/track_likes" => Ok(json!({
                "collection": [
                    {
                        "created_at": "2024-02-04T00:00:00Z",
                        "track": clear_track(40, "Complete Like", 183, "Forss")
                    },
                    {
                        "created_at": "2024-02-03T04:05:06Z",
                        "track": liked_missing_title.clone()
                    },
                    {
                        "created_at": "2024-02-02T00:00:00Z",
                        "track": null
                    },
                    {
                        "created_at": "2024-02-01T00:00:00Z",
                        "track": preview_track(42, "Snipped Like")
                    }
                ]
            })),
            "/tracks" => {
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                assert_eq!(ids, "41");
                Ok(json!([clear_track(41, "Hydrated Like", 183, "Forss")]))
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let liked = likes_playlist(&likes_transport, 183).await.unwrap();
        let liked_names: Vec<&str> = liked.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(liked_names, ["Complete Like", "Hydrated Like"]);
        assert_eq!(liked.playlist.track_count, 2);
        assert_eq!(
            liked.tracks[1].added_at,
            calendar::seconds("2024-02-03T04:05:06Z")
        );

        // Unrecoverable incomplete or malformed eligible feed rows must fail the import.
        let mut still_missing_title = clear_track(51, "Still Incomplete", 183, "Forss");
        still_missing_title.as_object_mut().unwrap().remove("title");
        for feed in [Feed::Uploads, Feed::Likes] {
            let wrap = |row: Value| match feed {
                Feed::Uploads => row,
                Feed::Likes => json!({ "created_at": "2024-01-01T00:00:00Z", "track": row }),
            };
            for (label, row, probe_response) in [
                (
                    "still incomplete after hydration",
                    still_missing_title.clone(),
                    Ok(still_missing_title.clone()),
                ),
                (
                    "probe transport failure",
                    still_missing_title.clone(),
                    Err("upstream 503"),
                ),
                (
                    "missing id on eligible row",
                    json!({ "kind": "track", "title": "No Id", "public": true, "sharing": "public" }),
                    Err("unexpected"),
                ),
            ] {
                let row = wrap(row);
                let first = wrap(clear_track(50, "Playable", 183, "Forss"));
                let transport = StubTransport::new(move |path, _| match path {
                    "/users/183/tracks" | "/users/183/track_likes" => {
                        Ok(json!({ "collection": [first.clone(), row.clone()] }))
                    }
                    "/tracks" => Ok(json!([])),
                    "/tracks/51" => match &probe_response {
                        Ok(value) => Ok(value.clone()),
                        Err(message) => Err(anyhow!("{message}")),
                    },
                    other => Err(anyhow!("unexpected path: {other}")),
                });
                assert!(
                    user_tracks(&transport, 183, feed).await.is_err(),
                    "expected error for {label}"
                );
            }
        }
    }

    #[tokio::test]
    async fn set_detail_rejects_short_raw_listing_while_filtering_unavailable_rows() {
        // Declared count greater than raw tracks length must fail before hydration or filtering.
        let truncated_playlist = StubTransport::new(|path, _| match path {
            "/playlists/700" => Ok(json!({
                "id": 700,
                "title": "Truncated Playlist",
                "public": true,
                "sharing": "public",
                "track_count": 2,
                "tracks": [{ "id": 1, "kind": "track", "policy": "ALLOW" }]
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        });
        assert!(playlist(&truncated_playlist, "700").await.is_err());
        assert_eq!(truncated_playlist.recorded(), ["/playlists/700"]);

        let truncated_album = StubTransport::new(|path, _| match path {
            "/playlists/701" => Ok(json!({
                "id": 701,
                "title": "Truncated Album",
                "is_album": true,
                "set_type": "album",
                "public": true,
                "sharing": "public",
                "track_count": 2,
                "tracks": []
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        });
        assert!(album(&truncated_album, "701").await.is_err());

        // Full raw listing passes the count check even when unavailable entries are filtered out.
        let filtered_transport = StubTransport::new(|path, _| match path {
            "/playlists/702" => Ok(json!({
                "id": 702,
                "title": "Complete With Unavailable",
                "is_album": true,
                "set_type": "album",
                "public": true,
                "sharing": "public",
                "track_count": 3,
                "user": { "id": 183, "username": "Forss" },
                "tracks": [
                    clear_track(1, "Playable", 183, "Forss"),
                    private_track(2, "Private"),
                    preview_track(3, "Preview")
                ]
            })),
            "/playlists/703" => Ok(json!({
                "id": 703,
                "title": "Empty Set",
                "public": true,
                "sharing": "public",
                "track_count": 0,
                "tracks": []
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let album_detail = album(&filtered_transport, "702").await.unwrap();
        assert_eq!(album_detail.tracks.len(), 1);
        assert_eq!(album_detail.album.track_count, 1);
        assert_eq!(album_detail.tracks[0].track_number, 1);

        let playlist_detail = playlist(&filtered_transport, "702").await.unwrap();
        assert_eq!(playlist_detail.tracks.len(), 1);
        assert_eq!(playlist_detail.playlist.track_count, 1);

        let empty_detail = playlist(&filtered_transport, "703").await.unwrap();
        assert!(empty_detail.tracks.is_empty());
        assert_eq!(empty_detail.playlist.track_count, 0);
    }

    #[tokio::test]
    async fn feed_imports_fill_earlier_incomplete_slots_from_later_complete_duplicates() {
        let mut incomplete_upload = clear_track(20, "Filled Upload", 183, "Forss");
        incomplete_upload.as_object_mut().unwrap().remove("title");

        let mut complete_upload = clear_track(20, "Filled Upload", 183, "Forss");
        complete_upload["permalink_url"] = json!("https://soundcloud.com/forss/filled-upload");

        let uploads_transport = StubTransport::new(move |path, _| match path {
            "/users/183/tracks" => Ok(json!({
                "collection": [
                    clear_track(10, "First", 183, "Forss"),
                    incomplete_upload.clone(),
                    clear_track(30, "Middle", 183, "Forss")
                ],
                "next_href": "https://api-v2.soundcloud.com/users/183/tracks?offset=2"
            })),
            "https://api-v2.soundcloud.com/users/183/tracks?offset=2" => Ok(json!({
                "collection": [
                    complete_upload.clone(),
                    clear_track(40, "Last", 183, "Forss")
                ]
            })),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let uploads = user_tracks(&uploads_transport, 183, Feed::Uploads)
            .await
            .unwrap();
        let upload_names: Vec<&str> = uploads.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(upload_names, ["First", "Filled Upload", "Middle", "Last"]);
        assert_eq!(
            uploads_transport
                .share_url(MediaKind::Track, "20")
                .as_deref(),
            Some("https://soundcloud.com/forss/filled-upload")
        );
        assert!(
            uploads_transport
                .recorded()
                .iter()
                .all(|path| path != "/tracks")
        );

        let mut complete_like = clear_track(41, "Filled Like", 183, "Forss");
        complete_like["permalink_url"] = json!("https://soundcloud.com/forss/filled-like");

        let likes_transport = StubTransport::new(move |path, query| match path {
            "/users/183" => Ok(json!({ "id": 183, "username": "Forss" })),
            "/users/183/track_likes" => Ok(json!({
                "collection": [
                    {
                        "created_at": "2024-03-05T10:00:00Z",
                        "track": { "id": 41, "kind": "track", "policy": "ALLOW" }
                    },
                    {
                        "created_at": "2024-03-04T10:00:00Z",
                        "track": clear_track(42, "Second", 183, "Forss")
                    },
                    {
                        "created_at": "2024-03-03T10:00:00Z",
                        "track": { "id": 43, "kind": "track", "policy": "ALLOW" }
                    }
                ],
                "next_href": "https://api-v2.soundcloud.com/users/183/track_likes?offset=2"
            })),
            "https://api-v2.soundcloud.com/users/183/track_likes?offset=2" => Ok(json!({
                "collection": [
                    {
                        "created_at": "2023-01-01T00:00:00Z",
                        "track": complete_like.clone()
                    },
                    {
                        "created_at": "2022-01-01T00:00:00Z",
                        "track": clear_track(41, "Later Duplicate", 183, "Forss")
                    }
                ]
            })),
            "/tracks" => {
                // Only unresolved stub 43 should be hydrated; 41 was already satisfied by page 2.
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                assert_eq!(ids, "43");
                Ok(json!([clear_track(43, "Hydrated Third", 183, "Forss")]))
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let liked = likes_playlist(&likes_transport, 183).await.unwrap();
        let liked_names: Vec<&str> = liked.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(liked_names, ["Filled Like", "Second", "Hydrated Third"]);
        assert_eq!(
            liked.tracks[0].added_at,
            calendar::seconds("2024-03-05T10:00:00Z")
        );
        assert_eq!(
            liked.playlist.modified_at,
            calendar::seconds("2024-03-05T10:00:00Z")
        );
        assert_eq!(
            likes_transport.share_url(MediaKind::Track, "41").as_deref(),
            Some("https://soundcloud.com/forss/filled-like")
        );
    }

    #[tokio::test]
    async fn set_reuses_complete_rows_to_satisfy_matching_stubs_in_order() {
        let mut first_complete = clear_track(1, "First", 183, "Forss");
        first_complete["permalink_url"] = json!("https://soundcloud.com/forss/first");

        let transport = StubTransport::new(move |path, query| match path {
            "/playlists/710" => Ok(json!({
                "id": 710,
                "title": "Reused Rows",
                "is_album": true,
                "set_type": "album",
                "public": true,
                "sharing": "public",
                "user": { "id": 183, "username": "Forss" },
                "tracks": [
                    { "id": 1, "kind": "track", "policy": "ALLOW" },
                    clear_track(2, "Second", 183, "Forss"),
                    { "id": 2, "kind": "track", "policy": "ALLOW" },
                    first_complete.clone(),
                    { "id": 3, "kind": "track", "policy": "ALLOW" }
                ]
            })),
            "/tracks" => {
                // Only stub 3 lacks a matching complete row in the set payload.
                let ids = query.iter().find(|(k, _)| *k == "ids").unwrap().1;
                assert_eq!(ids, "3");
                Ok(json!([clear_track(3, "Third", 183, "Forss")]))
            }
            other => Err(anyhow!("unexpected path: {other}")),
        });

        let detail = album(&transport, "710").await.unwrap();
        let names: Vec<&str> = detail.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["First", "Second", "Second", "First", "Third"]);
        let numbers: Vec<u32> = detail.tracks.iter().map(|t| t.track_number).collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5]);
        assert_eq!(
            transport.share_url(MediaKind::Track, "1").as_deref(),
            Some("https://soundcloud.com/forss/first")
        );
    }

    #[tokio::test]
    async fn set_detail_rejects_missing_tracks_without_track_count_and_preserves_empty_and_summaries()
     {
        let transport = StubTransport::new(|path, _| match path {
            "/playlists/720" => Ok(json!({
                "id": 720,
                "title": "Missing Tracks",
                "is_album": true,
                "set_type": "album",
                "public": true,
                "sharing": "public"
            })),
            "/playlists/721" => Ok(json!({
                "id": 721,
                "title": "Null Tracks",
                "public": true,
                "sharing": "public",
                "tracks": null
            })),
            "/playlists/722" => Ok(json!({
                "id": 722,
                "title": "Empty Without Count",
                "is_album": true,
                "set_type": "album",
                "public": true,
                "sharing": "public",
                "tracks": []
            })),
            "/search/albums" => Ok(json!({
                "collection": [{
                    "kind": "playlist",
                    "id": 720,
                    "title": "Summary Album",
                    "is_album": true,
                    "set_type": "album",
                    "public": true,
                    "sharing": "public"
                }]
            })),
            "/search/playlists_without_albums" => Ok(json!({
                "collection": [{
                    "kind": "playlist",
                    "id": 721,
                    "title": "Summary Playlist",
                    "public": true,
                    "sharing": "public",
                    "tracks": null
                }]
            })),
            "/search/tracks" | "/search/users" => Ok(json!({ "collection": [] })),
            other => Err(anyhow!("unexpected path: {other}")),
        });

        assert!(album(&transport, "720").await.is_err());
        assert!(playlist(&transport, "720").await.is_err());
        assert!(album(&transport, "721").await.is_err());
        assert!(playlist(&transport, "721").await.is_err());

        let empty_album = album(&transport, "722").await.unwrap();
        assert!(empty_album.tracks.is_empty());
        assert_eq!(empty_album.album.track_count, 0);

        let empty_playlist = playlist(&transport, "722").await.unwrap();
        assert!(empty_playlist.tracks.is_empty());
        assert_eq!(empty_playlist.playlist.track_count, 0);

        // Summary search listings still accept sets whose `tracks` field is omitted or null.
        let found = search(&transport, "summary").await;
        assert_eq!(found.albums.unwrap().len(), 1);
        assert_eq!(found.playlists.unwrap().len(), 1);
    }
}
