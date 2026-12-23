//! What a provider can do beyond listing and playing. A signed-in provider hands its features
//! over in [`Features`], so a control it has no answer for is never put in front of the
//! listener, and a feature it lacks cannot be called at all.
//!
//! A feature is either a trait the app calls through, such as [`SmartPlaylists`], or a plain
//! fact it only reads, such as [`Qualities`]. Every one of them implements [`Feature`], which is
//! also the list of what a provider can offer.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};

mod recordings;

pub use recordings::{
    ListCard, ListCards, RecordingHit, RecordingSearch, UploadHit, UploadKind, UploadSearch,
};

use crate::sync::{
    HistoryEntry, HistorySnapshot, PlaybackPosition, PlaybackSnapshot, PlaybackWrite,
};
use crate::{
    Arrival, ArtistCatalogue, ContentKind, Filed, GenreDetail, ImportedPlaylist, ItemId, MediaKind,
    MusicApi, Offer, OutlineEntry, PinOutcome, PinTarget, PinTargetKind, RadioSeed, RuleVocabulary,
    SkipSegment, SmartPlaylist, SmartPlaylistUpdate, SmartRules, Track, TrackId, TrackTags,
};

/// A type that can sit in [`Features`]. Only the feature traits and facts of this module
/// implement it, so handing a provider's client over without naming the trait it is offered
/// through does not compile.
pub trait Feature: Send + Sync + 'static {}

/// A read-only public catalogue alongside the account's main catalogue. Tracks carry
/// outside ids. The engine and the detail methods take the service's own unwrapped ids.
#[async_trait]
pub trait GuestCatalog: Send + Sync {
    fn service(&self) -> &'static str;
    fn playback(&self) -> Arc<dyn crate::PlaybackFactory>;
    /// A public permalink seen in the catalogue. Never guess a URL from an upload title.
    fn share_url(&self, kind: crate::MediaKind, id: &str) -> Option<String>;
    /// Every kind the service finds for `query`. A public link resolves to what it points at,
    /// so a pasted artist, set or likes link reaches its page.
    async fn search(&self, query: &str) -> crate::Found;
    /// Only the songs matching a typed `query`, for an ordinary search that leaves artists,
    /// albums and playlists to the account's own catalogue. A link answers as [`Self::search`]
    /// does, keeping its songs.
    async fn search_tracks(&self, query: &str) -> Result<Vec<Track>>;
    async fn track(&self, id: &str) -> Result<Track>;
    async fn artist(&self, id: &str) -> Result<crate::Artist>;
    /// The artist's public uploads for a collection action, beyond the profile preview.
    async fn artist_tracks(&self, id: &str) -> Result<Vec<Track>>;
    async fn album(&self, id: &str) -> Result<crate::AlbumDetail>;
    async fn playlist(&self, id: &str) -> Result<crate::PlaylistDetail>;
    async fn related(&self, id: &str) -> Result<Vec<Track>>;
    /// Reads the comments listeners left on the service's songs, where it keeps any. The songs
    /// it is asked about carry outside ids.
    fn comments(&self) -> Option<Arc<dyn Comments>> {
        None
    }
    /// Reads what the service's own page of a song shows beside it, where it keeps any: what
    /// its uploader wrote, its waveform and its top fans. The songs it is asked about carry
    /// outside ids.
    fn song_pages(&self) -> Option<Arc<dyn SongPages>> {
        None
    }
    /// Whether a song's title opens the song's own page rather than its album's, since the
    /// service's songs mostly stand on their own and the album one names is at best one it was
    /// later put on, as with uploads to SoundCloud.
    fn songs_stand_alone(&self) -> bool {
        false
    }
    /// What an artist page fills in behind the overview of `artist`, such as the playlists the
    /// artist put together. A service with nothing more to add answers an empty catalogue.
    async fn artist_catalogue(&self, _artist: &str) -> Result<crate::ArtistCatalogue> {
        Ok(crate::ArtistCatalogue::default())
    }
    /// Every release of `artist`, a page at a time, for a page that shows more than
    /// [`Self::artist`] answered with. A page may repeat releases the overview holds, which the
    /// reader leaves out. `None` where the overview holds every release the service lists.
    async fn artist_releases(&self, _artist: &str) -> Result<Option<ReleasePages>> {
        Ok(None)
    }
    /// The list `id` read whole for an import: every row in its place, one the service cannot
    /// play kept with `playable` false, and `track_count` as the service states it. A catalog
    /// whose lists never leave a row out answers as [`Self::playlist`] does.
    async fn whole_playlist(&self, id: &str) -> Result<crate::PlaylistDetail> {
        self.playlist(id).await
    }
}

impl Feature for dyn GuestCatalog {}

/// A song's comments or a comment's replies, a page at a time. It is lazy: a page is asked of
/// the service only when the next one is awaited, and dropping it, or the read awaiting it,
/// stops a request on its way. Nothing is read ahead of its reader.
pub type CommentPages = futures::stream::BoxStream<'static, Result<crate::Page<crate::Comment>>>;

/// Listeners leave comments on songs, some at a moment of the song. Only reading is offered:
/// nothing is posted, liked or kept, and a read asks for no credentials.
#[async_trait]
pub trait Comments: Send + Sync {
    /// The comments on `track` a page at a time, in the order the service ranks them, a reply
    /// after the comment it answers where replies are listed among them. The track is the one
    /// the service listed, so its artists tell whose comments stand out.
    async fn comments(&self, track: &Track) -> Result<CommentPages>;

    /// The comments the service's own player pins along `track`, read at once, which the panel
    /// pops up as playback passes them. `None` where the service keeps no such listing apart,
    /// and the timed comments of `comments` stand in as they are read.
    async fn timed_comments(&self, _track: &Track) -> Result<Option<Vec<crate::Comment>>> {
        Ok(None)
    }

    /// The replies to a comment on `track` a page at a time, oldest first. `thread` is the
    /// comment's own, which only a service that keeps replies apart from the comments hands out.
    async fn comment_replies(&self, _track: &Track, _thread: &str) -> Result<CommentPages> {
        anyhow::bail!("this service lists replies among the comments")
    }
}

/// An artist's releases a page at a time. It is lazy: a page is asked of the service only when
/// the next one is awaited, and dropping it, or the read awaiting it, stops a request on its way.
pub type ReleasePages = futures::stream::BoxStream<'static, Result<crate::Page<crate::Album>>>;

/// What a service's own page of a song shows beside the song: what its uploader wrote about it,
/// how loud it is along its length and who played it the most. Only reading is offered, and a
/// read asks for no credentials.
#[async_trait]
pub trait SongPages: Send + Sync {
    /// What the uploader wrote about `track`, its tags and how many comments it has.
    async fn notes(&self, track: &Track) -> Result<crate::SongNotes>;

    /// How loud `track` is at evenly spaced moments from its start to its end, each from 0 to
    /// 1, or `None` where the service draws no waveform for it.
    async fn waveform(&self, track: &Track) -> Result<Option<Vec<f32>>>;

    /// Who played `track` the most, or `None` where its artist hides them or nobody is ranked.
    async fn fans(&self, track: &Track) -> Result<Option<crate::Fans>>;
}

/// A song's own page learns more about the song than [`MusicApi::track`] answers, as YouTube
/// Music names each of a song's artists and its album only in the song's watch panel.
#[async_trait]
pub trait SongDetails: Send + Sync {
    /// The track `track_id` as its page shows it. It costs more than [`MusicApi::track`], so
    /// only the song page asks, and where the extra cannot be read it answers the plain track.
    async fn song_track(&self, track_id: &str) -> Result<Track>;
}

impl Feature for dyn SongDetails {}

/// An artist page reads the releases its overview left out a page at a time, as the listener
/// asks for more of them.
#[async_trait]
pub trait ArtistReleases: Send + Sync {
    /// Every release of the artist `id`, a page at a time, including any its overview holds
    /// already, or `None` where the overview holds every release the provider lists.
    async fn artist_releases(&self, id: &ItemId) -> Result<Option<ReleasePages>>;
}

impl Feature for dyn ArtistReleases {}

/// The features of one signed-in provider, keyed by type. The set is fixed when the provider
/// signs in, and an empty one means nothing beyond listing and playing.
#[derive(Clone, Default)]
pub struct Features(HashMap<TypeId, Arc<dyn Any + Send + Sync>>);

impl Features {
    /// Offers `feature` under `T`, which a trait object has to name, as in
    /// `.with::<dyn SmartPlaylists>(client.clone())`.
    pub fn with<T: Feature + ?Sized>(mut self, feature: Arc<T>) -> Self {
        self.0.insert(TypeId::of::<T>(), Arc::new(feature));
        self
    }

    /// Offers a fact such as [`PlainDownloads`] or [`Qualities`].
    pub fn fact<T: Feature>(self, fact: T) -> Self {
        self.with(Arc::new(fact))
    }

    /// Offers `feature` under `T` when `on`, for a feature the provider learns about at sign-in.
    pub fn with_if<T: Feature + ?Sized>(self, on: bool, feature: impl FnOnce() -> Arc<T>) -> Self {
        match on {
            true => self.with(feature()),
            false => self,
        }
    }

    /// Takes back what is offered under `T`, for a provider that builds on another's session
    /// and has no use for something that one offers.
    pub fn without<T: Feature + ?Sized>(mut self) -> Self {
        self.0.remove(&TypeId::of::<T>());
        self
    }

    /// The feature offered under `T`, or `None` when the provider does not have it.
    pub fn get<T: Feature + ?Sized>(&self) -> Option<Arc<T>> {
        self.0
            .get(&TypeId::of::<T>())?
            .downcast_ref::<Arc<T>>()
            .cloned()
    }

    pub fn has<T: Feature + ?Sized>(&self) -> bool {
        self.0.contains_key(&TypeId::of::<T>())
    }
}

/// A track can seed a station, which is what fills the queue behind it.
#[async_trait]
pub trait Radio: Send + Sync {
    /// The station seeded by `track_id`, from its start or from `from`, a continuation an
    /// earlier call answered with. The continuation that comes back fetches the next stretch,
    /// and `None` means the provider has no more. A provider that serves a station in one go
    /// ignores `from` and answers `None`, which it is then never handed.
    async fn track_radio(
        &self,
        track_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)>;
}

/// The provider builds a radio from a whole collection itself. Any other collection's radio is
/// blended from the track radios of a few of its songs, so this only picks the better source.
#[async_trait]
pub trait CollectionRadio: Send + Sync {
    /// The collections this provider builds a radio from.
    fn seeds(&self) -> &'static [RadioSeed];

    /// The radio of the `seed` collection `id`, paged the way [`Radio::track_radio`] is.
    async fn collection_radio(
        &self,
        seed: RadioSeed,
        id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)>;
}

/// The provider lists new releases from the listener's followed artists.
#[async_trait]
pub trait NewReleases: Send + Sync {
    /// The releases of several followed artists from `since` onwards, one answer per id in
    /// order, each flagged when older releases were left unread. Appearances are read only when
    /// `appearances` asks for them. An answer may still hold releases older than `since`.
    async fn releases_since(
        &self,
        artist_ids: &[String],
        since: Date,
        appearances: bool,
    ) -> Result<Vec<Result<(ArtistCatalogue, bool)>>>;
}

/// The provider's editors keep a page of what is new: their picks, then shelves of fresh
/// releases and updated playlists. It is what Editors' Picks opens.
#[async_trait]
pub trait EditorsPicks: Send + Sync {
    /// The page as it stands now. Its name is left empty, since the app names the page itself.
    async fn editors_picks(&self) -> Result<GenreDetail>;
}

/// The provider shows a shelf of its home feed in full on a page of its own. Such a shelf names
/// that page in [`crate::GenreSection::more`], as a [`crate::SectionLink::Shelf`].
#[async_trait]
pub trait ShelfPages: Send + Sync {
    /// Everything the home shelf with the provider's id `shelf` holds, named the way the shelf
    /// is. The id is whatever the home feed last gave, and a provider may stop knowing it.
    async fn shelf_page(&self, shelf: &str) -> Result<GenreDetail>;
}

/// The provider keeps sidebar pins of its own. Without it a pin lives in Musicat's settings alone.
#[async_trait]
pub trait Pins: Send + Sync {
    /// Changes the provider's own pin for the item of `kind` with the provider's `id`, listed by
    /// `pin_targets` or not. An item the provider cannot pin answers `PinOutcome::Outside`, so
    /// Musicat keeps the pin itself.
    async fn set_pinned(&self, kind: PinTargetKind, id: &str, pinned: bool) -> Result<PinOutcome>;

    /// What the provider can pin, each saying whether it is pinned now. A provider may list
    /// only its pinned items.
    async fn pin_targets(&self) -> Result<Vec<PinTarget>>;

    /// Whether the provider can pin the item of `kind` with the provider's `id`, so Musicat keeps
    /// any other pin to itself without asking.
    fn pins(&self, kind: PinTargetKind, id: &str) -> bool;
}

/// The listener can give an owned playlist a cover of their own and take it off again.
#[async_trait]
pub trait PlaylistCovers: Send + Sync {
    /// Replaces a playlist's cover with `image`, the bytes of a picture in any format
    /// [`crate::cover::square_jpeg`] reads, or puts the provider's own cover back when it is
    /// `None`, and renames the playlist too when `name` is given. Answers the cover the playlist
    /// shows afterwards, which [`current_cover`] reads back for a provider whose write does not
    /// name it.
    async fn edit_playlist_appearance(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        image: Option<&[u8]>,
    ) -> Result<Option<String>>;
}

/// The cover `playlist_id` shows now, read back from the provider, for a [`PlaylistCovers`]
/// implementation whose write does not answer with it.
pub async fn current_cover<A: MusicApi + ?Sized>(api: &A, playlist_id: &str) -> Option<String> {
    api.playlist(playlist_id)
        .await
        .ok()
        .and_then(|detail| detail.playlist.cover)
}

/// Surviving durable playlist rows read from the provider's store, paired with the scan that
/// last reconciled that store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DurablePlaylistTracks {
    /// The scan that last reconciled the store when these rows were read.
    pub scan: u64,
    /// Maps each queried original track id to its surviving displayed track id.
    pub tracks: HashMap<TrackId, TrackId>,
}

/// The provider rewrites stored playlist rows when tracks move, and records which playlists
/// actually migrated each old track id instead of dropping it on collision with an existing row.
pub trait PlaylistMigrations: Send + Sync {
    /// Monotonic identifier of the scan this client serves.
    fn scan_id(&self) -> u64;

    /// The scan that last reconciled the store as seen through this client. Matches
    /// [`Self::scan_id`] while no newer scan has reconciled over this one.
    fn reconciled_scan_id(&self) -> u64;

    /// The track id `track` actually migrated to in `playlist_id`, or `None` when `playlist_id`
    /// kept a pre-existing target row or did not migrate `track`.
    fn migrated_playlist_track(&self, playlist_id: &str, track: &TrackId) -> Option<TrackId>;

    /// Maps original ids to surviving stored rows, including files omitted from this scan,
    /// tagged with the scan that last reconciled the store. A rename collision never transfers
    /// ownership to the pre-existing row, and a store read failure is returned rather than
    /// treated as row presence.
    fn durable_playlist_tracks(
        &self,
        playlist_id: &str,
        tracks: &mut dyn Iterator<Item = &TrackId>,
    ) -> Result<DurablePlaylistTracks>;

    /// Whether this scan currently indexes `track` as a visible track.
    fn indexes_track(&self, track: &TrackId) -> bool;
}

/// A playlist with unique songs can distinguish inserting a row from keeping an existing one.
#[async_trait]
pub trait PlaylistInsert: Send + Sync {
    /// Returns true only when this operation inserted the song.
    async fn insert_track(&self, playlist_id: &str, track: &TrackId) -> Result<bool>;
}

/// The provider's playlists know one recording under more than one id, such as an old id a
/// rescan replaced, so a song added back under another of its ids is still the song held there.
pub trait SongIdentity: Send + Sync {
    /// The id the provider's playlists name `song` by. Two ids answer the same only when a
    /// playlist of this provider treats them as one row. Matching only: writes keep `song`.
    fn recording(&self, song: &TrackId) -> TrackId;
}

/// The listener can move tracks within an owned playlist, and the provider keeps the order.
#[async_trait]
pub trait PlaylistOrder: Send + Sync {
    /// Puts the playlist's tracks in the order `wanted`. `seen` is the id of every track the
    /// listener saw before they moved any, in order, and a provider whose listing is no longer
    /// exactly that refuses rather than land a track somewhere the listener did not drop it.
    async fn reorder_playlist(
        &self,
        playlist_id: &str,
        seen: &[String],
        wanted: &[String],
    ) -> Result<()>;
}

/// The account's playlists hold songs of an outside service's public catalog beside its own.
/// Each song keeps its service id and the metadata the listener saw. A bare id is
/// resolved through its own catalogue. Outside songs play through the service's guest
/// engine. Removing one and moving it go through [`MusicApi`] and [`PlaylistOrder`] by its id.
#[async_trait]
pub trait OutsideInPlaylists: Send + Sync {
    /// Whether outside songs of the service of kind `service` can go in a playlist.
    fn takes(&self, service: &str) -> bool;

    /// Check the proposed contents before creating a playlist that could not hold them.
    fn validate_new_playlist(&self, tracks: &[Track]) -> Result<()>;

    /// Adds `tracks` to the end of a playlist in order, songs of the account and outside songs
    /// alike, each keeping its exact id. It stops at the first one refused, leaving the ones
    /// before it in. Returns only the ids actually inserted, in playlist order.
    async fn add_songs(&self, playlist_id: &str, tracks: &[Track]) -> Result<Vec<TrackId>>;
}

/// The account makes playlists for an import job and writes them in short steps that leave the
/// listener's own edits free. Every write reads the playlist and writes it back against the
/// revision it read, so an edit made in between is never lost.
#[async_trait]
pub trait PlaylistImport: Send + Sync {
    /// A fresh id for a new playlist, chosen before anything is sent so the job can keep it
    /// first and a retry makes no second playlist.
    fn mint_id(&self) -> String;

    /// Makes the playlist `id` named `name`. A playlist this account already has under `id`
    /// counts as made, so sending the same request again is safe. `stop` is read immediately
    /// before the request goes out, after any sign-in it needs: once it is set nothing is sent
    /// and the answer is [`crate::import::Stopped`].
    async fn create_with_id(
        &self,
        id: &str,
        name: &str,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<()>;

    /// The songs the playlist holds now, in order. A playlist that is gone answers
    /// [`crate::Gone`].
    async fn held(&self, playlist_id: &str) -> Result<Vec<TrackId>>;

    /// Adds `songs` in one read and one write: each after the nearest of its `after` songs still
    /// in the playlist, else before the nearest of its `before` songs, else at the end. A song
    /// the playlist holds already keeps its place. A song that would take the playlist past
    /// [`limit`](Self::limit) is left out rather than failing the write, so the same write is
    /// never sent again to fail the same way. `stop` is read before every request, the last time
    /// after any sign-in it needs: once it is set no further request goes out and the answer is [`crate::import::Stopped`], so the
    /// playlist was left as this call found it. A request already out is let finish.
    async fn place(
        &self,
        playlist_id: &str,
        songs: &[Placed],
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<Placement>;

    /// The most songs one playlist holds.
    fn limit(&self) -> usize;
}

/// What a [`PlaylistImport::place`] did with the songs it was given.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Placement {
    /// The songs the playlist holds afterwards, those it held already included.
    pub placed: Vec<TrackId>,
    /// The songs left out because the playlist was full.
    pub no_room: Vec<TrackId>,
}

/// One song an import puts in a playlist, with the written songs it belongs beside.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    /// The song with the text the playlist keeps for it.
    pub track: Track,
    /// Songs it goes after, closest first.
    pub after: Vec<TrackId>,
    /// Songs it goes before, closest first.
    pub before: Vec<TrackId>,
}

/// The account keeps a favorited song with the text it was shown with: its title, artists,
/// album, cover and length. A lookup by id alone can answer with less, such as no album, so a
/// song favorited from an album page goes in as the listener saw it. Taking a favorite out, and
/// favoriting a song known only by its id, still go through [`MusicApi::set_track_saved`].
#[async_trait]
pub trait SongFavorites: Send + Sync {
    /// Favorites `track`, a song of the account's own catalog with its id and title, keeping
    /// the text it carries. A song of another service, a file or a station is refused unsent.
    async fn save_song(&self, track: &Track) -> Result<()>;
}

/// The account keeps listening history across devices, separate from any local play log.
/// Only catalog songs the provider agrees to sync travel through it; local files, radio
/// stations, foreign tracks and playlist origins never do.
#[async_trait]
pub trait HistorySync: Send + Sync {
    /// Whether `track` is eligible to be synced to this provider's history.
    fn syncs_track(&self, track: &Track) -> bool;

    /// Reads the account's synced listening history, newest first, up to
    /// [`crate::sync::HISTORY_LIMIT`] entries, along with the current server generation.
    async fn history(&self) -> Result<HistorySnapshot>;

    /// Appends `items` (1 to [`crate::sync::HISTORY_BATCH_LIMIT`]) against `generation`,
    /// returning the server's resulting generation. Fails with [`crate::sync::StaleHistory`]
    /// in the error chain when `generation` is stale.
    async fn push_history(&self, generation: u64, items: &[HistoryEntry]) -> Result<u64>;

    /// Removes the history entry identified by `id`, returning the server's resulting generation.
    async fn delete_history_entry(&self, id: &str) -> Result<u64>;

    /// Clears the account's synced listening history, returning the server's new generation.
    async fn clear_history(&self) -> Result<u64>;
}

/// The account keeps active playback state and queue window across devices. Only catalog songs
/// the provider agrees to sync travel through it; local files, radio stations, foreign tracks
/// and playlist origins never do.
#[async_trait]
pub trait PlaybackSync: Send + Sync {
    /// Whether `track` is eligible to be synced to this provider's playback state.
    fn syncs_track(&self, track: &Track) -> bool;

    /// Reads the account's current synced playback state, or `None` when none has been saved.
    async fn playback(&self) -> Result<Option<PlaybackSnapshot>>;

    /// Replaces the account's synced playback state against `update.base_revision`, returning
    /// the new positive revision. Fails with [`crate::sync::StalePlayback`] in the error chain
    /// when `base_revision` is stale.
    async fn put_playback(&self, update: &PlaybackWrite) -> Result<u64>;

    /// Updates only the playback position against `update.base_revision` for `update.device_id`,
    /// returning the new positive revision. Fails with [`crate::sync::StalePlayback`] in the
    /// error chain when `base_revision` is stale or another device owns the playback state.
    async fn patch_playback(&self, update: &PlaybackPosition) -> Result<u64>;
}

/// The account can listen together with other Musicat accounts through a listen together
/// server. The server trusts only the account a ticket names, so every connection starts with a
/// fresh one; a ticket is good for one connection and about a minute.
#[async_trait]
pub trait ListenTogether: Send + Sync {
    /// Asks for a ticket that shows the others `name` and the public https `picture`.
    async fn ticket(&self, name: Option<&str>, picture: Option<&str>) -> Result<ListenTicket>;
}

/// A signed ticket for the listen together server and the address to hand it to.
#[derive(Clone)]
pub struct ListenTicket {
    /// The server's WebSocket address, `wss://` outside a development setup.
    pub url: String,
    pub ticket: String,
}

/// The longest name a listener is shown by in a listen together session, in characters.
pub const LISTENER_NAME: usize = 64;
/// The longest picture or cover address passed on in a listen together session, in bytes.
pub const SHARED_PICTURE: usize = 1024;

/// The name the others in a listen together session are shown for `name`: without control
/// characters or surrounding whitespace and cut to `LISTENER_NAME` characters, or `None` when
/// nothing is left. The Musicat API and the listen together server clean names the same way.
pub fn listener_name(name: &str) -> Option<String> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name: String = name.trim().chars().take(LISTENER_NAME).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Whether `url` is a picture or cover a listen together session may pass on: an https address
/// of at most `SHARED_PICTURE` bytes with a host, no credentials, and nothing but printable ASCII
/// other than quotes and backslashes. The Musicat API and the listen together server hold
/// pictures and covers to the same rule.
pub fn shared_picture(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    url.len() <= SHARED_PICTURE
        && !host.is_empty()
        && !host.contains('@')
        && url
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
}

impl ListenTicket {
    /// Whether a ticket may be handed to `url`: a `wss://` address, or `ws://` only to this
    /// computer, as for a server run while developing. An address with credentials, whitespace or
    /// no host never is, so a ticket never crosses the network in the clear.
    pub fn safe_url(url: &str) -> bool {
        let (rest, encrypted) = match (url.strip_prefix("wss://"), url.strip_prefix("ws://")) {
            (Some(rest), _) => (rest, true),
            (None, Some(rest)) => (rest, false),
            (None, None) => return false,
        };
        if !url.bytes().all(|byte| byte.is_ascii_graphic()) {
            return false;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.contains('@') {
            return false;
        }
        let host = match authority.strip_prefix('[') {
            Some(bracketed) => match bracketed.split_once(']') {
                Some((host, port)) if port.is_empty() || port.starts_with(':') => host,
                _ => return false,
            },
            None => authority
                .rsplit_once(':')
                .map_or(authority, |(host, _)| host),
        };
        if host.is_empty() {
            return false;
        }
        encrypted
            || host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }
}

/// Prints the address alone, so a ticket never reaches a log.
impl std::fmt::Debug for ListenTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenTicket")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// A playlist can be made public or private.
#[async_trait]
pub trait PlaylistVisibility: Send + Sync {
    async fn set_playlist_public(&self, playlist_id: &str, public: bool) -> Result<()>;
}

/// What a listener asks to change about an owned playlist's details. Fields left as `None` stay
/// as the provider holds them; `Some(None)` on `description` clears it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistPatch {
    pub name: Option<String>,
    /// `None` leaves the description unchanged, `Some(None)` clears it, and `Some(Some(text))`
    /// sets it.
    pub description: Option<Option<String>>,
}

impl PlaylistPatch {
    /// Whether the patch leaves every field unchanged.
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.description.is_none()
    }
}

/// The listener can edit an owned playlist's name and description and delete it against the
/// revision they last saw, so a change made elsewhere is refused rather than overwritten.
#[async_trait]
pub trait PlaylistManagement: Send + Sync {
    /// Whether this account owns and can edit or delete `playlist_id`. A provider that also
    /// browses an outside catalogue returns `false` for that catalogue's playlist ids.
    fn manages(&self, playlist_id: &str) -> bool {
        let _ = playlist_id;
        true
    }

    /// The longest playlist name this provider keeps, counted in UTF-16 units.
    fn name_limit(&self) -> usize {
        200
    }

    /// The longest playlist description this provider keeps, counted in UTF-16 units.
    fn description_limit(&self) -> usize {
        500
    }

    /// Changes the fields `patch` names on `playlist_id` against `base_revision`, the revision
    /// the listener saw when they started editing, and answers the full playlist afterwards.
    /// Returns an error carrying [`crate::Conflict`] when the revision is stale, or
    /// [`crate::Gone`] when the playlist no longer exists.
    async fn update_playlist(
        &self,
        playlist_id: &str,
        base_revision: Option<&[u8]>,
        patch: &PlaylistPatch,
    ) -> Result<crate::PlaylistDetail>;

    /// Deletes `playlist_id` against `base_revision`, the revision the listener saw when they
    /// opened the confirmation. Returns an error carrying [`crate::Conflict`] when the revision
    /// is stale, or [`crate::Gone`] when the playlist no longer exists.
    async fn delete_playlist(&self, playlist_id: &str, base_revision: Option<&[u8]>) -> Result<()>;
}

/// The listener can give an owned managed playlist a cover of their own and take it off again
/// against the revision they last saw, so a change made elsewhere is refused rather than
/// overwritten.
#[async_trait]
pub trait ManagedPlaylistCovers: Send + Sync {
    /// Replaces the cover of `playlist_id` with `image` against `base_revision`, or removes the
    /// custom cover when `image` is `None`, and answers the full playlist afterwards. Returns an
    /// error carrying [`crate::Conflict`] when the revision is stale, or [`crate::Gone`] when the
    /// playlist no longer exists.
    async fn change_cover(
        &self,
        playlist_id: &str,
        base_revision: Option<&[u8]>,
        image: Option<&[u8]>,
    ) -> Result<crate::PlaylistDetail>;
}

/// The listener files playlists into folders, which may nest, as on Spotify.
#[async_trait]
pub trait PlaylistFolders: Send + Sync {
    /// The library's folders and playlists as ids, in the provider's order. A playlist the
    /// library lists but this leaves out sits at the top level.
    async fn playlist_outline(&self) -> Result<Vec<OutlineEntry>>;
}

/// The listener makes, renames and deletes playlist folders and moves playlists and folders
/// between them. Every change is made on the account at once.
#[async_trait]
pub trait FolderEdits: Send + Sync {
    /// Makes an empty folder called `name` inside `parent`, or at the top level, and answers
    /// its id.
    async fn create_folder(&self, name: &str, parent: Option<&ItemId>) -> Result<ItemId>;

    async fn rename_folder(&self, folder: &ItemId, name: &str) -> Result<()>;

    /// Deletes `folder`. A provider may delete whatever still sits inside along with it, so the
    /// caller moves that out first.
    async fn delete_folder(&self, folder: &ItemId) -> Result<()>;

    /// Moves `entry` to the end of `folder`, or to the top level when `folder` is `None`. A
    /// folder never moves into itself or a folder inside it, which the caller rules out.
    async fn move_to_folder(&self, entry: &Filed, folder: Option<&ItemId>) -> Result<()>;

    /// Whether `entry` can go into a folder at all. Most can, but a provider may list things
    /// beside its playlists that it never files, such as a Tidal mix.
    fn files(&self, entry: &Filed) -> bool {
        let _ = entry;
        true
    }
}

/// The listener can create a smart playlist and change an owned one's rules.
#[async_trait]
pub trait SmartPlaylists: Send + Sync {
    /// Reads one playlist's smart rules and edit bookkeeping.
    async fn smart_playlist(&self, playlist_id: &str) -> Result<SmartPlaylist>;

    /// Creates a smart playlist called `name` from `rules` and answers its id.
    async fn create_smart_playlist(&self, name: &str, rules: &SmartRules) -> Result<String>;

    /// Writes the fields `update` names and answers how the playlist reads after the write.
    /// Fields the update leaves as `None` keep their values.
    async fn update_smart_playlist(
        &self,
        playlist_id: &str,
        update: SmartPlaylistUpdate,
    ) -> Result<SmartPlaylist>;

    /// The fields and operators the provider's rules take.
    fn vocabulary(&self) -> RuleVocabulary {
        RuleVocabulary::NAVIDROME
    }
}

/// The server makes a public link to an item on request. Callers ask only when
/// `MusicApi::share_url` has no link.
#[async_trait]
pub trait ServerShares: Send + Sync {
    /// Whether a public link can be requested for this particular item.
    fn can_share(&self, kind: MediaKind, id: &str) -> bool;

    /// A public link to `id`, reusing one the server already made for the same item.
    async fn server_share(&self, kind: MediaKind, id: &str) -> Result<String>;
}

/// The listener's library is apart from their favorites, and tracks and albums are put into it
/// and taken out, as on Apple Music. An artist is never added, since a library artist is one
/// whose music is there.
#[async_trait]
pub trait EditableLibrary: Send + Sync {
    async fn set_in_library(&self, kind: MediaKind, id: &str, present: bool) -> Result<()>;
}

/// The provider's tracks are files whose tags the listener can read and rewrite.
#[async_trait]
pub trait TagEditing: Send + Sync {
    async fn track_tags(&self, track_id: &str) -> Result<TrackTags>;
    /// Writes `tags` into the track's file. With `keep_dates` every file the edit rewrites keeps
    /// the modification time it had, so a library sorted by date added holds its order. A new
    /// date goes to the album's other files too, and a save that fails after some of them took
    /// it carries [`PartialAlbumDate`] in its error, since those files did change.
    async fn set_track_tags(&self, track_id: &str, tags: TrackTags, keep_dates: bool)
    -> Result<()>;
}

/// How many other files of an album took a new date before the save of the edited file itself
/// failed. Those files did change, so the library has to read them again, and saving again
/// finishes the edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartialAlbumDate {
    pub dated: usize,
}

impl std::fmt::Display for PartialAlbumDate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} other files of the album already had their date changed",
            self.dated
        )
    }
}

/// The provider's tracks are files the listener can delete from disk.
#[async_trait]
pub trait FileDeletion: Send + Sync {
    async fn delete_track_file(&self, track_id: &str) -> Result<()>;
}

/// Playlists can be read from and written to M3U files.
#[async_trait]
pub trait PlaylistFiles: Send + Sync {
    /// Reads the M3U or M3U8 playlist at `path`, or gathers the folder at `path` with every
    /// folder inside it, into a new playlist named after what was picked. A file the library
    /// does not hold is left out and counted.
    async fn import_playlist(&self, path: &Path) -> Result<ImportedPlaylist>;

    /// Writes a playlist to `path` as M3U8.
    async fn export_playlist(&self, playlist_id: &str, path: &Path) -> Result<()>;
}

/// The provider knows sections of a track that are not music, such as a sponsor read in a
/// video, so playback can skip them.
#[async_trait]
pub trait SkipSegments: Send + Sync {
    /// The sections to skip in `track_id`, a provider id of this provider's.
    async fn skip_segments(&self, track_id: &str) -> Result<Vec<SkipSegment>>;
}

/// The service marks songs made by AI, so the queue can leave them out when the listener asks
/// for that.
#[async_trait]
pub trait AiMarks: Send + Sync {
    /// The ids of those `tracks` the service marks as made by AI. Every track is this
    /// provider's. A track the service says nothing about counts as made by people.
    async fn made_by_ai(&self, tracks: &[Track]) -> Result<Vec<TrackId>>;
}

/// The service classifies track ids as songs or videos, so the app can separate music videos from
/// studio tracks when a catalogue listing does not say.
#[async_trait]
pub trait TrackClassification: Send + Sync {
    /// Classifies `ids` and returns only confirmed [`ContentKind::Song`] and
    /// [`ContentKind::Video`] results. Unknown, pending or ineligible ids are omitted.
    async fn classify(&self, ids: &[TrackId]) -> Result<Vec<(TrackId, ContentKind)>>;
}

/// Artists can carry a biography, so artist and song pages show an About the artist card. A
/// provider without it, such as a folder of local files, has nothing to put on that card.
pub struct ArtistBios;

/// Tracks carry a play count worth a column of its own.
pub struct Playcounts;

/// The server converts tracks on request, as [`crate::Transcode`] asks.
pub struct Transcodes;

/// Played tracks can be kept in the [`crate::vault`], so playing one again downloads nothing.
pub struct Keeps;

/// Tracks can be downloaded. Whether a download then plays with no network is up to the
/// player, through [`crate::Player::plays_offline`].
pub struct Downloads;

/// Downloads are kept as plain audio files another player opens, in a folder the listener can
/// open. Only a service whose bytes carry no protection of their own does this.
pub struct PlainDownloads;

/// A playlist listing or a lookup of tracks by id that succeeds holds everything: an empty
/// listing means an empty playlist, and a track missing from a lookup is gone. Without it, an
/// empty answer is taken for a failure and changes nothing.
pub struct WholeAnswers;

/// The home feed brings no Quick picks of its own, as a guest of a public catalogue gets none.
/// When the library has no songs to mix either, the app takes Quick picks from the playable
/// songs already on the feed's shelves rather than show none.
pub struct ShelfPicks;

/// The stream levels the service serves, best first. Without it there is nothing to choose
/// between, so the setting stays hidden.
pub struct Qualities(pub &'static [Offer]);

/// The kinds of page the provider lets the app read while the pointer only rests on a link to
/// one. A provider registers it only for pages it reads plainly: no request per row, no burst a
/// service bans a network for, and nothing it starts or writes on its side. Without it nothing
/// is read ahead.
pub struct ReadsAhead(pub &'static [crate::MediaKind]);

impl ReadsAhead {
    /// Whether a page of `kind` may be read ahead.
    pub fn covers(&self, kind: crate::MediaKind) -> bool {
        self.0.contains(&kind)
    }
}

/// Reads a playlist while the pointer only rests on a link to it, within bounds the read a page
/// makes on opening does not keep. A provider that reads playlists ahead registers it, and a
/// playlist is read ahead only through it.
#[async_trait]
pub trait PlaylistAhead: Send + Sync {
    /// The playlist `id` with all its songs, or `None` when it holds more than `rows` songs or
    /// reading it would first have to renew the sign-in. It stops reading once the playlist
    /// shows more than `rows`, and never answers part of one.
    async fn playlist_ahead(&self, id: &str, rows: usize) -> Result<Option<crate::PlaylistDetail>>;
}

/// The initial interval between starting downloads, adjusted according to provider responses.
/// A nonzero interval limits downloads to one at a time.
pub struct DownloadGap(pub Duration);

/// The library's Songs page comes in the order its songs were added but carries no date for
/// each, and this says which end is newest. The page then sorts by Date added through that
/// order and shows no Date added column.
pub struct SongArrival(pub Arrival);

/// The same as [`SongArrival`], for the songs of a playlist the listener owns. Anyone else's
/// playlist keeps the order its curator gave it.
pub struct PlaylistArrival(pub Arrival);

/// The provider keeps a profile of each of its artists apart from the songs, filled in the
/// background from outside sources. A page shows what the songs already say at once and the
/// profile once it lands.
#[async_trait]
pub trait ArtistProfiles: Send + Sync {
    /// The profile of the artist with the provider's `artist_id`, as far as it is known now, or
    /// `None` when the provider keeps none for it. Asking also tells the provider someone is
    /// looking, so it may hurry the rest: ask again while [`Enrichment::is_pending`].
    async fn artist_dossier(&self, artist_id: &str) -> Result<Option<ArtistDossier>>;

    /// The provider's id for an artist of another service, kind `service`, credited as `name`
    /// and known to that service by `id` when it gave one, so its credit links to a profile the
    /// provider keeps. `None` for a service the provider keeps no profiles for.
    fn outside_artist(&self, service: &str, id: Option<&str>, name: &str) -> Option<ItemId>;

    /// The artist of another service that `artist_id` names, when it is one this provider
    /// minted with that service's own id for the artist. A credit that carried only a name
    /// answers `None`, so nothing is looked up for whoever else shares the name.
    fn outside_source(&self, artist_id: &ItemId) -> Option<OutsideArtist>;

    /// Whether this account may link the provider's artists to artists of other services,
    /// which only the library's owner may. It decides only what is offered: the provider checks
    /// again on every change.
    fn links_outside(&self) -> bool;

    /// Links the artist whose profile id is `profile` to `source` for sure, as the owner
    /// decides it, so its page shows what that service says of the artist. The service's artist
    /// moves off any other profile it was linked to, and a link the owner turned down stays down
    /// for every other artist.
    async fn link_outside(&self, profile: &str, source: &OutsideArtist) -> Result<()>;
}

/// An artist of an outside service's public catalog: the service's kind, the same for each of
/// its accounts, and the service's own id for the artist.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutsideArtist {
    pub service: String,
    pub id: String,
}

/// What a provider knows about one artist beyond its songs. Every piece names where it came
/// from, so a page can credit it the way its licence asks.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtistDossier {
    /// The provider's stable id of the artist, which outlives renames and corrections.
    pub id: String,
    /// The provider's id of the artist's own page, which every way of opening the same artist
    /// leads to, such as the credit of a song of another service that the profile is linked to.
    pub page: Option<ItemId>,
    pub name: String,
    pub enrichment: Enrichment,
    pub biography: Option<Attributed>,
    /// A portrait address, credited to its author under its licence.
    pub portrait: Option<Attributed>,
    /// What kind of artist it is (a person, a group), as the source words it.
    pub kind: Option<String>,
    pub area: Option<String>,
    /// When the artist began and, when it has, stopped, as dates or years.
    pub active: Option<(String, Option<String>)>,
    pub links: Vec<ArtistLink>,
    /// The kind, place, years and links came through a match the provider made as a best guess,
    /// so they may belong to another artist of the same name. False says only that the match
    /// was not a guess, not that anyone confirmed it.
    pub tentative: bool,
    /// The artist's own ids on outside services, each linked for sure rather than guessed, so
    /// a page opened from the library can show what those services say of the same artist.
    pub sources: Vec<OutsideArtist>,
}

/// A text or address from a named source, with what the source asks a page to show beside it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Attributed {
    pub value: String,
    /// The source's name as shown, such as `Wikipedia`.
    pub source: String,
    pub license: Option<String>,
    /// Where the licence can be read, which a credit links to.
    pub license_url: Option<String>,
    /// Who to credit, as the source words it.
    pub attribution: Option<String>,
    /// The page the value was read from, which a credit links to.
    pub page: Option<String>,
    /// The value came through a best-guess match of the artist, so it may be about another
    /// artist of the same name. A correction the provider's owner made never is.
    pub tentative: bool,
    /// The provider's owner set the value by hand, so it wins over what any source says.
    pub owner: bool,
}

/// A page about the artist elsewhere. `kind` is the source's word for it, such as `official`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtistLink {
    pub kind: String,
    pub url: String,
}

/// How far a provider got filling in a profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Enrichment {
    /// Nothing has been asked yet, or the provider does not say.
    #[default]
    Unknown,
    /// Waiting for its turn, or being looked up now.
    Pending,
    /// A source could not be reached; it will be asked again later.
    Retrying,
    /// Looked up. What was found is in the profile.
    Done,
    /// No source knows the artist, or none could tell which artist it is. Not asked again soon.
    Missing,
    /// The owner turned lookups off, or this artist may not be named to outside sources.
    Off,
}

impl Enrichment {
    /// Whether asking again soon may bring more: the profile is waiting for its turn, or for
    /// another try at a source that could not be reached.
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Pending | Self::Retrying)
    }
}

/// The provider is a public streaming service, so a scrobbled listen can name the service and
/// link to the track's page. A library of the listener's own, on disk or on their own server,
/// leaves it out, since ListenBrainz asks that such a listen name no service.
pub struct PublicService {
    /// The service's canonical domain, the way ListenBrainz names services, such as
    /// `spotify.com`.
    pub domain: &'static str,
    /// Which of the service's own ids a listen carries beside the track's page.
    pub ids: ServiceIds,
}

/// The ids of a [`PublicService`] that ListenBrainz keeps apart from the page of a listen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceIds {
    /// Only the page.
    Page,
    /// Spotify's links to the track, its album and its artists.
    Spotify,
    /// The YouTube video id, which is the track's own id.
    YouTube,
}

impl Feature for dyn Radio {}
impl Feature for dyn Comments {}
impl Feature for dyn CollectionRadio {}
impl Feature for dyn NewReleases {}
impl Feature for dyn EditorsPicks {}
impl Feature for dyn ShelfPages {}
impl Feature for dyn Pins {}
impl Feature for dyn PlaylistCovers {}
impl Feature for dyn PlaylistMigrations {}
impl Feature for dyn PlaylistInsert {}
impl Feature for dyn PlaylistOrder {}
impl Feature for dyn SongIdentity {}
impl Feature for dyn OutsideInPlaylists {}
impl Feature for dyn PlaylistImport {}
impl Feature for dyn SongFavorites {}
impl Feature for dyn HistorySync {}
impl Feature for dyn PlaybackSync {}
impl Feature for dyn ListenTogether {}
impl Feature for dyn PlaylistVisibility {}
impl Feature for dyn PlaylistManagement {}
impl Feature for dyn ManagedPlaylistCovers {}
impl Feature for dyn PlaylistFolders {}
impl Feature for dyn FolderEdits {}
impl Feature for dyn SmartPlaylists {}
impl Feature for dyn ServerShares {}
impl Feature for dyn EditableLibrary {}
impl Feature for dyn TagEditing {}
impl Feature for dyn FileDeletion {}
impl Feature for dyn PlaylistFiles {}
impl Feature for dyn SkipSegments {}
impl Feature for dyn AiMarks {}
impl Feature for dyn TrackClassification {}
impl Feature for dyn ArtistProfiles {}
impl Feature for dyn RecordingSearch {}
impl Feature for dyn UploadSearch {}
impl Feature for dyn ListCards {}
impl Feature for dyn PlaylistAhead {}
impl Feature for Playcounts {}
impl Feature for Transcodes {}
impl Feature for Keeps {}
impl Feature for Downloads {}
impl Feature for PlainDownloads {}
impl Feature for WholeAnswers {}
impl Feature for ShelfPicks {}
impl Feature for Qualities {}
impl Feature for DownloadGap {}
impl Feature for SongArrival {}
impl Feature for PlaylistArrival {}
impl Feature for PublicService {}
impl Feature for ReadsAhead {}
impl Feature for ArtistBios {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        Downloads, Features, Keeps, LISTENER_NAME, ListenTicket, listener_name, shared_picture,
    };

    /// A session built on another's takes back one thing that one offers and keeps the rest.
    #[test]
    fn a_feature_taken_back_is_no_longer_offered() {
        let offered = Features::default().fact(Keeps).fact(Downloads);
        let kept = offered.clone().without::<Keeps>();
        assert!(!kept.has::<Keeps>() && kept.get::<Keeps>().is_none());
        assert!(kept.has::<Downloads>());
        assert!(offered.has::<Keeps>());
        let again = kept.without::<Keeps>().with(Arc::new(Keeps));
        assert!(again.has::<Keeps>());
    }

    /// Names lose control characters and surrounding whitespace of any kind, and a picture is
    /// passed on only as a plain public https address, as the API and the server hold them.
    #[test]
    fn names_and_pictures_follow_the_shared_rule() {
        assert_eq!(
            listener_name("\u{2003}Al\u{7}ice\u{85}\n").as_deref(),
            Some("Alice")
        );
        assert_eq!(listener_name(" \u{7} "), None);
        assert_eq!(
            listener_name(&"n".repeat(200)).unwrap().chars().count(),
            LISTENER_NAME
        );
        assert!(shared_picture("https://example.com/a.png?s=1#x"));
        for url in [
            "http://example.com/a.png",
            "https://user:pass@example.com/a.png",
            "https:///a.png",
            "https://example.com/a\u{a0}b.png",
            "https://example.com/a\u{2028}b.png",
            "https://example.com/a\u{7}.png",
            "https://example.com/a\"b.png",
            "https://example.com\\@evil.example/a.png",
        ] {
            assert!(!shared_picture(url), "{url:?} must not pass");
        }
        assert!(!shared_picture(&format!("https://{}", "a".repeat(1024))));
    }

    /// A ticket goes only to an encrypted address, or in the clear to this computer alone.
    #[test]
    fn tickets_never_cross_the_network_in_the_clear() {
        for url in [
            "wss://together.example.com/ws",
            "wss://together.example.com:8443/ws",
            "ws://127.0.0.1:8080/ws",
            "ws://127.1.2.3/ws",
            "ws://localhost:8080",
            "ws://[::1]:8080/ws",
        ] {
            assert!(ListenTicket::safe_url(url), "{url} should pass");
        }
        for url in [
            "ws://together.example.com/ws",
            "ws://10.0.0.2:8080/ws",
            "ws://[::2]/ws",
            "ws://127.0.0.1@evil.example/ws",
            "wss://user:pass@together.example.com/ws",
            "wss:///ws",
            "wss://together.example.com/a b",
            "https://together.example.com/ws",
            "ws://localhost.evil.example/ws",
        ] {
            assert!(!ListenTicket::safe_url(url), "{url} should not pass");
        }
    }
}
