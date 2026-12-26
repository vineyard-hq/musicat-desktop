use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, hash_map};
use std::future::Future;
use std::hash::{BuildHasherDefault, DefaultHasher, Hash, Hasher};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use gpui::{App, Context, Entity, SharedString, Task};
use music::features::{
    EditableLibrary, FolderEdits, ManagedPlaylistCovers, OutsideInPlaylists, Pins, PlaylistCovers,
    PlaylistFiles, PlaylistFolders, PlaylistManagement, PlaylistMigrations, PlaylistOrder,
    PlaylistPatch, PlaylistVisibility, SmartPlaylists, SongArrival, SongFavorites, SongIdentity,
};
use music::{
    Album, Arrival, Catalog, Feature, Features, ImportedPlaylist, ItemId, MediaKind, MusicApi,
    Page, Pages, PinTargetKind, Playlist, PlaylistDetail, SavedArtist, ScanDepth, Shape, Track,
    TrackId,
};
use tokio::io::AsyncReadExt as _;
use tokio::sync::{Semaphore, oneshot};

use crate::outline::{Filed, Outline, OutlineChange};
use crate::session::folder_name;
use crate::snapshot::{Kind, Remembered, Snapshots};
use crate::{
    Io, Network, Outcome, Session, SessionEvent, SessionState, Target, Toast, Toasts, join, mosaic,
};

const FATAL: [LibraryPart; 3] = [
    LibraryPart::Tracks,
    LibraryPart::Playlists,
    LibraryPart::Albums,
];
const FATAL_LOCAL: [LibraryPart; 2] = [LibraryPart::Tracks, LibraryPart::Albums];
/// The minimum number of rows a swap or snapshot write must handle to request a heap trim.
const TRIM_ROWS: usize = 2_000;
/// How long a confirmed folder change is played over the provider's listings. Apple's catch up
/// within about five minutes, so a change still missing after this was undone somewhere else.
const SETTLING: Duration = Duration::from_secs(15 * 60);
/// How often the pins are read again from a provider that does not say when they change.
const PIN_POLL: Duration = Duration::from_secs(60);
/// How long the listener can pause between moves in a playlist before its new order is written.
const REORDER_PAUSE: Duration = Duration::from_millis(1200);
/// How soon a new order waiting on another playlist change tries again.
const REORDER_RETRY: Duration = Duration::from_millis(300);
/// How soon local hold reconciliation retries after a store read failure or scan mismatch.
const LOCAL_SYNC_RETRY: Duration = Duration::from_millis(300);
/// How long a pause in the favorite answers waits before the library announces it, so
/// favoriting many items at once announces once instead of once per item.
const SETTLE_PAUSE: Duration = Duration::from_millis(100);
/// How long a refresh waits on a library load under way before it takes the load for stalled
/// and starts another. A whole library the provider answers slowly still lands well within it.
const LOAD_PATIENCE: Duration = Duration::from_secs(60);
/// How often a refresh waiting on a load looks whether that load has ended.
const LOAD_CHECK: Duration = Duration::from_millis(250);
/// The largest cover file read before passing bytes to a managed provider, matching
/// `music::cover::check_file`'s 40 MiB cap so a huge or growing file fails before any write.
const MAX_COVER_BYTES: u64 = 40 * 1024 * 1024;

/// Lets a few playlists have their contents or mosaic covers read at a time. A library asks for
/// all of its playlists at once. Each read holds every track of its playlist until it is cut down,
/// and unchecked reads would spend the provider's request budget before the liked songs load.
static READS: Semaphore = Semaphore::const_new(4);

/// Which provider a library page, an id or a playlist belongs to. The streaming shelf follows
/// the signed-in provider; the local shelf follows the imported folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shelf {
    Streaming,
    Local,
}

impl Shelf {
    /// The shelf an album, artist, playlist or genre belongs to.
    pub fn of(id: &ItemId) -> Self {
        match id.is_local() {
            true => Self::Local,
            false => Self::Streaming,
        }
    }

    /// The shelf a track belongs to. A station counts as streaming, though no shelf keeps one.
    /// An outside song has none: it belongs to a service the listener is not signed in to, so
    /// nothing about it may be asked of the signed-in account.
    pub fn of_track(id: &TrackId) -> Option<Self> {
        match id {
            TrackId::Local(_) => Some(Self::Local),
            TrackId::Provider(_) | TrackId::Station(_) => Some(Self::Streaming),
            TrackId::Outside(_) => None,
        }
    }

    pub fn local(self) -> bool {
        self == Self::Local
    }

    /// Wraps an id the provider on this shelf just handed back, such as a new playlist's.
    pub fn id(self, id: impl AsRef<str>) -> ItemId {
        match self {
            Self::Streaming => ItemId::provider(id),
            Self::Local => ItemId::local(id),
        }
    }

    /// What a log line calls the shelf.
    fn name(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Local => "local",
        }
    }

    fn slot(self) -> usize {
        match self {
            Self::Streaming => 0,
            Self::Local => 1,
        }
    }

    /// The parts whose joint failure marks the whole shelf failed, rather than one problem.
    fn fatal(self) -> &'static [LibraryPart] {
        match self {
            Self::Streaming => &FATAL,
            Self::Local => &FATAL_LOCAL,
        }
    }
}

/// Everything the library holds for one shelf. On a `Shape::Saved` shelf the lists in `state`
/// are the favorites; on a `Shape::Catalog` shelf they are the whole catalog and `starred`
/// carries the favorites beside them.
struct Held {
    shape: Shape,
    /// Which end of the provider's song list holds the latest addition, when that list has no
    /// dates. A song added here goes in at that end, so it sits where a reload would put it.
    arrival: Option<Arrival>,
    state: LibraryState,
    awaited: Vec<LibraryPart>,
    /// How many rows each part will have once it has all arrived, for the parts whose
    /// provider said so on the first page. Absent, the rows so far are the count.
    expected: HashMap<LibraryPart, usize>,
    /// The parts whose rows come from the last run's snapshot rather than from this run's
    /// provider. The part's real rows replace them once they have all arrived.
    stale: HashSet<LibraryPart>,
    starred: Starred,
    /// Keeps the latest pending favorite edit per track in request order, with `None` for removal.
    /// A load reapplies these edits and takes over once it can read the confirmed changes.
    edits: Vec<(TrackId, Option<Track>)>,
    /// Whether the favorite songs of a `Shape::Catalog` shelf are still being read.
    starring: bool,
    tasks: Vec<Task<()>>,
    /// When the last load started, so a refresh can tell a load worth waiting for from one
    /// that has stalled.
    started: Option<Instant>,
    /// The refresh asked for while a load was under way, which runs once that load ends.
    again: Option<Task<()>>,
    /// A summary overlapped a removal after a hard refresh cleared the visible count.
    retry_listing: bool,
    /// How the provider files the shelf's playlists into folders. Empty for a provider
    /// without folders, and until the first read of them lands.
    outline: Outline,
    outlining: Option<Task<()>>,
    /// Folder changes the provider confirmed but may not list yet, with when each was made.
    /// Every outline read plays them over the listing until it shows them or they expire.
    unlisted: Vec<(Instant, OutlineChange)>,
    /// The account whose snapshot the shelf started from, until the shelf is cleared. A shelf
    /// primed before any account signed in is checked against the one that does.
    primed_for: Option<String>,
    /// The `<provider>/<account>` scope the shelf's loaded or primed rows belong to.
    owner: Option<String>,
}

impl Held {
    /// The folder changes the provider may not list yet, oldest first, once the expired ones are
    /// dropped.
    fn still_unlisted(&mut self) -> Vec<OutlineChange> {
        self.unlisted.retain(|(made, _)| made.elapsed() < SETTLING);
        self.unlisted
            .iter()
            .map(|(_, change)| change.clone())
            .collect()
    }

    fn empty(shape: Shape) -> Self {
        Self {
            shape,
            arrival: None,
            state: LibraryState::Empty,
            awaited: Vec::new(),
            expected: HashMap::new(),
            stale: HashSet::new(),
            starred: Starred::default(),
            edits: Vec::new(),
            starring: false,
            tasks: Vec::new(),
            started: None,
            again: None,
            retry_listing: false,
            outline: Outline::default(),
            outlining: None,
            unlisted: Vec::new(),
            primed_for: None,
            owner: None,
        }
    }

    /// Whether the shelf's rows belong to `scope` (`<provider>/<account>`). The local shelf
    /// belongs to this computer rather than to any account.
    fn owns(&self, shelf: Shelf, scope: Option<&str>) -> bool {
        match shelf {
            Shelf::Local => true,
            Shelf::Streaming => matches!(
                (self.owner.as_deref(), scope),
                (Some(owner), Some(scope)) if owner == scope
            ),
        }
    }

    /// Clears the shelf when a streaming load switches away from an earlier owner, then records
    /// `owner` so stale rows stay only across same-owner refreshes.
    fn adopt_owner(&mut self, shelf: Shelf, shape: Shape, owner: Option<String>) -> bool {
        let changed = shelf == Shelf::Streaming && self.owner.is_some() && self.owner != owner;
        if changed {
            self.clear(shape);
        }
        self.owner = owner;
        changed
    }

    /// Whether a load is still reading from the provider and young enough to wait for. One
    /// older than [`LOAD_PATIENCE`] has likely stalled on a dead connection, so a refresh
    /// replaces it instead.
    fn loading(&self) -> bool {
        self.started
            .is_some_and(|started| started.elapsed() < LOAD_PATIENCE)
            && self.tasks.iter().any(|task| !task.is_ready())
    }

    /// Whether a load that may replace the favorite songs is under way, which is when the
    /// changes made to them have to be laid over what it reads.
    fn reading_favorites(&self) -> bool {
        match self.shape {
            Shape::Saved => self.awaited.contains(&LibraryPart::Tracks),
            Shape::Catalog(_) => self.starring,
        }
    }

    /// Apply favorite edits to a refreshed list and keep the pending ones for the next refresh,
    /// which may have started before they were answered.
    /// On undated lists, favoriting a song again moves it to the newest end.
    fn reapply_edits(&mut self, pending: impl Fn(&TrackId) -> bool) {
        let undated = self.arrival;
        let arrival = undated.unwrap_or(Arrival::OldestFirst);
        let edits = std::mem::take(&mut self.edits);
        self.edits
            .extend(edits.iter().filter(|(id, _)| pending(id)).cloned());
        let Some(favorites) = self.favorites_mut() else {
            return;
        };
        for (id, edit) in edits {
            let tracks = &mut *favorites.tracks;
            let held = |track: &Track| track.id.as_ref() == Some(&id);
            match (edit, tracks.iter().position(held), undated) {
                (Some(track), None, _) => arrival.admit(tracks, track),
                (Some(_), Some(at), Some(arrival)) => {
                    let row = tracks.remove(at);
                    arrival.admit(tracks, row);
                }
                (Some(_), Some(_), None) => {}
                (None, _, _) => tracks.retain(|track| !held(track)),
            }
        }
    }

    fn clear(&mut self, shape: Shape) {
        *self = Self::empty(shape);
    }

    fn ready(&self) -> Option<&Ready> {
        match &self.state {
            LibraryState::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    fn ready_mut(&mut self) -> Option<&mut Ready> {
        match &mut self.state {
            LibraryState::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    /// Whether songs or albums are arriving here page by page with no snapshot shown in their
    /// place. Each such page grows the rows in place, which copies them whole while anything
    /// else still shares them, so a background reader should leave the shelf alone until then.
    /// A primed shelf awaits every part before any load starts, so only a running load counts.
    fn filling(&self) -> bool {
        !self.tasks.is_empty()
            && [LibraryPart::Tracks, LibraryPart::Albums]
                .into_iter()
                .any(|part| self.awaited.contains(&part) && !self.stale.contains(&part))
    }

    /// The favorite songs in the provider's order, when all of them are here: this run's once the
    /// last page is in, or the last run's snapshot until then. `None` while only some have
    /// arrived, when reading them failed, and when there are none.
    fn whole_favorites(&self) -> Option<Arc<Vec<Track>>> {
        let tracks = match self.shape {
            Shape::Saved => {
                let ready = self.ready()?;
                // a snapshot stands whole while this run's pages come in behind it
                let arriving = self.awaited.contains(&LibraryPart::Tracks)
                    && !self.stale.contains(&LibraryPart::Tracks);
                let failed = ready
                    .problems
                    .iter()
                    .any(|problem| problem.part == LibraryPart::Tracks);
                if arriving || failed {
                    return None;
                }
                &ready.tracks
            }
            // the starred songs land whole, from a snapshot or in one read
            Shape::Catalog(_) => &self.starred.tracks,
        };
        (!tracks.is_empty()).then(|| tracks.share())
    }

    /// Shared snapshot of this shelf's separate favorite tracks on a `Shape::Catalog` shelf,
    /// when any are loaded. Returns `None` on `Shape::Saved` shelves where `state` already holds
    /// the favorites.
    fn starred_tracks(&self) -> Option<Arc<Vec<Track>>> {
        (self.shape.is_catalog() && !self.starred.tracks.is_empty())
            .then(|| self.starred.tracks.share())
    }

    /// The favorites of each kind, wherever the shape keeps them.
    fn favorites(&self) -> Option<Favorites<'_>> {
        match self.shape {
            Shape::Saved => {
                let ready = self.ready()?;
                Some(Favorites {
                    tracks: &ready.tracks,
                    albums: &ready.albums,
                    artists: &ready.artists,
                })
            }
            Shape::Catalog(_) => Some(Favorites {
                tracks: &self.starred.tracks,
                albums: &self.starred.albums,
                artists: &self.starred.artists,
            }),
        }
    }

    fn favorites_mut(&mut self) -> Option<FavoritesMut<'_>> {
        match self.shape {
            Shape::Saved => {
                let ready = self.ready_mut()?;
                Some(FavoritesMut {
                    tracks: &mut ready.tracks,
                    albums: &mut ready.albums,
                    artists: &mut ready.artists,
                })
            }
            Shape::Catalog(_) => {
                self.starred.dates.take();
                Some(FavoritesMut {
                    tracks: &mut self.starred.tracks,
                    albums: &mut self.starred.albums,
                    artists: &mut self.starred.artists,
                })
            }
        }
    }
}

#[derive(Default)]
struct Starred {
    tracks: Rows<Track>,
    albums: Rows<Album>,
    artists: Rows<SavedArtist>,
    /// When each favorite above was made, read from the rows on first use. Whatever changes the
    /// rows empties it.
    dates: OnceCell<Dates>,
}

impl Starred {
    fn dates(&self) -> &Dates {
        self.dates.get_or_init(|| Dates {
            tracks: dated(
                self.tracks
                    .iter()
                    .map(|track| (track.id.as_ref(), track.added_at)),
            ),
            albums: dated(
                self.albums
                    .iter()
                    .map(|album| (Some(&album.id), album.added_at)),
            ),
            artists: dated(
                self.artists
                    .iter()
                    .map(|artist| (Some(&artist.id), artist.added_at)),
            ),
        })
    }
}

/// The day each favorite of a catalog shelf was made, by id and kind, since ids of two kinds
/// may collide on a provider that numbers them.
struct Dates {
    tracks: HashMap<TrackId, i64>,
    albums: HashMap<ItemId, i64>,
    artists: HashMap<ItemId, i64>,
}

impl Dates {
    /// The days of the albums or artists. Tracks are kept by their own id in `tracks`.
    fn of(&self, part: LibraryPart) -> Option<&HashMap<ItemId, i64>> {
        match part {
            LibraryPart::Albums => Some(&self.albums),
            LibraryPart::Artists => Some(&self.artists),
            LibraryPart::Tracks | LibraryPart::Playlists => None,
        }
    }

    fn any(&self, part: LibraryPart) -> bool {
        match part {
            LibraryPart::Tracks => !self.tracks.is_empty(),
            part => self.of(part).is_some_and(|by_id| !by_id.is_empty()),
        }
    }
}

struct Favorites<'a> {
    tracks: &'a Rows<Track>,
    albums: &'a Rows<Album>,
    artists: &'a Rows<SavedArtist>,
}

struct FavoritesMut<'a> {
    tracks: &'a mut Rows<Track>,
    albums: &'a mut Rows<Album>,
    artists: &'a mut Rows<SavedArtist>,
}

/// The rows of one part on their way to a snapshot, shared with the shelf so the write can
/// happen off the main thread without copying the library.
enum Kept {
    Tracks(Arc<Vec<Track>>),
    Playlists(Arc<Vec<Playlist>>),
    Albums(Arc<Vec<Album>>),
    Artists(Arc<Vec<SavedArtist>>),
}

impl Kept {
    fn listed(ready: &Ready, part: LibraryPart) -> Self {
        match part {
            LibraryPart::Tracks => Self::Tracks(ready.tracks.share()),
            LibraryPart::Playlists => Self::Playlists(ready.playlists.share()),
            LibraryPart::Albums => Self::Albums(ready.albums.share()),
            LibraryPart::Artists => Self::Artists(ready.artists.share()),
        }
    }

    /// The favorites of one part. Playlists have none, so they answer an empty list that the
    /// caller never asks for.
    fn starred(starred: &Starred, part: LibraryPart) -> Self {
        match part {
            LibraryPart::Tracks => Self::Tracks(starred.tracks.share()),
            LibraryPart::Albums => Self::Albums(starred.albums.share()),
            LibraryPart::Artists => Self::Artists(starred.artists.share()),
            LibraryPart::Playlists => Self::Playlists(Arc::default()),
        }
    }
}

enum Landed {
    Tracks(anyhow::Result<Vec<Track>>),
    Playlists(anyhow::Result<Vec<Playlist>>),
    Albums(anyhow::Result<Vec<Album>>),
    Artists(anyhow::Result<Vec<SavedArtist>>),
}

impl Landed {
    /// Whether the provider answered at all. A part that failed keeps whatever the snapshot
    /// put there, so a launch without a network still shows the library it saw last time.
    fn arrived(&self) -> bool {
        match self {
            Self::Tracks(result) => result.is_ok(),
            Self::Playlists(result) => result.is_ok(),
            Self::Albums(result) => result.is_ok(),
            Self::Artists(result) => result.is_ok(),
        }
    }

    fn part(&self) -> LibraryPart {
        match self {
            Self::Tracks(_) => LibraryPart::Tracks,
            Self::Playlists(_) => LibraryPart::Playlists,
            Self::Albums(_) => LibraryPart::Albums,
            Self::Artists(_) => LibraryPart::Artists,
        }
    }

    /// Why the part failed, flattened, when it did.
    fn reason(&self) -> Option<String> {
        let error = match self {
            Self::Tracks(result) => result.as_ref().err()?,
            Self::Playlists(result) => result.as_ref().err()?,
            Self::Albums(result) => result.as_ref().err()?,
            Self::Artists(result) => result.as_ref().err()?,
        };
        Some(format!("{error:#}"))
    }

    /// Drops tracks whose ids are in `hidden` before the batch is placed on the local shelf.
    fn without_hidden(mut self, hidden: &HashSet<TrackId>) -> Self {
        if let Self::Tracks(Ok(tracks)) = &mut self {
            filter_hidden_tracks(tracks, hidden);
        }
        self
    }
}

/// Tracks supplied by id or with metadata, or a collection resolved before the write.
#[derive(Clone, Debug)]
pub enum Addition {
    Tracks(Vec<TrackId>),
    Songs(Vec<Track>),
    Album(ItemId),
    Artist(ItemId),
}

impl Addition {
    /// Whether there is nothing to add. An album always counts as something, since its
    /// tracks are not known until it is read.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Tracks(ids) => ids.is_empty(),
            Self::Songs(songs) => songs.is_empty(),
            Self::Album(_) | Self::Artist(_) => false,
        }
    }

    /// The ids it names, none for an album, whose tracks are not known yet.
    pub fn ids(&self) -> Vec<TrackId> {
        match self {
            Self::Tracks(ids) => ids.clone(),
            Self::Songs(songs) => songs.iter().filter_map(|song| song.id.clone()).collect(),
            Self::Album(_) | Self::Artist(_) => Vec::new(),
        }
    }

    /// The part of it whose ids `keep` holds to, in order. An album stays whole.
    pub fn only(self, keep: impl Fn(&TrackId) -> bool) -> Self {
        match self {
            Self::Tracks(ids) => Self::Tracks(ids.into_iter().filter(|id| keep(id)).collect()),
            Self::Songs(songs) => Self::Songs(
                songs
                    .into_iter()
                    .filter(|song| song.id.as_ref().is_some_and(&keep))
                    .collect(),
            ),
            Self::Album(_) | Self::Artist(_) => self,
        }
    }

    /// The songs to add, reading an album's tracks from `client` first. A named id stands as a
    /// song with nothing but its id.
    async fn resolve(self, client: &Arc<dyn MusicApi>) -> anyhow::Result<Vec<Track>> {
        let tracks = match self {
            Self::Tracks(ids) => Ok(ids.into_iter().map(bare).collect()),
            Self::Songs(songs) => Ok(songs.into_iter().filter(|song| song.id.is_some()).collect()),
            Self::Album(id) => client.album_tracks(id.as_str()).await,
            Self::Artist(id) => client
                .artist_tracks(id.as_str())
                .await
                .map(playable_uploads),
        }?;
        Ok(tracks
            .into_iter()
            .filter(|track| track.id.is_some())
            .collect())
    }
}

/// Artist imports only include public recordings available for playback.
fn playable_uploads(mut tracks: Vec<Track>) -> Vec<Track> {
    tracks.retain(|track| track.playable && track.id.is_some());
    tracks
}

/// A song with nothing known but its id.
fn bare(id: TrackId) -> Track {
    Track {
        id: Some(id),
        ..Track::default()
    }
}

/// Returns the ids actually inserted. Mixed-source accounts reconcile membership
/// against the revision they write. Other providers can keep intentional repeats.
async fn put_songs(
    client: &Arc<dyn MusicApi>,
    outside: Option<&Arc<dyn OutsideInPlaylists>>,
    playlist_id: &str,
    songs: &[Track],
) -> anyhow::Result<Vec<TrackId>> {
    if songs.is_empty() {
        return Ok(Vec::new());
    }
    match outside {
        Some(outside) => outside.add_songs(playlist_id, songs).await,
        None if songs.iter().any(is_outside) => {
            anyhow::bail!("this provider's playlists cannot hold songs of other services")
        }
        _ => {
            let ids: Vec<TrackId> = songs.iter().filter_map(|song| song.id.clone()).collect();
            client
                .add_tracks_to_playlist(playlist_id, &texts(&ids))
                .await?;
            Ok(ids)
        }
    }
}

/// Check the current destination before trusting an unwritten removal. A failed read
/// must abort a move before its source copy is removed.
async fn destination_membership(
    client: &dyn MusicApi,
    playlist: &ItemId,
) -> anyhow::Result<HashSet<TrackId>> {
    let membership = client
        .playlist_memberships(&[(playlist.to_string(), 0)])
        .await
        .into_iter()
        .next()
        .context("missing destination playlist membership")??;
    Ok(membership_keys(membership.tracks))
}

/// Only a verified destination copy can replace a successful add. The caller may
/// remove the source after this succeeds. The result tells Undo to keep an existing copy.
async fn ensure_destination(
    pending: bool,
    membership: impl Future<Output = anyhow::Result<bool>>,
    add: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<bool> {
    if pending && membership.await? {
        return Ok(true);
    }
    add.await?;
    Ok(false)
}

/// The destination may have been written. Retire any older delete before
/// refreshing membership, even if verification or source recovery also failed.
#[derive(Debug)]
struct DestinationWrite {
    playlist: ItemId,
    /// The moved track and every held row of its recording, by their own ids.
    tracks: Vec<TrackId>,
}

impl std::fmt::Display for DestinationWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("destination membership needs reconciliation")
    }
}

impl DestinationWrite {
    /// A rejected write leaves the original hold intact. A lost reply does not
    /// prove the provider rejected it, so give the newer add priority.
    fn reconcile(
        error: anyhow::Error,
        playlist: &ItemId,
        tracks: &[TrackId],
        acknowledged: bool,
    ) -> anyhow::Error {
        // Failed verification after removing the source can leave this as the only copy.
        let unrecovered = error
            .downcast_ref::<MoveRecovery>()
            .is_some_and(|recovery| !recovery.restored);
        if acknowledged || unrecovered || error.is::<music::UnconfirmedPlaylistWrite>() {
            return error.context(Self {
                playlist: playlist.clone(),
                tracks: tracks.to_vec(),
            });
        }
        error
    }
}

/// A destination read alone does not supersede a pending removal if the source rejects the move.
async fn transfer_song(
    playlist: &ItemId,
    tracks: &[TrackId],
    destination: impl Future<Output = anyhow::Result<bool>>,
    remove_source: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<bool> {
    let failed_add = |error| DestinationWrite::reconcile(error, playlist, tracks, false);
    let present = destination.await.map_err(failed_add)?;
    if let Err(error) = remove_source.await {
        // A lost source reply can mean the destination is now the only copy.
        // Only a definite rejection may leave a pre-existing copy queued for deletion.
        return Err(
            DestinationWrite::reconcile(error, playlist, tracks, !present)
                .context(PartialPlaylistMove),
        );
    }
    Ok(present)
}

/// Some providers return an ordinary transport error even when a removal committed.
/// Keep a pending destination delete only if the source is known to be safe.
async fn check_source_removal(
    removal: anyhow::Result<()>,
    held_destination: bool,
    still_present: impl Future<Output = anyhow::Result<bool>>,
) -> anyhow::Result<()> {
    let Err(error) = removal else { return Ok(()) };
    if !held_destination
        || music::Conflict::of(&error)
        || error.is::<music::UnconfirmedPlaylistWrite>()
        || matches!(still_present.await, Ok(true))
    {
        return Err(error);
    }
    Err(error.context(music::UnconfirmedPlaylistWrite))
}

/// A provider may silently skip an unavailable song even on a successful append.
async fn restore_playlist_song(
    track: &TrackId,
    add: impl Future<Output = anyhow::Result<()>>,
    membership: impl Future<Output = anyhow::Result<HashSet<TrackId>>>,
) -> anyhow::Result<()> {
    add.await?;
    let key = track.membership_key();
    anyhow::ensure!(
        membership
            .await?
            .iter()
            .any(|id| id.membership_key().as_ref() == key.as_ref()),
        "source playlist did not restore the song"
    );
    Ok(())
}

/// State of the source after a concurrent edit defeated a move.
#[derive(Debug)]
struct MoveRecovery {
    restored: bool,
}

impl std::fmt::Display for MoveRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "move failed, source restored: {}", self.restored)
    }
}

/// A concurrent edit can remove a verified copy while the source write runs.
/// Repair the destination or put the source back before reporting the failure.
async fn verify_move(
    verify: impl Future<Output = anyhow::Result<bool>>,
    restore_source: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<bool> {
    match verify.await {
        Ok(present) => Ok(present),
        Err(error) => {
            let result = restore_source.await;
            if let Err(rollback) = &result {
                log::error!("library: cannot restore the source of a failed move: {rollback:#}");
            }
            Err(error.context(MoveRecovery {
                restored: result.is_ok(),
            }))
        }
    }
}

/// How the destination's provider names a recording, so a song added back under another of its
/// ids still finds the removal held for it. Without [`SongIdentity`] an id names only itself.
#[derive(Clone, Default)]
struct Recordings(Option<Arc<dyn SongIdentity>>);

impl Recordings {
    /// The key `id` is matched by: the provider's id for its recording, then its membership key.
    fn key(&self, id: &TrackId) -> TrackId {
        let id = match &self.0 {
            Some(identity) => identity.recording(id),
            None => id.clone(),
        };
        match id.membership_key() {
            std::borrow::Cow::Owned(key) => key,
            std::borrow::Cow::Borrowed(_) => id,
        }
    }
}

/// A held song still at the provider can return in place. A missing one must be
/// appended and its old position discarded only after the write succeeds. Both name the held
/// rows by their own ids, whichever id the song came back under.
#[derive(Debug, Default)]
struct Readds {
    restore: Vec<TrackId>,
    append: Vec<TrackId>,
}

impl std::fmt::Display for Readds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reconciling held songs after an interrupted addition")
    }
}

impl Readds {
    /// Keep existing copies in place. If the reply was lost, cancel older deletes
    /// of attempted appends too, without claiming that those songs were saved.
    fn failed(mut self, error: anyhow::Error, recordings: &Recordings) -> anyhow::Error {
        if let Some(attempt) = error.downcast_ref::<music::UnconfirmedAddition>() {
            let sent: HashSet<_> = attempt.0.iter().map(|id| recordings.key(id)).collect();
            self.append
                .retain(|track| sent.contains(&recordings.key(track)));
        } else if !error.is::<music::UnconfirmedPlaylistWrite>() {
            self.append.clear();
        }
        if self.restore.is_empty() && self.append.is_empty() {
            return error;
        }
        error.context(self)
    }

    /// Resolve every overlap in one membership read, including songs from an album.
    async fn resolve(
        songs: &mut Vec<Track>,
        pending: &HashSet<TrackId>,
        recordings: &Recordings,
        membership: impl Future<Output = anyhow::Result<HashSet<TrackId>>>,
    ) -> anyhow::Result<Self> {
        let mut result = Self::default();
        let mut held: HashMap<TrackId, Vec<&TrackId>> = HashMap::new();
        for id in pending {
            held.entry(recordings.key(id)).or_default().push(id);
        }
        let keys: Vec<Option<TrackId>> = songs
            .iter()
            .map(|song| {
                let key = recordings.key(song.id.as_ref()?);
                held.contains_key(&key).then_some(key)
            })
            .collect();
        if keys.iter().all(Option::is_none) {
            return Ok(result);
        }
        let present: HashSet<_> = membership
            .await?
            .iter()
            .map(|id| recordings.key(id))
            .collect();
        let mut keys = keys.into_iter();
        songs.retain(|_| {
            let Some(key) = keys.next().flatten() else {
                return true;
            };
            let rows = held[&key].iter().map(|row| (*row).clone());
            if present.contains(&key) {
                result.restore.extend(rows);
                return false;
            }
            result.append.extend(rows);
            true
        });
        Ok(result)
    }
}

/// A confirmed write. Local storage ignores duplicates, so only a fresh read can give its count.
enum PlaylistAddition {
    Streaming(Vec<TrackId>),
    Local {
        track_count: u32,
        cover: Option<String>,
        cover_origin: music::CoverOrigin,
        modified_at: Option<i64>,
        membership: Membership,
        tracks: Vec<Track>,
    },
    Refresh,
}

/// A failed read after a successful write calls for a refresh, never a second write.
async fn reconcile_addition(
    id: &ItemId,
    requested: Vec<TrackId>,
    read: impl Future<Output = anyhow::Result<PlaylistDetail>>,
) -> PlaylistAddition {
    if !id.is_local() {
        return PlaylistAddition::Streaming(requested);
    }
    match read.await {
        Ok(detail) => {
            let tracks = detail.tracks;
            let membership = Membership::new(
                tracks.iter().filter_map(|track| track.id.clone()),
                detail.playlist.revision,
            );
            PlaylistAddition::Local {
                track_count: detail.playlist.track_count,
                cover: detail.playlist.cover,
                cover_origin: detail.playlist.cover_origin,
                modified_at: detail.playlist.modified_at,
                membership,
                tracks,
            }
        }
        Err(error) => {
            log::warn!("library: cannot read the changed local playlist: {error:#}");
            PlaylistAddition::Refresh
        }
    }
}

/// Cover state read back after changing a local playlist, since its cover or custom-cover
/// fallback comes from the first song that has artwork.
enum LocalCoverUpdate {
    Unchanged,
    Updated {
        cover: Option<String>,
        cover_origin: music::CoverOrigin,
        modified_at: Option<i64>,
    },
    Refresh,
}

/// Reads a local playlist's refreshed cover and fallback after a change. Streaming playlists
/// skip the extra read.
async fn read_local_cover(
    id: &ItemId,
    read: impl Future<Output = anyhow::Result<PlaylistDetail>>,
) -> LocalCoverUpdate {
    if !id.is_local() {
        return LocalCoverUpdate::Unchanged;
    }
    match read.await {
        Ok(detail) => LocalCoverUpdate::Updated {
            cover: detail.playlist.cover,
            cover_origin: detail.playlist.cover_origin,
            modified_at: detail.playlist.modified_at,
        },
        Err(error) => {
            log::warn!("library: cannot read the changed local playlist: {error:#}");
            LocalCoverUpdate::Refresh
        }
    }
}

/// Whether there are songs and each one carries its id and its title, as a song read from a
/// catalog does, and not only the id a bare one has.
fn whole(songs: &[Track]) -> bool {
    !songs.is_empty()
        && songs
            .iter()
            .all(|song| song.id.is_some() && !song.name.is_empty())
}

/// Favorites `track` or takes it out of the favorites. A provider offering [`SongFavorites`]
/// is handed a favorited song as it was shown when [`keeps_shown`] holds, so the song keeps the
/// album, artists and cover the listener saw; otherwise the change goes by its id alone.
async fn send_favorite(
    client: Arc<dyn MusicApi>,
    keeper: Option<Arc<dyn SongFavorites>>,
    track: Track,
    saved: bool,
) -> anyhow::Result<()> {
    let Some(id) = track.id.as_ref() else {
        anyhow::bail!("a favorite needs the song's id");
    };
    match keeper.filter(|_| keeps_shown(&track, saved)) {
        Some(keeper) => keeper.save_song(&track).await,
        None => client.set_track_saved(&id.to_string(), saved).await,
    }
}

/// Whether a favorite change sends the song as it was shown: only when favoriting a whole song
/// of the signed-in provider's own catalog. A bare id has nothing worth keeping, a removal goes
/// by id, and an outside song, a file or a station never carries its text to the account.
fn keeps_shown(track: &Track, saved: bool) -> bool {
    saved && track.provider_id().is_some() && whole(std::slice::from_ref(track))
}

/// Whether removing `track_ids` from `playlist_id` needs an authoritative playlist summary
/// refresh even on accounts without [`PlaylistManagement`], because normalized SoundCloud
/// removals can drop both legacy URN and numeric rows in one write.
fn needs_removal_count_refresh(playlist_id: &ItemId, track_ids: &[TrackId]) -> bool {
    Shelf::of(playlist_id) == Shelf::Streaming
        && track_ids
            .iter()
            .any(|id| id.service() == Some(music::SOUNDCLOUD))
}

/// A move or its Undo wrote the first playlist change, then failed on the follow-up removal
/// or unlike. Reconcile affected membership and summaries rather than keeping stale cache.
#[derive(Debug)]
struct PartialPlaylistMove;

impl std::fmt::Display for PartialPlaylistMove {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the move saved the first change before failing")
    }
}

impl std::error::Error for PartialPlaylistMove {}

fn is_outside(song: &Track) -> bool {
    song.id.as_ref().is_some_and(TrackId::is_outside)
}

fn song_ids(songs: &[Track]) -> Vec<TrackId> {
    songs.iter().filter_map(|song| song.id.clone()).collect()
}

/// Where a track moved into a playlist is taken out of once the playlist has it.
#[derive(Clone, Debug)]
pub enum Leaving {
    Liked,
    Playlist(ItemId),
}

/// What a move took its track out of, kept for the Undo. A favorite keeps the whole track,
/// since favoriting it again needs it.
#[derive(Clone)]
enum Left {
    Liked(Box<Track>),
    Playlist(ItemId),
}

/// What the rules editor works on: the provider's smart view of the playlist it opened, or
/// why the read failed. `None` rules mark an ordinary playlist, which adding rules turns into
/// a smart one.
#[derive(Clone, Debug)]
pub struct SmartEditing {
    pub id: ItemId,
    pub outcome: Result<music::SmartPlaylist, String>,
    /// The shelf's account epoch when the read was asked, so a save after a sign-out or an
    /// account switch refuses instead of writing the old account's rules onto the new one.
    epoch: u64,
}

struct PlaylistMutation {
    action: &'static str,
    /// The toast shown once the provider agrees, or `None` when `on_done` reports it itself.
    done: Option<&'static str>,
    name: Option<String>,
    target: Option<Target>,
    /// The playlists whose cached pages the change makes stale. All of them sit on `shelf`.
    invalidated: Vec<ItemId>,
    shelf: Shelf,
}

/// A new order the listener gave a playlist that is not written yet. The page shows it already.
struct PendingOrder {
    /// The order the provider is known to hold, which the write is checked against.
    base: Vec<TrackId>,
    /// The order the listener left the page in.
    wanted: Vec<TrackId>,
}

/// What the edit dialog does to a playlist's cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoverEdit {
    Keep,
    /// Makes the picture at this path the cover.
    Replace(PathBuf),
    /// Puts the provider's own cover back.
    Remove,
}

/// Result of applying a managed playlist's detail and/or cover edits in one mutation.
enum ManagedPlaylistOutcome {
    /// Every requested change succeeded and returned the latest playlist snapshot.
    Saved(PlaylistDetail),
    /// Metadata changes succeeded and returned `saved`, then the follow-up cover change failed.
    MetadataOnly {
        saved: PlaylistDetail,
        removing_cover: bool,
        error: anyhow::Error,
    },
}

/// Inputs for a single managed playlist mutation covering metadata, cover, or both.
struct ManagedEdit {
    playlist_id: String,
    base_revision: Option<Vec<u8>>,
    patch: PlaylistPatch,
    cover: CoverEdit,
    management: Option<Arc<dyn PlaylistManagement>>,
    covers: Option<Arc<dyn ManagedPlaylistCovers>>,
    max_cover_bytes: u64,
}

impl ManagedEdit {
    /// Runs the managed playlist mutation: reads any replacement image within `max_cover_bytes`
    /// before writing, sends metadata updates against `base_revision`, and sends cover changes
    /// against the updated revision returned by the metadata write (or `base_revision` when only
    /// the cover changed). Sets `upload_attempted` immediately before uploading a replacement
    /// cover to the provider.
    async fn run(&self, upload_attempted: &AtomicBool) -> anyhow::Result<ManagedPlaylistOutcome> {
        let management = match self.patch.is_empty() {
            true => None,
            false => Some(
                self.management
                    .as_ref()
                    .context("this provider cannot edit playlist details")?,
            ),
        };
        let covers = match &self.cover {
            CoverEdit::Keep => None,
            CoverEdit::Replace(_) | CoverEdit::Remove => Some(
                self.covers
                    .as_ref()
                    .context("this provider cannot change a playlist's cover")?,
            ),
        };
        let image = match &self.cover {
            CoverEdit::Keep | CoverEdit::Remove => None,
            CoverEdit::Replace(path) => Some(read_cover_bounded(path, self.max_cover_bytes).await?),
        };

        let saved_metadata = match management {
            Some(management) => Some(
                management
                    .update_playlist(
                        &self.playlist_id,
                        self.base_revision.as_deref(),
                        &self.patch,
                    )
                    .await?,
            ),
            None => None,
        };

        let Some(covers) = covers else {
            let saved = saved_metadata.context("a managed playlist edit must change something")?;
            return Ok(ManagedPlaylistOutcome::Saved(saved));
        };

        let cover_revision = match &saved_metadata {
            Some(detail) => detail.playlist.revision.as_deref(),
            None => self.base_revision.as_deref(),
        };
        if image.is_some() {
            upload_attempted.store(true, Ordering::Release);
        }
        match covers
            .change_cover(&self.playlist_id, cover_revision, image.as_deref())
            .await
            .inspect_err(|error| check_cover_rejection(error, upload_attempted))
        {
            Ok(detail) => Ok(ManagedPlaylistOutcome::Saved(detail)),
            Err(error) => match saved_metadata {
                Some(saved) => Ok(ManagedPlaylistOutcome::MetadataOnly {
                    saved,
                    removing_cover: self.cover == CoverEdit::Remove,
                    error,
                }),
                None => Err(error),
            },
        }
    }
}

/// Runs a non-managed playlist cover/name edit, reading any replacement picture from disk before
/// marking `upload_attempted` immediately prior to calling the provider.
async fn run_playlist_cover_edit(
    covers: Option<Arc<dyn PlaylistCovers>>,
    playlist_id: &str,
    name: Option<&str>,
    picture: Option<&Path>,
    before: Option<&str>,
    upload_attempted: &AtomicBool,
) -> anyhow::Result<(Option<String>, bool)> {
    let covers = covers.context("this provider cannot change a playlist's cover")?;
    let image = match picture {
        Some(path) => Some(tokio::fs::read(path).await.map_err(|error| {
            anyhow::Error::new(music::cover::Unusable::Unopenable)
                .context(format!("cannot read {}: {error}", path.display()))
        })?),
        None => None,
    };
    if image.is_some() {
        upload_attempted.store(true, Ordering::Release);
    }
    let reported = covers
        .edit_playlist_appearance(playlist_id, name, image.as_deref())
        .await
        .inspect_err(|error| check_cover_rejection(error, upload_attempted))?;
    Ok(match picture {
        Some(path) if reported.is_none() || reported.as_deref() == before => {
            (Some(format!("file://{}", path.display())), true)
        }
        Some(_) => (reported, false),
        None => (reported, true),
    })
}

/// Providers may decode an image inside their upload method. A typed rejection
/// means no upload occurred, even though we entered the provider call.
fn check_cover_rejection(error: &anyhow::Error, attempted: &AtomicBool) {
    if music::cover::unusable(error).is_some() {
        attempted.store(false, Ordering::Release);
    }
}

/// Downgrades a known provider cover to `Unknown` only when a replacement upload may have reached
/// the provider, keeping `Provider` intact for preflight, validation and local file-read failures.
fn downgrade_provider_cover_if_attempted(
    cover_origin: &mut music::CoverOrigin,
    replacing: bool,
    upload_attempted: bool,
) {
    if replacing && upload_attempted && *cover_origin == music::CoverOrigin::Provider {
        *cover_origin = music::CoverOrigin::Unknown;
    }
}

/// The message that says what is wrong with a picked cover file.
pub fn cover_problem(unusable: music::cover::Unusable) -> &'static str {
    match unusable {
        music::cover::Unusable::Unopenable => "playlist-cover-unopenable",
        music::cover::Unusable::TooLarge => "playlist-cover-too-large",
        music::cover::Unusable::NotAPicture => "playlist-cover-not-a-picture",
    }
}

/// What a favorite or library change is about, as the toasts and pending requests keep it: a
/// song by its id, or an album, artist or playlist by its.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Subject {
    Track(TrackId),
    Item(ItemId),
}

impl Subject {
    /// The shelf the subject sits on, `None` for an outside song, which no shelf keeps.
    fn shelf(&self) -> Option<Shelf> {
        match self {
            Self::Track(id) => Shelf::of_track(id),
            Self::Item(id) => Some(Shelf::of(id)),
        }
    }
}

impl From<TrackId> for Subject {
    fn from(id: TrackId) -> Self {
        Self::Track(id)
    }
}

impl From<ItemId> for Subject {
    fn from(id: ItemId) -> Self {
        Self::Item(id)
    }
}

/// The text form a provider call and a toast link take.
impl std::fmt::Display for Subject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Track(id) => id.fmt(f),
            Self::Item(id) => id.fmt(f),
        }
    }
}

/// One thing a removal took out of the library, with what an Undo needs to put it back.
#[derive(Clone)]
enum Gone {
    SavedTrack(Track),
    SavedAlbum(Album),
    SavedArtist(SavedArtist),
    LibraryTrack(Track),
    LibraryAlbum(Album),
    Playlist(Playlist),
}

impl Gone {
    /// What is gone: a track, or an album, artist or playlist.
    fn id(&self) -> Option<Subject> {
        match self {
            Self::SavedTrack(track) | Self::LibraryTrack(track) => {
                Some(Subject::Track(track.id.clone()?))
            }
            Self::SavedAlbum(album) | Self::LibraryAlbum(album) => {
                Some(Subject::Item(album.id.clone()))
            }
            Self::SavedArtist(artist) => Some(Subject::Item(artist.id.clone())),
            Self::Playlist(playlist) => Some(Subject::Item(playlist.id.clone())),
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::SavedTrack(track) | Self::LibraryTrack(track) => &track.name,
            Self::SavedAlbum(album) | Self::LibraryAlbum(album) => &album.name,
            Self::SavedArtist(artist) => &artist.name,
            Self::Playlist(playlist) => &playlist.name,
        }
    }

    fn target(&self) -> Option<Target> {
        let id = SharedString::from(self.id()?.to_string());
        Some(match self {
            Self::SavedTrack(_) | Self::LibraryTrack(_) => Target::Song(id),
            Self::SavedAlbum(_) | Self::LibraryAlbum(_) => Target::Album(id),
            Self::SavedArtist(_) => Target::Artist(id),
            Self::Playlist(_) => Target::Playlist(id),
        })
    }

    /// Which family's toast reports this removal.
    fn family(&self) -> Family {
        match self {
            Self::SavedTrack(_) => Family::SavedTracks,
            Self::SavedAlbum(_) => Family::SavedAlbums,
            Self::SavedArtist(_) => Family::SavedArtists,
            Self::LibraryTrack(_) => Family::LibraryTracks,
            Self::LibraryAlbum(_) => Family::LibraryAlbums,
            Self::Playlist(_) => Family::Playlists,
        }
    }
}

/// A removal and the epoch its shelf was in when it was reported.
#[derive(Clone)]
struct Removed {
    gone: Gone,
    epoch: u64,
}

/// The kinds of removal that share a toast. Removals of one family started in the same turn,
/// or while that family's toast is still up, are reported together with one Undo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Family {
    SavedTracks,
    SavedAlbums,
    SavedArtists,
    LibraryTracks,
    LibraryAlbums,
    Playlists,
}

impl Family {
    /// The toast reporting `gone`: one thing by name, several by count.
    fn notice(self, gone: &[Removed]) -> Toast {
        if let [removed] = gone {
            let key = match self {
                Self::SavedTracks | Self::SavedAlbums | Self::SavedArtists => {
                    "toast-favorite-removed"
                }
                Self::LibraryTracks | Self::LibraryAlbums | Self::Playlists => {
                    "toast-library-removed-one"
                }
            };
            return Toast::new(Outcome::Done, key)
                .name(removed.gone.title().to_owned())
                .target(removed.gone.target());
        }
        let key = match self {
            Self::SavedTracks => "toast-favorite-songs-removed",
            Self::SavedAlbums => "toast-favorite-albums-removed",
            Self::SavedArtists => "toast-favorite-artists-removed",
            Self::LibraryTracks => "toast-library-songs-removed",
            Self::LibraryAlbums => "toast-library-albums-removed",
            Self::Playlists => "toast-playlists-removed",
        };
        Toast::new(Outcome::Done, key).count(gone.len())
    }
}

/// Removals of one family that one turn of the app started. They are reported together once
/// each has been answered.
struct Sweep {
    family: Family,
    /// Answers still to come, counting the end of the turn as one.
    left: usize,
    gone: Vec<Removed>,
}

/// The toast a family last showed and everything its Undo puts back.
struct Raised {
    toast: usize,
    gone: Vec<Removed>,
}

/// Stable identity for one local held track across rescans, keeping its original client ID apart
/// from whatever ID the active scan currently displays (or `None` while omitted from the scan).
#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalEntry {
    /// Stable identity for this held row so an in-flight Add cancels the same hold after a rename
    /// without matching any newer removal.
    token: u64,
    /// Track ID as known to `LocalHold::client`, sent when writing the removal to SQLite.
    original: TrackId,
    /// Latest known durable track ID for this held row, retained while omitted from the active
    /// scan so deleting a reused original path never cancels a renamed row.
    current: TrackId,
    /// Track ID currently shown in the active scan, or `None` when omitted by the scan while its
    /// durable SQLite row still exists.
    shown: Option<TrackId>,
}

/// The local scan context captured when a local playlist removal is created, retained for the life
/// of the hold so later rescans never rebind it to another scan's client.
#[derive(Clone)]
struct LocalHold {
    scan: u64,
    client: Option<Arc<dyn MusicApi>>,
    migrations: Option<Arc<dyn PlaylistMigrations>>,
    entries: Vec<LocalEntry>,
}

/// Snapshot of unwritten local held rows at the moment an Add or Move starts, keyed by the track
/// ID each row showed then. Matching by token lets a confirmed Add cancel the original hold even
/// after a same-root rename changes its shown ID, without ever cancelling a newer removal.
#[derive(Default)]
struct HeldTargets {
    local: HashMap<TrackId, Vec<u64>>,
}

/// A detail read refreshes the whole row. An add already applied the new metadata.
enum ReconcileSnapshot {
    Detail(Box<Playlist>, bool),
    Addition(u32),
}

/// Rows taken out of a playlist that the provider has not dropped yet. Pages leave them out
/// already, and an Undo shows them again without asking the provider anything.
struct HeldRows {
    /// Admission of rows that joined this toast after it opened. An older Add may
    /// only cancel rows that were already pending when it started.
    joined: HashMap<TrackId, usize>,
    /// Tells this removal apart from the next one of the same playlist.
    id: usize,
    playlist: ItemId,
    /// Visible rows withheld from the current scan, one entry for each copy of a removed track
    /// the playlist holds.
    rows: Vec<TrackId>,
    /// The playlist's name for the toast, when the library lists it.
    name: Option<String>,
    /// The shelf's account or folder-set epoch when the rows were removed. Streaming removals
    /// from an earlier epoch are dropped unwritten; local removals still write to the shared
    /// playlist store without exposing stale Undo or counts under the new scan.
    epoch: u64,
    stage: Stage,
    /// Original client, per-playlist migration view, and stable row identities for a local hold,
    /// retained across rescans so omitted rows stay separate from visible `rows` and later rescans
    /// never rebind the hold to another client.
    local: Option<LocalHold>,
}

impl HeldRows {
    /// Mirrors the currently visible local entries into `self.rows`.
    fn sync_visible_rows(&mut self) {
        if let Some(local) = &self.local {
            self.rows = local
                .entries
                .iter()
                .filter_map(|entry| entry.shown.clone())
                .collect();
        }
    }

    /// Whether this hold still has local rows omitted by the current scan whose durable SQLite row
    /// must still be deleted on write.
    fn has_unresolved(&self) -> bool {
        self.local
            .as_ref()
            .is_some_and(|local| local.entries.iter().any(|entry| entry.shown.is_none()))
    }

    /// Distinct track IDs to send to the provider when writing this hold. Local holds send the
    /// original IDs owned by `LocalHold::client`, including rows omitted by the current scan.
    fn write_ids(&self) -> Vec<TrackId> {
        match &self.local {
            Some(local) => {
                let ids: Vec<TrackId> = local
                    .entries
                    .iter()
                    .map(|entry| entry.original.clone())
                    .collect();
                distinct(&ids)
            }
            None => distinct(&self.rows),
        }
    }
}

/// How far a held row removal has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Its toast is up, so its Undo can still take the rows back.
    Shown(usize),
    /// Its toast has gone, and the write waits for the change running before it.
    Waiting,
    /// The provider is being asked to drop the rows.
    Writing,
}

/// What taking tracks back out of pending removals changes on screen.
#[derive(Default)]
struct TakenBack {
    /// Every removed row put back, one entry per copy so the playlist count stays accurate.
    rows: Vec<TrackId>,
    /// Local rows whose displayed track id changed during reconciliation and should be hidden.
    held: Vec<TrackId>,
    /// Toasts that became empty and should be closed.
    closed: Vec<usize>,
    /// `(hold_id, toast_id)` pairs whose toast should be updated with the remaining count.
    settled: Vec<(usize, usize)>,
    /// A local store read failed or reflected another scan, so reconciliation should retry.
    retry: bool,
}

/// What reconciling local holds against a newly installed scan changed.
#[derive(Default)]
struct LocalSync {
    changes: TakenBack,
    dropped: Vec<(ItemId, Vec<TrackId>)>,
    held: Vec<(ItemId, Vec<TrackId>)>,
    retry: bool,
}

/// Outcome of reconciling one local hold against durable store state and a scan's rows.
enum LocalReconcile {
    Applied {
        dropped: Vec<TrackId>,
        held: Vec<TrackId>,
    },
    Retry,
}

/// Snapshot of one local hold's original track IDs to verify against SQLite off the UI thread.
struct DurableQuery {
    hold_id: usize,
    playlist: ItemId,
    migrations: Arc<dyn PlaylistMigrations>,
    entries: Vec<(u64, TrackId)>,
}

/// Off-UI-thread durable lookup result for one local hold.
struct DurableAnswer {
    queried_tokens: HashSet<u64>,
    result: anyhow::Result<music::features::DurablePlaylistTracks>,
}

impl TakenBack {
    /// Refresh the Undo offer after pruning rows. A write in flight or a local hold with
    /// unresolved durable rows still needs to stay queued.
    fn retain_hold(&mut self, held: &mut HeldRows, before: usize) -> bool {
        if let Stage::Shown(toast) = held.stage {
            if held.rows.is_empty() {
                self.closed.push(toast);
                if held.has_unresolved() {
                    held.stage = Stage::Waiting;
                }
            } else if before != held.rows.len() {
                self.settled.push((held.id, toast));
            }
        }
        !held.rows.is_empty() || held.has_unresolved() || held.stage == Stage::Writing
    }
}

/// Pending playlist row removals, oldest first, waiting for their toast to go or for the
/// provider to confirm them.
#[derive(Default)]
struct HeldQueue {
    items: Vec<HeldRows>,
    /// Immutable request order for the one in-flight removal. Reads may prune held rows.
    requested: Arc<[TrackId]>,
    next: usize,
    next_token: u64,
    /// Listing requests started before a removal finished cannot replace its visible count.
    generation: u64,
    last_removal: HashMap<ItemId, u64>,
}

impl HeldQueue {
    /// Only unwritten removals can stand in for adding a song to a move destination.
    #[cfg(test)]
    fn can_restore(&self, playlist: &ItemId, epoch: u64, track: &TrackId) -> bool {
        !self
            .restorable(playlist, epoch, track, &Recordings::default())
            .is_empty()
    }

    /// The rows of unwritten removals from `playlist` that hold `track`'s recording, by their own
    /// ids, so taking them back finds them whichever id the track arrived under.
    fn restorable(
        &self,
        playlist: &ItemId,
        epoch: u64,
        track: &TrackId,
        recordings: &Recordings,
    ) -> Vec<TrackId> {
        let key = recordings.key(track);
        let mut rows = Vec::new();
        for held in &self.items {
            if held.playlist != *playlist || held.epoch != epoch || held.stage == Stage::Writing {
                continue;
            }
            for row in &held.rows {
                if recordings.key(row) == key && !rows.contains(row) {
                    rows.push(row.clone());
                }
            }
        }
        rows
    }

    /// Captures stable row identities for unwritten local holds currently visible in `playlist_id`
    /// at `epoch`.
    fn targets(&self, playlist_id: &ItemId, epoch: u64) -> HeldTargets {
        let mut local: HashMap<TrackId, Vec<u64>> = HashMap::new();
        for held in &self.items {
            if held.playlist == *playlist_id
                && held.epoch == epoch
                && held.stage != Stage::Writing
                && let Some(origin) = &held.local
            {
                for entry in &origin.entries {
                    if let Some(shown) = &entry.shown {
                        local.entry(shown.clone()).or_default().push(entry.token);
                    }
                }
            }
        }
        HeldTargets { local }
    }

    /// Snapshots local holds with migration tracking for off-UI-thread durable verification.
    fn durable_queries(&self, epoch: u64, playlist: Option<&ItemId>) -> Vec<DurableQuery> {
        self.items
            .iter()
            .filter_map(|held| {
                if !held.playlist.is_local()
                    || held.epoch != epoch
                    || playlist.is_some_and(|target| held.playlist != *target)
                {
                    return None;
                }
                let local = held.local.as_ref()?;
                let migrations = local.migrations.clone()?;
                let entries = local
                    .entries
                    .iter()
                    .map(|entry| (entry.token, entry.original.clone()))
                    .collect();
                Some(DurableQuery {
                    hold_id: held.id,
                    playlist: held.playlist.clone(),
                    migrations,
                    entries,
                })
            })
            .collect()
    }

    /// Match the number of copies available to Undo to a complete provider response.
    /// Local holds consult durable SQLite row presence only when `tracks` and the durable lookup
    /// represent the same `local_scan`, so a mismatched read or store failure keeps the hold and
    /// Undo offer intact for retry. An in-flight request keeps its slot until the provider replies.
    #[cfg(test)]
    fn reconcile(
        &mut self,
        playlist: &ItemId,
        epoch: u64,
        tracks: &[Track],
        local_scan: Option<u64>,
    ) -> TakenBack {
        let answers = match local_scan.is_some() {
            true => run_durable_queries(self.durable_queries(epoch, Some(playlist))),
            false => HashMap::new(),
        };
        let track_ids: Vec<TrackId> = tracks.iter().filter_map(|track| track.id.clone()).collect();
        self.apply_reconcile(playlist, epoch, &track_ids, local_scan, &answers)
    }

    /// Applies a complete playlist track list and any pre-fetched off-thread durable answers to
    /// pending holds for `playlist`.
    fn apply_reconcile(
        &mut self,
        playlist: &ItemId,
        epoch: u64,
        track_ids: &[TrackId],
        local_scan: Option<u64>,
        answers: &HashMap<usize, DurableAnswer>,
    ) -> TakenBack {
        let mut changes = TakenBack::default();
        if !self.has_pending(playlist) {
            return changes;
        }
        let mut copies_by_key: HashMap<std::borrow::Cow<'_, TrackId>, Vec<&TrackId>> =
            HashMap::new();
        for id in track_ids {
            copies_by_key
                .entry(id.membership_key())
                .or_default()
                .push(id);
        }
        self.items.retain_mut(|held| {
            if held.playlist != *playlist || held.epoch != epoch {
                return true;
            }
            let before = held.rows.len();
            if let Some(local) = &mut held.local
                && local.migrations.is_some()
            {
                let Some(expected_scan) = local_scan else {
                    changes.retry = true;
                    return true;
                };
                let Some(answer) = answers.get(&held.id) else {
                    // Hold was created after the off-thread lookup started; leave it intact.
                    return true;
                };
                match apply_local_entries(
                    &held.playlist,
                    local,
                    expected_scan,
                    |id| copies_by_key.contains_key(id.membership_key().as_ref()),
                    answer,
                ) {
                    LocalReconcile::Applied {
                        dropped,
                        held: shown,
                    } => {
                        changes.rows.extend(dropped);
                        changes.held.extend(shown);
                    }
                    LocalReconcile::Retry => {
                        changes.retry = true;
                        return true;
                    }
                }
                held.sync_visible_rows();
            } else {
                let mut seen_keys = HashSet::new();
                let mut next_rows = Vec::new();
                for id in distinct(&held.rows) {
                    let key = id.membership_key().into_owned();
                    if seen_keys.contains(&key) {
                        if !copies_by_key.contains_key(&key) {
                            changes.rows.push(id);
                        }
                        continue;
                    }
                    match copies_by_key.get(&key) {
                        Some(present) => next_rows.extend(present.iter().copied().cloned()),
                        None => changes.rows.push(id),
                    }
                    seen_keys.insert(key);
                }
                held.rows = next_rows;
                if let Some(local) = &mut held.local {
                    local.entries.retain(|entry| {
                        entry.shown.as_ref().is_some_and(|id| {
                            copies_by_key.contains_key(id.membership_key().as_ref())
                        })
                    });
                }
            }
            changes.retain_hold(held, before)
        });
        if !changes.rows.is_empty() {
            self.record_removal(playlist);
        }
        changes
    }

    fn get(&self, hold: usize) -> Option<&HeldRows> {
        self.items.iter().find(|held| held.id == hold)
    }

    /// The distinct tracks currently held back from `playlist_id` in `epoch`.
    fn withheld(&self, playlist_id: &ItemId, epoch: u64) -> HashSet<TrackId> {
        self.items
            .iter()
            .filter(|held| held.playlist == *playlist_id && held.epoch == epoch)
            .flat_map(|held| held.rows.iter().cloned())
            .collect()
    }

    /// How many rows are currently held back from `playlist_id` in `epoch`.
    fn withheld_count(&self, playlist_id: &ItemId, epoch: u64) -> u32 {
        self.items
            .iter()
            .filter(|held| held.playlist == *playlist_id && held.epoch == epoch)
            .map(|held| held.rows.len() as u32)
            .sum()
    }

    /// Whether `playlist_id` has any held removal not yet confirmed by the provider.
    fn has_pending(&self, playlist_id: &ItemId) -> bool {
        self.items.iter().any(|held| held.playlist == *playlist_id)
    }

    fn writing_playlist(&self, id: &ItemId) -> bool {
        self.items
            .iter()
            .any(|held| held.stage == Stage::Writing && held.playlist == *id)
    }

    fn is_writing(&self) -> bool {
        self.items.iter().any(|held| held.stage == Stage::Writing)
    }

    fn has_waiting(&self) -> bool {
        self.items.iter().any(|held| held.stage == Stage::Waiting)
    }

    /// Records `rows` as held back, coalescing into an active toast for the same playlist and
    /// epoch when one is still showing, and returns the entry's index.
    #[cfg(test)]
    fn hold(
        &mut self,
        playlist_id: ItemId,
        name: Option<String>,
        epoch: u64,
        rows: Vec<TrackId>,
        is_showing: impl FnMut(usize) -> bool,
    ) -> usize {
        self.hold_with(playlist_id, name, epoch, rows, None, is_showing)
    }

    /// Records `rows` as held back with optional local scan context, coalescing only into an
    /// active toast from the same scan so a local hold never mixes rows from different clients.
    fn hold_with(
        &mut self,
        playlist_id: ItemId,
        name: Option<String>,
        epoch: u64,
        rows: Vec<TrackId>,
        mut local: Option<LocalHold>,
        mut is_showing: impl FnMut(usize) -> bool,
    ) -> usize {
        let scan = local.as_ref().map(|local| local.scan);
        let up = self.items.iter().position(|held| {
            held.playlist == playlist_id
                && held.epoch == epoch
                && matches!(held.stage, Stage::Shown(_))
                && held.local.as_ref().map(|local| local.scan) == scan
        });
        let joined = up
            .filter(|&at| matches!(self.items[at].stage, Stage::Shown(toast) if is_showing(toast)));
        let entries: Vec<LocalEntry> = match local.is_some() {
            true => rows
                .iter()
                .map(|id| {
                    let token = self.next_token;
                    self.next_token += 1;
                    LocalEntry {
                        token,
                        original: id.clone(),
                        current: id.clone(),
                        shown: Some(id.clone()),
                    }
                })
                .collect(),
            false => Vec::new(),
        };
        let id = self.next;
        self.next += 1;
        match joined {
            Some(at) => {
                self.items[at].joined.extend(
                    rows.iter()
                        .map(|row| (row.membership_key().into_owned(), id)),
                );
                self.items[at].rows.extend(rows);
                if let Some(held_local) = &mut self.items[at].local {
                    held_local.entries.extend(entries);
                }
                at
            }
            None => {
                // a toast that went without a word lets its removal go
                if let Some(at) = up {
                    self.items[at].stage = Stage::Waiting;
                }
                if let Some(local) = &mut local {
                    local.entries = entries;
                }
                self.items.push(HeldRows {
                    joined: HashMap::new(),
                    id,
                    playlist: playlist_id,
                    rows,
                    name,
                    epoch,
                    stage: Stage::Waiting,
                    local,
                });
                self.items.len() - 1
            }
        }
    }

    /// Marks the held removal `hold` as ready to write once its toast has gone.
    fn release(&mut self, hold: usize) {
        if let Some(held) = self
            .items
            .iter_mut()
            .find(|held| held.id == hold && matches!(held.stage, Stage::Shown(_)))
        {
            held.stage = Stage::Waiting;
        }
    }

    /// Dismiss all undo offers on quit. Rows already undone or being written stay untouched.
    fn release_all(&mut self) -> Vec<usize> {
        self.items
            .iter_mut()
            .filter_map(|held| {
                let Stage::Shown(toast) = held.stage else {
                    return None;
                };
                held.stage = Stage::Waiting;
                Some(toast)
            })
            .collect()
    }

    /// Releases every shown removal for `playlist_id` immediately and returns their toast ids.
    fn release_playlist(&mut self, playlist_id: &ItemId) -> Vec<usize> {
        let mut closed = Vec::new();
        for held in &mut self.items {
            if held.playlist == *playlist_id
                && let Stage::Shown(toast) = held.stage
            {
                held.stage = Stage::Waiting;
                closed.push(toast);
            }
        }
        closed
    }

    /// Removes the shown entry `hold` for an Undo, returning its visible rows only when its epoch
    /// still matches. Any unresolved durable local rows stay queued to write. A stale local hold
    /// refuses Undo and queues to write to the shared playlist store instead.
    fn take_back_hold(&mut self, hold: usize, epochs: [u64; 2]) -> Option<HeldRows> {
        let at = self
            .items
            .iter()
            .position(|held| held.id == hold && matches!(held.stage, Stage::Shown(_)))?;
        let shelf = Shelf::of(&self.items[at].playlist);
        if epochs[shelf.slot()] != self.items[at].epoch {
            match shelf.local() {
                true => self.items[at].stage = Stage::Waiting,
                false => {
                    self.items.remove(at);
                }
            }
            return None;
        }
        if self.items[at].has_unresolved() {
            let restored = std::mem::take(&mut self.items[at].rows);
            if let Some(local) = &mut self.items[at].local {
                local.entries.retain(|entry| entry.shown.is_none());
            }
            self.items[at].stage = Stage::Waiting;
            return Some(HeldRows {
                joined: HashMap::new(),
                id: self.items[at].id,
                playlist: self.items[at].playlist.clone(),
                rows: restored,
                name: self.items[at].name.clone(),
                epoch: self.items[at].epoch,
                stage: Stage::Waiting,
                local: None,
            });
        }
        Some(self.items.remove(at))
    }

    /// Cancels `tracks` in any pending removal for `playlist_id` not yet sent to the provider,
    /// returning the restored rows and which toasts to close or settle.
    #[cfg(test)]
    fn take_back_tracks(
        &mut self,
        playlist_id: &ItemId,
        epoch: u64,
        tracks: &[TrackId],
        before: usize,
        is_showing: impl FnMut(usize) -> bool,
    ) -> TakenBack {
        let targets = self.targets(playlist_id, epoch);
        self.take_back_targets(
            playlist_id,
            Some(epoch),
            tracks,
            &targets,
            before,
            is_showing,
        )
    }

    /// Cancels `tracks` in unwritten holds for `playlist_id` using the stable row tokens captured
    /// in `targets` when an Add or Move started, so a rename during the in-flight read still
    /// cancels the original hold without touching any newer removal.
    fn take_back_targets(
        &mut self,
        playlist_id: &ItemId,
        epoch: Option<u64>,
        tracks: &[TrackId],
        targets: &HeldTargets,
        before: usize,
        mut is_showing: impl FnMut(usize) -> bool,
    ) -> TakenBack {
        let wanted: HashSet<_> = tracks.iter().map(TrackId::membership_key).collect();
        let wanted_tokens: HashSet<u64> = tracks
            .iter()
            .filter_map(|track| targets.local.get(track))
            .flatten()
            .copied()
            .collect();
        let mut taken = TakenBack::default();
        let mut index = 0;
        while index < self.items.len() {
            // An older Add must never undo a later removal of the same song.
            let matches = self.items[index].id < before
                && self.items[index].playlist == *playlist_id
                && epoch.is_none_or(|epoch| self.items[index].epoch == epoch)
                && self.items[index].stage != Stage::Writing;
            if !matches {
                index += 1;
                continue;
            }
            let (back, changed) = match &mut self.items[index].local {
                Some(local) => {
                    let mut back = Vec::new();
                    let mut changed = false;
                    local.entries.retain(|entry| {
                        if wanted_tokens.contains(&entry.token) {
                            changed = true;
                            if let Some(shown) = &entry.shown {
                                back.push(shown.clone());
                            }
                            false
                        } else {
                            true
                        }
                    });
                    (back, changed)
                }
                None => {
                    let held = &mut self.items[index];
                    let (back, kept): (Vec<TrackId>, Vec<TrackId>) =
                        std::mem::take(&mut held.rows).into_iter().partition(|row| {
                            let key = row.membership_key();
                            wanted.contains(key.as_ref())
                                && held.joined.get(key.as_ref()).is_none_or(|at| *at < before)
                        });
                    let changed = !back.is_empty();
                    self.items[index].rows = kept;
                    (back, changed)
                }
            };
            if !changed {
                index += 1;
                continue;
            }
            self.items[index].sync_visible_rows();
            taken.rows.extend(back);
            let shown = match self.items[index].stage {
                Stage::Shown(toast) if is_showing(toast) => Some(toast),
                _ => None,
            };
            if self.items[index].rows.is_empty() && !self.items[index].has_unresolved() {
                self.items.remove(index);
                if let Some(toast) = shown {
                    taken.closed.push(toast);
                }
            } else if self.items[index].rows.is_empty() {
                if let Some(toast) = shown {
                    taken.closed.push(toast);
                }
                self.items[index].stage = Stage::Waiting;
                index += 1;
            } else {
                if let Some(toast) = shown {
                    taken.settled.push((self.items[index].id, toast));
                } else {
                    self.items[index].stage = Stage::Waiting;
                }
                index += 1;
            }
        }
        taken
    }

    /// Drops waiting streaming removals from an account that has since gone.
    /// Local playlists share one store across folder changes, so accepted local removals stay queued.
    fn drop_stale_waiting(&mut self, epochs: [u64; 2]) {
        self.items.retain(|held| {
            held.stage != Stage::Waiting
                || Shelf::of(&held.playlist).local()
                || epochs[Shelf::Streaming.slot()] == held.epoch
        });
    }

    /// Split off the confirmed prefix of a sequential batch. A provider removes
    /// every copy of each ID, even when the page had several copies.
    fn confirm_prefix(&mut self, count: usize) -> Option<(ItemId, Vec<TrackId>)> {
        let held = self
            .items
            .iter_mut()
            .find(|held| held.stage == Stage::Writing)?;
        let removed: Vec<_> = self.requested.iter().take(count).cloned().collect();
        let ids: HashSet<_> = removed.iter().map(TrackId::membership_key).collect();
        match &mut held.local {
            Some(local) => local
                .entries
                .retain(|entry| !ids.contains(entry.original.membership_key().as_ref())),
            None => held
                .rows
                .retain(|row| !ids.contains(row.membership_key().as_ref())),
        }
        held.sync_visible_rows();
        Some((held.playlist.clone(), removed))
    }

    /// Marks the oldest waiting removal as writing and returns its index.
    fn start_next_waiting(&mut self) -> Option<usize> {
        let at = self
            .items
            .iter()
            .position(|held| held.stage == Stage::Waiting)?;
        self.requested = self.items[at].write_ids().into();
        self.items[at].stage = Stage::Writing;
        Some(at)
    }

    /// Removes the finished removal `hold`.
    fn finish(&mut self, hold: usize) -> Option<HeldRows> {
        let at = self.items.iter().position(|held| held.id == hold)?;
        let held = self.items.remove(at);
        self.requested = Arc::default();
        self.record_removal(&held.playlist);
        Some(held)
    }

    /// Reject reads begun before a provider write or a complete page confirmed a drop.
    fn record_removal(&mut self, playlist: &ItemId) {
        self.generation += 1;
        self.last_removal.insert(playlist.clone(), self.generation);
    }

    /// An overlapping listing may reuse a visible count but cannot supply a missing one.
    fn summary_count(
        &self,
        id: &ItemId,
        started: u64,
        current: impl FnOnce() -> Option<u32>,
        adjusted: impl FnOnce() -> u32,
    ) -> Option<u32> {
        match self.overlaps_write(id, started) {
            true => current(),
            false => Some(adjusted()),
        }
    }

    /// A summary has no track IDs to tell us which side of a write it observed.
    fn overlaps_write(&self, id: &ItemId, started: u64) -> bool {
        self.last_removal
            .get(id)
            .is_some_and(|generation| *generation > started)
            || self
                .items
                .iter()
                .any(|held| held.playlist == *id && held.stage == Stage::Writing)
    }

    /// Drops streaming removals and re-queues interrupted local ones, returning toasts to close.
    /// With `local_running`, the local write in flight was kept and settles itself.
    fn forget_streaming(&mut self, signed_out: bool, local_running: bool) -> Vec<usize> {
        if !local_running {
            self.requested = Arc::default();
        }
        self.last_removal.retain(|id, _| id.is_local());
        let mut closed = Vec::new();
        self.items
            .retain(|held| match Shelf::of(&held.playlist).local() {
                true => true,
                false => {
                    if let Stage::Shown(toast) = held.stage {
                        closed.push(toast);
                    }
                    false
                }
            });
        for held in &mut self.items {
            match held.stage {
                Stage::Writing if !local_running => held.stage = Stage::Waiting,
                Stage::Shown(toast) if signed_out => {
                    closed.push(toast);
                    held.stage = Stage::Waiting;
                }
                _ => {}
            }
        }
        closed
    }

    /// File deletion is final even while a playlist Undo or provider response is pending.
    fn prune_deleted(&mut self, ids: &HashSet<TrackId>) -> TakenBack {
        let mut changes = TakenBack::default();
        let mut affected = HashSet::new();
        self.items.retain_mut(|held| {
            if !held.playlist.is_local() {
                return true;
            }
            let before = held.rows.len();
            let changed = match &mut held.local {
                Some(local) => {
                    let entries_before = local.entries.len();
                    let playlist = held.playlist.as_str();
                    let migrations = local.migrations.as_deref();
                    local.entries.retain(|entry| {
                        let identity = migrations
                            .and_then(|migrations| {
                                migrations.migrated_playlist_track(playlist, &entry.original)
                            })
                            .or_else(|| entry.shown.clone())
                            .unwrap_or_else(|| entry.current.clone());
                        !ids.contains(&identity)
                    });
                    entries_before != local.entries.len()
                }
                None => {
                    held.rows.retain(|row| !ids.contains(row));
                    before != held.rows.len()
                }
            };
            if !changed {
                return true;
            }
            held.sync_visible_rows();
            affected.insert(held.playlist.clone());
            changes.retain_hold(held, before)
        });
        for playlist in affected {
            self.record_removal(&playlist);
        }
        changes
    }

    /// A listing containing provisional counts must not replace the offline copy.
    fn provisional(&self, shelf: Shelf) -> bool {
        self.items
            .iter()
            .any(|held| Shelf::of(&held.playlist) == shelf && !held.rows.is_empty())
    }

    /// Reconciles local holds for `local_epoch` after a same-roots rescan while retaining each
    /// hold's original client and IDs so per-client move and collision tracking stays aligned.
    #[cfg(test)]
    fn sync_local(&mut self, local_epoch: u64, current: &dyn PlaylistMigrations) -> LocalSync {
        let answers = run_durable_queries(self.durable_queries(local_epoch, None));
        self.apply_local_sync(local_epoch, current, &answers)
    }

    /// Applies pre-fetched off-thread durable answers for `local_epoch` against `current`.
    fn apply_local_sync(
        &mut self,
        local_epoch: u64,
        current: &dyn PlaylistMigrations,
        answers: &HashMap<usize, DurableAnswer>,
    ) -> LocalSync {
        let mut changes = TakenBack::default();
        let mut dropped: HashMap<ItemId, Vec<TrackId>> = HashMap::new();
        let mut held_tracks: HashMap<ItemId, Vec<TrackId>> = HashMap::new();
        let mut retry = false;
        let expected_scan = current.scan_id();
        self.items.retain_mut(|held| {
            if !held.playlist.is_local() || held.epoch != local_epoch {
                return true;
            }
            let Some(local) = &mut held.local else {
                return true;
            };
            if local.migrations.is_none() {
                return true;
            }
            let Some(answer) = answers.get(&held.id) else {
                return true;
            };
            let before = held.rows.len();
            match apply_local_entries(
                &held.playlist,
                local,
                expected_scan,
                |id| current.indexes_track(id),
                answer,
            ) {
                LocalReconcile::Applied {
                    dropped: playlist_dropped,
                    held: playlist_held,
                } => {
                    held.sync_visible_rows();
                    if !playlist_dropped.is_empty() {
                        dropped
                            .entry(held.playlist.clone())
                            .or_default()
                            .extend(playlist_dropped);
                    }
                    if !playlist_held.is_empty() {
                        held_tracks
                            .entry(held.playlist.clone())
                            .or_default()
                            .extend(playlist_held);
                    }
                }
                LocalReconcile::Retry => {
                    retry = true;
                    return true;
                }
            }
            changes.retain_hold(held, before)
        });
        for playlist in dropped.keys() {
            self.record_removal(playlist);
        }
        LocalSync {
            changes,
            dropped: dropped.into_iter().collect(),
            held: held_tracks.into_iter().collect(),
            retry,
        }
    }

    /// Closes Undo toasts for local removals from an earlier folder set and queues them to write
    /// to the shared playlist store without discarding accepted edits.
    fn release_stale_local(&mut self, local_epoch: u64) -> Vec<usize> {
        let mut closed = Vec::new();
        for held in &mut self.items {
            if !Shelf::of(&held.playlist).local() || held.epoch == local_epoch {
                continue;
            }
            if let Stage::Shown(toast) = held.stage {
                closed.push(toast);
                held.stage = Stage::Waiting;
            }
        }
        closed
    }

    /// Drops unwritten removals for a deleted playlist and returns their toasts to close.
    fn forget_playlist(&mut self, id: &ItemId) -> Vec<usize> {
        self.last_removal.remove(id);
        let mut closed = Vec::new();
        self.items.retain(|held| match held.stage {
            _ if held.playlist != *id => true,
            Stage::Writing => true,
            Stage::Shown(toast) => {
                closed.push(toast);
                false
            }
            Stage::Waiting => false,
        });
        closed
    }
}

/// Runs durable playlist lookups on a blocking worker thread.
fn run_durable_queries(queries: Vec<DurableQuery>) -> HashMap<usize, DurableAnswer> {
    queries
        .into_iter()
        .map(|query| {
            let result = query.migrations.durable_playlist_tracks(
                query.playlist.as_str(),
                &mut query.entries.iter().map(|(_, original)| original),
            );
            let queried_tokens = query.entries.into_iter().map(|(token, _)| token).collect();
            (
                query.hold_id,
                DurableAnswer {
                    queried_tokens,
                    result,
                },
            )
        })
        .collect()
}

/// Reconciles one local hold's entries against a pre-fetched durable SQLite lookup from its
/// original client and visibility in `expected_scan`. A store read error or scan mismatch
/// preserves the hold for retry; entries added after the lookup started stay untouched; otherwise
/// rows still in SQLite but omitted from the scan stay queued for deletion with `shown = None`,
/// and rows that collided or disappeared from SQLite are dropped.
fn apply_local_entries(
    playlist: &ItemId,
    local: &mut LocalHold,
    expected_scan: u64,
    is_visible: impl Fn(&TrackId) -> bool,
    answer: &DurableAnswer,
) -> LocalReconcile {
    let stored = match &answer.result {
        Ok(stored) => stored,
        Err(error) => {
            log::warn!("library: cannot verify stored local tracks in {playlist}: {error:#}");
            return LocalReconcile::Retry;
        }
    };
    if stored.scan != expected_scan {
        return LocalReconcile::Retry;
    }
    let mut dropped = Vec::new();
    let mut held = Vec::new();
    local.entries.retain_mut(|entry| {
        if !answer.queried_tokens.contains(&entry.token) {
            return true;
        }
        match stored.tracks.get(&entry.original).cloned() {
            Some(durable) if is_visible(&durable) => {
                entry.current = durable.clone();
                if entry.shown.as_ref() != Some(&durable) {
                    held.push(durable.clone());
                }
                entry.shown = Some(durable);
                true
            }
            Some(durable) => {
                entry.current = durable;
                if let Some(previous) = entry.shown.take() {
                    dropped.push(previous);
                }
                true
            }
            None => {
                if let Some(previous) = entry.shown.take() {
                    dropped.push(previous);
                }
                false
            }
        }
    });
    LocalReconcile::Applied { dropped, held }
}

/// Adjusts a provider playlist's `track_count` for rows currently withheld from it.
///
/// When `complete_tracks` is the playlist's full track list, only withheld rows still present in
/// it are subtracted, so a fresh snapshot that already excludes a track is never subtracted twice.
/// When only a summary or partial page is at hand, `withheld_rows` is subtracted directly.
fn adjusted_track_count(
    provider_count: u32,
    withheld: &HashSet<TrackId>,
    withheld_rows: u32,
    complete_tracks: Option<&[Track]>,
) -> u32 {
    if withheld.is_empty() {
        return provider_count;
    }
    let withheld_keys: HashSet<_> = withheld.iter().map(TrackId::membership_key).collect();
    let drop = match complete_tracks {
        Some(tracks) => tracks
            .iter()
            .filter(|track| {
                track
                    .id
                    .as_ref()
                    .is_some_and(|id| withheld_keys.contains(id.membership_key().as_ref()))
            })
            .count() as u32,
        None => withheld_rows,
    };
    provider_count.saturating_sub(drop)
}

/// Same as [`adjusted_track_count`], using a pre-extracted complete track-id list.
fn adjusted_track_count_ids(
    provider_count: u32,
    withheld: &HashSet<TrackId>,
    track_ids: &[TrackId],
) -> u32 {
    if withheld.is_empty() {
        return provider_count;
    }
    let withheld_keys: HashSet<_> = withheld.iter().map(TrackId::membership_key).collect();
    let drop = track_ids
        .iter()
        .filter(|id| withheld_keys.contains(id.membership_key().as_ref()))
        .count() as u32;
    provider_count.saturating_sub(drop)
}

/// Drops tracks whose ids are in `hidden`.
fn filter_hidden_tracks(tracks: &mut Vec<Track>, hidden: &HashSet<TrackId>) {
    if hidden.is_empty() {
        return;
    }
    tracks.retain(|track| !track.id.as_ref().is_some_and(|id| hidden.contains(id)));
}

/// Puts one part onto the shelf whole: its rows, then the word that it is complete.
fn place(
    state: &mut LibraryState,
    awaited: &mut Vec<LibraryPart>,
    landed: Landed,
    fatal: &[LibraryPart],
) {
    let part = landed.part();
    extend(state, landed);
    settle(state, awaited, part, fatal);
}

/// Puts one part's rows, or its failure, onto the shelf. A part arriving in pages passes here
/// once per page, so the rows already there stay and the new ones go behind them. A track the
/// provider cannot play is left out. Cached local files remain visible while their folder is
/// unavailable, with playback disabled until it can be read again.
fn extend(state: &mut LibraryState, landed: Landed) {
    if !matches!(state, LibraryState::Ready(_)) {
        *state = LibraryState::Ready(Ready::default());
    }
    let LibraryState::Ready(ready) = state else {
        return;
    };
    let Ready {
        tracks,
        playlists,
        albums,
        artists,
        problems,
    } = ready;
    let part = landed.part();
    match landed {
        Landed::Tracks(result) => tracks.extend(
            take(part, result, problems)
                .into_iter()
                .filter(|track| track.playable || track.id.as_ref().is_some_and(TrackId::is_local)),
        ),
        // Playlist responses are complete snapshots, including recovery reads.
        Landed::Playlists(result) => {
            let arrived = result.is_ok();
            let rows = take(part, result, problems);
            if arrived {
                *playlists = rows.into();
            }
        }
        Landed::Albums(result) => albums.extend(take(part, result, problems)),
        Landed::Artists(result) => artists.extend(take(part, result, problems)),
    }
}

/// Drops the rows a snapshot put on one part, the first time that part's own rows arrive. A
/// part that was never primed passes through untouched.
fn shed(state: &mut LibraryState, stale: &mut HashSet<LibraryPart>, part: LibraryPart) {
    if stale.remove(&part) {
        empty(state, part);
    }
}

/// Takes one part's rows off the shelf, leaving the others where they are.
fn empty(state: &mut LibraryState, part: LibraryPart) {
    let LibraryState::Ready(ready) = state else {
        return;
    };
    match part {
        LibraryPart::Tracks => ready.tracks.clear(),
        LibraryPart::Playlists => ready.playlists.clear(),
        LibraryPart::Albums => ready.albums.clear(),
        LibraryPart::Artists => ready.artists.clear(),
    }
}

/// Marks one part as fully arrived. Once every part has, a shelf whose fatal parts all failed
/// is failed as a whole.
fn settle(
    state: &mut LibraryState,
    awaited: &mut Vec<LibraryPart>,
    part: LibraryPart,
    fatal: &[LibraryPart],
) {
    awaited.retain(|waiting| *waiting != part);
    if !awaited.is_empty() {
        return;
    }
    let failure = {
        let LibraryState::Ready(ready) = state else {
            return;
        };
        let reasons: Vec<&str> = fatal
            .iter()
            .filter_map(|part| ready.problems.iter().find(|problem| problem.part == *part))
            .map(|problem| problem.reason.as_str())
            .collect();
        (reasons.len() == fatal.len()).then(|| reasons.join("\n"))
    };
    if let Some(reason) = failure {
        *state = LibraryState::Failed(reason);
    }
}

/// Puts one loaded favorites set onto a catalog shelf and says whether it arrived. A failure
/// only logs and leaves the set alone, since the catalog is still there to show and a snapshot
/// may have filled it.
///
/// Playlists never arrive here. The favorites sets exist because a catalog shelf lists
/// everything the provider has and needs the starred ones beside it; a shelf's playlists are
/// the listener's own whatever its shape, so there is no second set to load and no
/// `saved_playlists` on `MusicApi` to load it from.
fn star(held: &mut Held, landed: Landed) -> bool {
    held.starred.dates.take();
    match landed {
        Landed::Tracks(result) => hold("tracks", result, &mut held.starred.tracks),
        Landed::Albums(result) => hold("albums", result, &mut held.starred.albums),
        Landed::Artists(result) => hold("artists", result, &mut held.starred.artists),
        Landed::Playlists(_) => false,
    }
}

fn hold<T>(what: &str, result: anyhow::Result<Vec<T>>, into: &mut Rows<T>) -> bool {
    match result {
        Ok(rows) => {
            *into = rows.into();
            true
        }
        Err(error) => {
            log::warn!("library: cannot load the starred {what}: {error:#}");
            false
        }
    }
}

/// Maps each dated row with an id to its date.
fn dated<'a, K: Clone + Eq + Hash + 'a>(
    rows: impl Iterator<Item = (Option<&'a K>, Option<i64>)>,
) -> HashMap<K, i64> {
    rows.filter_map(|(id, at)| Some((id?.clone(), at?)))
        .collect()
}

/// The tracks `rows` names, each once, in the order they first come.
fn distinct(rows: &[TrackId]) -> Vec<TrackId> {
    let mut seen = HashSet::new();
    rows.iter()
        .filter(|track| seen.insert(*track))
        .cloned()
        .collect()
}

/// The text forms of `ids`, which is how a provider takes a list of tracks.
/// A playlist made from the queue, with how many songs went out, how many it holds now (`None`
/// when it could not be read back) and how many repeats were left at their first place.
struct SavedQueue {
    playlist: Playlist,
    sent: usize,
    held: Option<usize>,
    folded: usize,
}

impl SavedQueue {
    /// What the toast says. Anything short of every song is a warning or a failure, which closes
    /// by itself like any finished result.
    fn toast(&self) -> Toast {
        let name = self.playlist.name.clone();
        let toast = match self.held {
            Some(held) if held >= self.sent => {
                Toast::new(Outcome::Done, "toast-queue-saved").count(held)
            }
            Some(0) => Toast::new(Outcome::Failed, "toast-queue-saved-none"),
            Some(held) => Toast::new(Outcome::Warning, "toast-queue-saved-partly").count(held),
            None => Toast::new(Outcome::Warning, "toast-queue-saved-unread"),
        };
        let toast = toast.name(name);
        match self.folded {
            0 => toast,
            _ => toast.note("toast-queue-saved-once"),
        }
    }
}

/// How the queue's songs go into a new playlist of the account, worked out the same way for the
/// dialog that warns and for the save that does it.
#[derive(Debug, Default)]
pub struct QueuePlan {
    /// The songs that are sent, in order, each with how many later places of it are left out
    /// because the account's playlists hold a song once.
    pub songs: Vec<(Track, usize)>,
    /// Outside songs of a service the account's playlists cannot hold, every place counted.
    /// They are never sent, and never counted as repeats.
    pub unsupported: usize,
}

impl QueuePlan {
    /// Splits `tracks` into what is sent and what the account cannot hold. `takes` answers
    /// whether outside songs of a service can go in, and `repeats` whether a playlist holds a
    /// song more than once; when it does not, each song keeps its first place only.
    pub fn of(tracks: Vec<Track>, takes: impl Fn(&str) -> bool, repeats: bool) -> Self {
        let mut plan = Self::default();
        let mut places: HashMap<TrackId, usize> = HashMap::new();
        for track in tracks {
            let Some(id) = track.id.clone() else {
                continue;
            };
            if id.service().is_some_and(|service| !takes(service)) {
                plan.unsupported += 1;
                continue;
            }
            let key = id.membership_key().into_owned();
            if !repeats && let Some(&at) = places.get(&key) {
                plan.songs[at].1 += 1;
                continue;
            }
            places.insert(key, plan.songs.len());
            plan.songs.push((track, 0));
        }
        plan
    }

    /// How many later places of songs are left out as repeats.
    pub fn folded(&self) -> usize {
        self.songs.iter().map(|(_, folded)| folded).sum()
    }
}

fn texts(ids: &[TrackId]) -> Vec<String> {
    ids.iter().map(TrackId::to_string).collect()
}

fn stamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn take<T>(
    part: LibraryPart,
    result: anyhow::Result<Vec<T>>,
    problems: &mut Vec<Problem>,
) -> Vec<T> {
    result.unwrap_or_else(|error| {
        log::warn!("library: cannot load {}: {error:#}", part.label());
        problems.push(Problem {
            part,
            reason: format!("{error:#}"),
        });
        Vec::new()
    })
}

/// Whether the provider lists the item of `kind` and `id` as pinned. A provider may leave
/// unpinned items out entirely, so a missing item reads as unpinned.
fn holds_pin(items: &[music::PinTarget], kind: PinTargetKind, id: &ItemId) -> bool {
    items
        .iter()
        .any(|item| item.kind == kind && item.id == *id && item.pinned)
}

/// Reports whether a provider accepted a favorite update when a caller is waiting for it.
fn finish_save(completion: Option<oneshot::Sender<bool>>, succeeded: bool) {
    if let Some(completion) = completion {
        completion.send(succeeded).ok();
    }
}

impl Library {
    /// Favorites `item` or takes it out of the favorites, whichever it is not now. With
    /// `announce`, a removal is reported at once in a toast with an Undo and reaches the
    /// provider only once that toast goes, so an Undo never re-adds the favorite at the top.
    fn toggle_saved<S: Savable>(
        &mut self,
        mut item: S,
        announce: bool,
        completion: Option<oneshot::Sender<bool>>,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = item.id().cloned() else {
            finish_save(completion, false);
            return;
        };
        // a second click while the toast holds the removal back takes it back
        let key: Subject = id.clone().into();
        if self.release(S::FAMILY, &key, false) {
            self.withdraw(S::FAMILY, &HashSet::from([key]), cx);
            finish_save(completion, true);
            return;
        }
        let Some(shelf) = S::shelf(&id) else {
            finish_save(completion, false);
            return;
        };
        if S::requests(self).contains_key(&id)
            || !self.session.read(cx).saves(shelf, S::KIND)
            || self.refuse_guest(shelf, cx)
        {
            finish_save(completion, false);
            return;
        }
        let Some(client) = self.session.read(cx).client_of(shelf) else {
            finish_save(completion, false);
            return;
        };

        let previous = S::saved_now(self, &id);
        let saved = previous.is_none();
        if saved {
            item.stamp_added();
        }
        let shown = item.clone();
        let wait = (announce && !saved).then(|| {
            let (go, wait) = oneshot::channel();
            self.held_back.insert((S::FAMILY, key), go);
            let sweep = self.gather(S::FAMILY, cx);
            self.answer(sweep, previous.clone().map(S::gone), cx);
            wait
        });

        self.send_saved(shown.clone(), previous, wait, completion, client, cx);
        // held once the request is out, so the shelf keeps the change until it is answered
        S::hold(self, shown, saved);
        cx.notify();
    }

    /// Sends one favorite change to the provider and settles the shelf when it answers.
    /// `item` joins the favorites when `previous` is `None` and leaves them otherwise.
    fn send_saved<S: Savable>(
        &mut self,
        item: S,
        previous: Option<S>,
        wait: Option<oneshot::Receiver<bool>>,
        completion: Option<oneshot::Sender<bool>>,
        client: Arc<dyn MusicApi>,
        cx: &mut Context<Self>,
    ) {
        let saved = previous.is_none();
        let Some(id) = item.id().cloned() else {
            finish_save(completion, false);
            return;
        };
        let Some(shelf) = S::shelf(&id) else {
            finish_save(completion, false);
            return;
        };
        let request = item
            .clone()
            .ask(client, self.session.read(cx).features_of(shelf), saved);
        let answered = id.clone();
        let target = S::target(&id);
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            let go = match wait {
                Some(wait) => wait.await.unwrap_or(false),
                None => true,
            };
            let result = match go {
                true => Some(join(io.spawn(request)).await),
                false => None,
            };
            this.update(cx, |this, cx| {
                let succeeded = matches!(result, Some(Ok(())));
                S::requests(this).remove(&answered);
                S::answered(this, &answered);
                if succeeded {
                    item.confirmed(saved, cx);
                }
                match result {
                    Some(Ok(())) if saved => S::admit(this, item, cx),
                    // a refresh while the toast held the removal back can have listed it again
                    Some(Ok(())) => S::hold(this, item, false),
                    None => {
                        if let Some(previous) = previous {
                            S::hold(this, previous, true);
                        }
                    }
                    Some(Err(error)) => {
                        let name = match &previous {
                            Some(previous) => previous.title().to_owned(),
                            None => item.title().to_owned(),
                        };
                        match previous {
                            Some(previous) => S::hold(this, previous, true),
                            None => S::hold(this, item, false),
                        }
                        log::warn!("library: cannot update the {}: {error:#}", S::TROUBLE);
                        let key = match saved {
                            true => "toast-library-add-failed",
                            false => "toast-library-remove-failed",
                        };
                        Toasts::linked(Outcome::Failed, key, name, target, cx);
                    }
                }
                finish_save(completion, succeeded);
                this.schedule_notify(cx);
            })
            .ok();
        });
        S::requests(self).insert(id, task);
    }

    /// Says the library has changed once a pause in the favorite answers has passed. A burst of
    /// answers announces together, so a bulk favorite does not re-sort the open table and wake
    /// every observer once per item.
    fn schedule_notify(&mut self, cx: &mut Context<Self>) {
        if self.settling.is_some() {
            return;
        }
        self.settling = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE_PAUSE).await;
            this.update(cx, |this, cx| {
                this.settling = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Lets the favorite removal held back for `id` reach the provider, or with `go` false
    /// takes it back. Returns whether a request was still waiting for it.
    fn release(&mut self, family: Family, id: &Subject, go: bool) -> bool {
        self.held_back
            .remove(&(family, id.clone()))
            .is_some_and(|sender| sender.send(go).is_ok())
    }

    /// Drops `ids` from the toast its family shows, closing the toast once nothing is left.
    fn withdraw(&mut self, family: Family, ids: &HashSet<Subject>, cx: &mut Context<Self>) {
        let Some(Raised { toast, mut gone }) = self.raised.remove(&family) else {
            return;
        };
        if !showing(toast, cx) {
            return;
        }
        gone.retain(|removed| !removed.gone.id().is_some_and(|id| ids.contains(&id)));
        match gone.is_empty() {
            true => Toasts::close(toast, cx),
            false => {
                self.raised.insert(
                    family,
                    Raised {
                        toast,
                        gone: Vec::new(),
                    },
                );
                self.raise(family, gone, cx);
            }
        }
    }

    /// The sweep that removals of `family` started during this turn join, opened by the first
    /// of them. The end of the turn counts as one more answer, given once the turn is over, so
    /// a loop of removals is reported once rather than once per item.
    fn gather(&mut self, family: Family, cx: &mut Context<Self>) -> usize {
        if let Some(id) = self.gathering.get(&family)
            && let Some(sweep) = self.sweeps.get_mut(id)
        {
            sweep.left += 1;
            return *id;
        }
        let id = self.next_sweep;
        self.next_sweep += 1;
        self.sweeps.insert(
            id,
            Sweep {
                family,
                left: 2,
                gone: Vec::new(),
            },
        );
        self.gathering.insert(family, id);
        let library = cx.weak_entity();
        cx.defer(move |cx| {
            library
                .update(cx, |this, cx| {
                    if this.gathering.get(&family) == Some(&id) {
                        this.gathering.remove(&family);
                    }
                    this.answer(id, None, cx);
                })
                .ok();
        });
        id
    }

    /// Counts one answer toward sweep `id`, keeping what it removed, and reports the sweep once
    /// every answer is in.
    fn answer(&mut self, id: usize, gone: Option<Gone>, cx: &mut Context<Self>) {
        let Some(sweep) = self.sweeps.get_mut(&id) else {
            return;
        };
        if let Some(gone) = gone {
            let shelf = gone
                .id()
                .and_then(|id| id.shelf())
                .unwrap_or(Shelf::Streaming);
            let epoch = self.epochs[shelf.slot()];
            sweep.gone.push(Removed { gone, epoch });
        }
        sweep.left = sweep.left.saturating_sub(1);
        if sweep.left > 0 {
            return;
        }
        if let Some(sweep) = self.sweeps.remove(&id) {
            self.raise(sweep.family, sweep.gone, cx);
        }
    }

    /// Reports what a family's removals took, with an Undo that puts all of it back. A toast
    /// the family showed before and is still up takes these in too, rather than a second one
    /// the stack would drop as a duplicate along with its Undo.
    fn raise(&mut self, family: Family, gone: Vec<Removed>, cx: &mut Context<Self>) {
        if gone.is_empty() {
            return;
        }
        // what a toast that has gone could put back is let go of with it
        self.raised.retain(|_, raised| showing(raised.toast, cx));
        let up = self.raised.remove(&family);
        let (shown, mut all) = match up {
            Some(raised) => (Some(raised.toast), raised.gone),
            None => (None, Vec::new()),
        };
        let replaced: HashSet<Subject> = gone
            .iter()
            .filter_map(|removed| removed.gone.id())
            .collect();
        all.retain(|known| !known.gone.id().is_some_and(|id| replaced.contains(&id)));
        all.extend(gone);

        let library = cx.weak_entity();
        let back = all.clone();
        let ids: Rc<[Subject]> = all.iter().filter_map(|removed| removed.gone.id()).collect();
        let send = move |cx: &mut App| {
            library
                .update(cx, |this, cx| {
                    for id in ids.iter() {
                        this.release(family, id, true);
                    }
                    cx.notify();
                })
                .ok();
        };
        let library = cx.weak_entity();
        let toast = family
            .notice(&all)
            .undo(move |cx| {
                library
                    .update(cx, |this, cx| this.put_back(back.clone(), cx))
                    .ok();
            })
            .on_dismiss(send.clone())
            .on_expire(send);
        let toast = match shown {
            Some(id) => {
                Toasts::settle(id, toast, cx);
                id
            }
            None => Toasts::post(toast, cx),
        };
        self.raised.insert(family, Raised { toast, gone: all });
    }

    /// Puts back what an Undo reports removed. A favorite's removal is still held back, so it
    /// is only taken back. Anything else goes back through the path a plain add takes, unless
    /// it is back already, on its way back, or removed under an account or folder set that has
    /// since changed.
    fn put_back(&mut self, gone: Vec<Removed>, cx: &mut Context<Self>) {
        let mut playlists = Vec::new();
        for Removed { gone, epoch } in gone {
            let Some(id) = gone.id() else {
                continue;
            };
            if self.release(gone.family(), &id, false)
                || id
                    .shelf()
                    .is_none_or(|shelf| self.epochs[shelf.slot()] != epoch)
            {
                continue;
            }
            match gone {
                Gone::LibraryTrack(track)
                    if !track
                        .id
                        .as_ref()
                        .is_some_and(|id| self.track_in_library(id)) =>
                {
                    self.set_track_in_library(track, true, cx)
                }
                Gone::LibraryAlbum(album) if !self.in_library(&album.id) => {
                    self.set_album_in_library(album, true, cx)
                }
                Gone::Playlist(playlist) if self.playlist(&playlist.id).is_none() => {
                    playlists.push(playlist)
                }
                _ => {}
            }
        }
        self.follow_again(playlists, cx);
    }
}

trait Savable: Clone + Send + Sized + 'static {
    const TROUBLE: &'static str;
    /// The family whose toast reports this kind's removals.
    const FAMILY: Family;
    /// What the provider is asked whether it lets the listener heart, before anything changes.
    const KIND: MediaKind;

    /// What this kind is known by: a track by its [`TrackId`], an album or artist by its
    /// [`ItemId`].
    type Id: Clone + Eq + Hash + std::fmt::Display + Send + Into<Subject> + 'static;

    fn id(&self) -> Option<&Self::Id>;
    /// The shelf the item sits on, `None` for an outside song, which cannot be a favorite.
    fn shelf(id: &Self::Id) -> Option<Shelf>;
    fn title(&self) -> &str;
    /// What an Undo needs to favorite this again.
    fn gone(self) -> Gone;
    fn target(id: &Self::Id) -> Option<Target>;
    fn stamp_added(&mut self) {}
    fn saved_now(library: &Library, id: &Self::Id) -> Option<Self>;
    fn requests(library: &mut Library) -> &mut HashMap<Self::Id, Task<()>>;
    fn hold(library: &mut Library, item: Self, saved: bool);
    /// What else the shelf does once the provider has agreed to the favorite. Nothing for
    /// most kinds.
    fn admit(_library: &mut Library, _item: Self, _cx: &mut Context<Library>) {}
    /// Tells the rest of the app that the provider confirmed the change. Nothing for most kinds.
    fn confirmed(&self, _saved: bool, _cx: &mut Context<Library>) {}
    /// Settles what the shelf kept while the request for `id` was out, once it is answered.
    /// Nothing for most kinds.
    fn answered(_library: &mut Library, _id: &Self::Id) {}
    /// The request that makes the change, built from what the shelf's provider offers before
    /// it goes out on the network runtime.
    fn ask(
        self,
        client: Arc<dyn MusicApi>,
        features: &Features,
        saved: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<Self>;
}

impl Savable for Track {
    const TROUBLE: &'static str = "saved track";
    const FAMILY: Family = Family::SavedTracks;
    const KIND: MediaKind = MediaKind::Track;
    type Id = TrackId;

    fn gone(self) -> Gone {
        Gone::SavedTrack(self)
    }

    fn id(&self) -> Option<&TrackId> {
        self.id.as_ref()
    }

    fn shelf(id: &TrackId) -> Option<Shelf> {
        Shelf::of_track(id)
    }

    fn title(&self) -> &str {
        &self.name
    }

    fn target(id: &TrackId) -> Option<Target> {
        Some(Target::Song(SharedString::from(id.to_string())))
    }

    fn stamp_added(&mut self) {
        self.added_at = Some(stamp());
    }

    fn saved_now(library: &Library, id: &TrackId) -> Option<Self> {
        library.track_favorites(id)?.tracks.find(id).cloned()
    }

    fn requests(library: &mut Library) -> &mut HashMap<TrackId, Task<()>> {
        &mut library.pending
    }

    fn hold(library: &mut Library, item: Self, saved: bool) {
        library.set_saved(item, saved);
    }

    /// Forgets the change once no load can miss it.
    fn answered(library: &mut Library, id: &TrackId) {
        let Some(shelf) = Shelf::of_track(id) else {
            return;
        };
        let held = library.held_mut(shelf);
        if !held.reading_favorites() {
            held.edits.retain(|(edited, _)| edited != id);
        }
    }

    fn confirmed(&self, saved: bool, cx: &mut Context<Library>) {
        if !saved
            && self
                .id
                .as_ref()
                .is_some_and(|id| Shelf::of_track(id) == Some(Shelf::Streaming))
        {
            cx.emit(LibraryEvent::TrackUnsaved);
        }
    }

    /// Announces the favorite and puts the track onto the shelf's own pages where the library
    /// is a set apart from the favorites. Apple Music, the one such provider, adds a favorited
    /// song to the library itself, so the Songs page lists it without a reload, at the end
    /// Apple will list it.
    fn admit(library: &mut Library, track: Self, cx: &mut Context<Library>) {
        cx.emit(LibraryEvent::TrackSaved);
        let Some(id) = track.id.clone() else {
            return;
        };
        let Some(shelf) = Shelf::of_track(&id) else {
            return;
        };
        if !library.session.read(cx).shape_of(shelf).editable() {
            return;
        }
        let held = library.held_mut(shelf);
        let arrival = held.arrival.unwrap_or(Arrival::NewestFirst);
        let Some(ready) = held.ready_mut() else {
            return;
        };
        if ready.tracks.iter().any(|known| known.id == track.id) {
            return;
        }
        arrival.admit(&mut ready.tracks, track);
    }

    fn ask(
        self,
        client: Arc<dyn MusicApi>,
        features: &Features,
        saved: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        send_favorite(client, features.get::<dyn SongFavorites>(), self, saved)
    }
}

impl Savable for Album {
    type Id = ItemId;

    fn shelf(id: &ItemId) -> Option<Shelf> {
        Some(Shelf::of(id))
    }

    const TROUBLE: &'static str = "saved album";
    const FAMILY: Family = Family::SavedAlbums;
    const KIND: MediaKind = MediaKind::Album;

    fn gone(self) -> Gone {
        Gone::SavedAlbum(self)
    }

    fn id(&self) -> Option<&ItemId> {
        Some(&self.id)
    }

    fn title(&self) -> &str {
        &self.name
    }

    fn target(id: &ItemId) -> Option<Target> {
        Some(Target::Album(SharedString::from(id.to_string())))
    }

    fn stamp_added(&mut self) {
        self.added_at = Some(stamp());
    }

    fn saved_now(library: &Library, id: &ItemId) -> Option<Self> {
        library.favorites(id)?.albums.find(id).cloned()
    }

    fn requests(library: &mut Library) -> &mut HashMap<ItemId, Task<()>> {
        &mut library.pending_albums
    }

    fn hold(library: &mut Library, item: Self, saved: bool) {
        library.set_album_saved(item, saved);
    }

    /// Puts the album at the top of the shelf's Albums page where the library is a set apart
    /// from the favorites, since Apple Music adds a favorited album to the library too.
    fn admit(library: &mut Library, album: Self, cx: &mut Context<Library>) {
        let shelf = Shelf::of(&album.id);
        if !library.session.read(cx).shape_of(shelf).editable() {
            return;
        }
        let Some(ready) = library.held_mut(shelf).ready_mut() else {
            return;
        };
        if ready.albums.iter().any(|known| known.id == album.id) {
            return;
        }
        ready.albums.insert(0, album);
    }

    fn ask(
        self,
        client: Arc<dyn MusicApi>,
        _features: &Features,
        saved: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        async move { client.set_album_saved(self.id.as_str(), saved).await }
    }
}

impl Savable for SavedArtist {
    type Id = ItemId;

    fn shelf(id: &ItemId) -> Option<Shelf> {
        Some(Shelf::of(id))
    }

    const TROUBLE: &'static str = "favorite artist";
    const FAMILY: Family = Family::SavedArtists;
    const KIND: MediaKind = MediaKind::Artist;

    fn gone(self) -> Gone {
        Gone::SavedArtist(self)
    }

    fn id(&self) -> Option<&ItemId> {
        Some(&self.id)
    }

    fn title(&self) -> &str {
        &self.name
    }

    fn target(id: &ItemId) -> Option<Target> {
        Some(Target::Artist(SharedString::from(id.to_string())))
    }

    fn stamp_added(&mut self) {
        self.added_at = Some(stamp());
    }

    fn saved_now(library: &Library, id: &ItemId) -> Option<Self> {
        library.favorites(id)?.artists.find(id).cloned()
    }

    fn requests(library: &mut Library) -> &mut HashMap<ItemId, Task<()>> {
        &mut library.pending_artists
    }

    fn hold(library: &mut Library, item: Self, saved: bool) {
        library.set_artist_saved(item, saved);
    }

    fn confirmed(&self, saved: bool, cx: &mut Context<Library>) {
        cx.emit(LibraryEvent::ArtistFollowed(self.clone(), saved));
    }

    fn ask(
        self,
        client: Arc<dyn MusicApi>,
        _features: &Features,
        saved: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        async move { client.set_artist_saved(self.id.as_str(), saved).await }
    }
}

pub enum LibraryEvent {
    PlaylistGone(ItemId),
    /// A playlist folder deleted from the account.
    FolderGone(ItemId),
    /// A playlist an Undo brought back into the library after `PlaylistGone` took it out.
    PlaylistBack(ItemId),
    TrackAdded {
        playlist: ItemId,
    },
    /// The provider dropped every copy of `tracks` from the playlist.
    TracksDropped {
        playlist: ItemId,
        tracks: Vec<TrackId>,
    },
    /// Every copy of `tracks` left the playlist on screen, while the provider waits for the
    /// toast with the Undo to go before it hears of it.
    TracksHeld {
        playlist: ItemId,
        tracks: Vec<TrackId>,
    },
    /// An Undo, or a provider that refused the removal, put held tracks back into the playlist.
    TracksRestored {
        playlist: ItemId,
        tracks: Vec<TrackId>,
    },
    TracksHidden(Vec<TrackId>),
    /// The provider agreed to favorite a track the listener liked in Musicat.
    TrackSaved,
    /// The provider confirmed that a song left Liked Songs.
    TrackUnsaved,
    /// The provider confirmed a change to the listener's followed artists.
    ArtistFollowed(SavedArtist, bool),
    /// A playlist a failed change may have altered in part, or whose cover changed, so a page
    /// showing it loads it again.
    PlaylistChanged(ItemId),
    /// A playlist whose full details came back from a metadata update, so a page showing it adopts
    /// the new snapshot immediately.
    PlaylistUpdated(Arc<PlaylistDetail>),
    /// A remote playlist edit with the revision reported by its provider.
    PlaylistChangedRemotely(ItemId, Option<Vec<u8>>),
    /// The provider answered `open_smart_playlist`; the rules editor reads `smart_editing`.
    SmartPlaylistReady(ItemId),
    /// A playlist's new order was written, so a page that put off loading it again can do it now.
    PlaylistReordered(ItemId),
    /// Writing a playlist's new order failed, so a page showing it loads the order the provider
    /// kept.
    ReorderFailed(ItemId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LibraryPart {
    Tracks,
    Playlists,
    Albums,
    Artists,
}

impl LibraryPart {
    const ALL: [Self; 4] = [Self::Tracks, Self::Playlists, Self::Albums, Self::Artists];

    /// How the part names itself in a snapshot key, which is also how a log line calls it.
    pub(crate) fn key(self) -> &'static str {
        self.label()
    }

    fn label(self) -> &'static str {
        match self {
            Self::Tracks => "songs",
            Self::Playlists => "playlists",
            Self::Albums => "albums",
            Self::Artists => "artists",
        }
    }
}

pub struct Problem {
    pub part: LibraryPart,
    pub reason: String,
}

/// What a shelf shows once loaded. A part that failed is empty and named in `problems`.
#[derive(Default)]
pub struct Ready {
    pub tracks: Rows<Track>,
    pub playlists: Rows<Playlist>,
    pub albums: Rows<Album>,
    pub artists: Rows<SavedArtist>,
    pub problems: Vec<Problem>,
}

/// Library rows that share their allocation with snapshot writers until a mutation needs its own copy.
/// The first lookup after a mutation rebuilds the ID index.
pub struct Rows<T> {
    rows: Arc<Vec<T>>,
    /// Where each id sits, until anything takes the rows for writing. Boxed, so a shelf that
    /// never looks a row up pays a pointer for it.
    index: OnceCell<Box<Index>>,
}

impl<T> Rows<T> {
    /// The rows as they stand, shared rather than copied.
    pub(crate) fn share(&self) -> Arc<Vec<T>> {
        Arc::clone(&self.rows)
    }

    /// Empties the list. Rows a snapshot write still holds are left to it rather than copied.
    fn clear(&mut self) {
        self.index.take();
        match Arc::get_mut(&mut self.rows) {
            Some(rows) => rows.clear(),
            None => self.rows = Arc::default(),
        }
    }
}

impl<T> Rows<T> {
    /// The first row whose id is `key`, found without walking the rows.
    fn find(&self, key: &T::Key) -> Option<&T>
    where
        T: Keyed,
    {
        self.index
            .get_or_init(|| Box::new(Index::of(&self.rows)))
            .find(&self.rows, key)
    }

    /// Whether a row's id is `key`.
    fn holds(&self, key: &T::Key) -> bool
    where
        T: Keyed,
    {
        self.find(key).is_some()
    }
}

impl<T> Default for Rows<T> {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl<T> From<Vec<T>> for Rows<T> {
    fn from(rows: Vec<T>) -> Self {
        Self {
            rows: Arc::new(rows),
            index: OnceCell::new(),
        }
    }
}

impl<T> Deref for Rows<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.rows
    }
}

impl<T: Clone> DerefMut for Rows<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        self.index.take();
        Arc::make_mut(&mut self.rows)
    }
}

/// A row that a shelf can find by its id.
trait Keyed {
    type Key: ?Sized + Eq + Hash;

    fn key(&self) -> Option<&Self::Key>;
}

impl Keyed for Track {
    type Key = TrackId;

    fn key(&self) -> Option<&TrackId> {
        self.id.as_ref()
    }
}

impl Keyed for Album {
    type Key = ItemId;

    fn key(&self) -> Option<&ItemId> {
        Some(&self.id)
    }
}

impl Keyed for SavedArtist {
    type Key = ItemId;

    fn key(&self) -> Option<&ItemId> {
        Some(&self.id)
    }
}

impl Keyed for Playlist {
    type Key = ItemId;

    fn key(&self) -> Option<&ItemId> {
        Some(&self.id)
    }
}

/// Maps ID hashes to row positions using one `u64` and one `u32` per occupied entry.
/// Different IDs with the same hash use `spill`.
#[derive(Default)]
struct Index {
    slots: HashMap<u64, u32, BuildHasherDefault<Hashed>>,
    spill: Vec<u32>,
}

/// Files a key that is a hash already as it is, rather than hashing it a second time.
#[derive(Default)]
struct Hashed(u64);

impl Hasher for Hashed {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(byte);
        }
    }

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

impl Index {
    /// Builds the index, keeping the first row for each ID.
    fn of<T: Keyed>(rows: &[T]) -> Self {
        let mut index = Index {
            slots: HashMap::with_capacity_and_hasher(rows.len(), BuildHasherDefault::default()),
            spill: Vec::new(),
        };
        for (at, row) in rows.iter().enumerate() {
            let Some(key) = row.key() else {
                continue;
            };
            match index.slots.entry(hashed(key)) {
                hash_map::Entry::Vacant(slot) => {
                    slot.insert(at as u32);
                }
                // the first row with an id stays the one found, as a walk would find it
                hash_map::Entry::Occupied(slot) => {
                    if rows[*slot.get() as usize].key() != Some(key) {
                        index.spill.push(at as u32);
                    }
                }
            }
        }
        index
    }

    /// Checks the ID on the indexed row and looks through collisions if it differs.
    fn find<'a, T: Keyed>(&self, rows: &'a [T], key: &T::Key) -> Option<&'a T> {
        let held = |at: &u32| rows.get(*at as usize).filter(|row| row.key() == Some(key));
        self.slots
            .get(&hashed(key))
            .and_then(held)
            .or_else(|| self.spill.iter().find_map(held))
    }
}

/// The hash an [`Index`] files an id under.
fn hashed<K: ?Sized + Hash>(key: &K) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

pub enum LibraryState {
    Empty,
    Loading,
    Ready(Ready),
    Failed(String),
}

impl LibraryState {
    pub fn ready(&self) -> Option<&Ready> {
        match self {
            Self::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    pub fn tracks(&self) -> &[Track] {
        self.ready().map_or(&[], |ready| ready.tracks.as_slice())
    }

    pub fn playlists(&self) -> &[Playlist] {
        self.ready().map_or(&[], |ready| ready.playlists.as_slice())
    }

    pub fn albums(&self) -> &[Album] {
        self.ready().map_or(&[], |ready| ready.albums.as_slice())
    }

    pub fn artists(&self) -> &[SavedArtist] {
        self.ready().map_or(&[], |ready| ready.artists.as_slice())
    }
}

/// Normalize only the membership index. Playlist order and edits need the stored ids.
fn membership_keys(tracks: impl IntoIterator<Item = TrackId>) -> HashSet<TrackId> {
    tracks
        .into_iter()
        .map(|id| match id.membership_key() {
            std::borrow::Cow::Owned(key) => key,
            std::borrow::Cow::Borrowed(_) => id,
        })
        .collect()
}

/// The applied track membership and its provider revision.
#[derive(Default)]
struct Membership {
    tracks: HashSet<TrackId>,
    revision: Option<Vec<u8>>,
    /// Only recordings with noncanonical stored ids need a reverse index for menu removals.
    spellings: HashMap<TrackId, Vec<TrackId>>,
}

impl Membership {
    fn new(ids: impl IntoIterator<Item = TrackId>, revision: Option<Vec<u8>>) -> Self {
        let mut membership = Self {
            revision,
            ..Default::default()
        };
        membership.extend(ids);
        membership
    }

    fn extend(&mut self, ids: impl IntoIterator<Item = TrackId>) {
        for id in ids {
            if let std::borrow::Cow::Owned(key) = id.membership_key() {
                let rows = self.spellings.entry(key.clone()).or_insert_with(|| {
                    if self.tracks.contains(&key) {
                        vec![key.clone()]
                    } else {
                        Vec::new()
                    }
                });
                if !rows.contains(&id) {
                    rows.push(id);
                }
                self.tracks.insert(key);
            } else {
                if let Some(rows) = self.spellings.get_mut(&id)
                    && !rows.contains(&id)
                {
                    rows.push(id.clone());
                }
                self.tracks.insert(id);
            }
        }
    }

    fn remove(&mut self, id: &TrackId) {
        let key = id.membership_key();
        self.tracks.remove(key.as_ref());
        self.spellings.remove(key.as_ref());
    }

    /// A menu selection names recordings, whereas Undo and counts need the actual saved rows.
    fn selected_rows(&self, selection: &[TrackId]) -> Vec<TrackId> {
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        for id in selection {
            if id.service() != Some(music::SOUNDCLOUD) {
                rows.push(id.clone());
                continue;
            }
            let key = id.membership_key();
            if !self.tracks.contains(key.as_ref()) || !seen.insert(key.clone()) {
                continue;
            }
            match self.spellings.get(key.as_ref()) {
                Some(stored) => rows.extend_from_slice(stored),
                None => rows.push(key.into_owned()),
            }
        }
        rows
    }
}

/// An empty acknowledgement can mean the song was added on another device.
/// Drop the old membership and reload the page without claiming an insertion.
fn record_insertions(
    contents: &mut HashMap<ItemId, Membership>,
    playlist: &ItemId,
    inserted: Vec<TrackId>,
) -> LibraryEvent {
    if inserted.is_empty() {
        contents.remove(playlist);
        return LibraryEvent::PlaylistChanged(playlist.clone());
    }
    if let Some(membership) = contents.get_mut(playlist) {
        membership.revision = None;
        membership.extend(inserted);
    }
    LibraryEvent::TrackAdded {
        playlist: playlist.clone(),
    }
}

impl gpui::EventEmitter<LibraryEvent> for Library {}

pub struct Library {
    shelves: [Held; 2],
    session: Entity<Session>,
    io: Io,
    playlist_task: Option<Task<()>>,
    /// The shelf the running playlist change writes to. A local one outlives the account.
    playlist_shelf: Shelf,
    /// The removal generation at which each shelf last gained or lost a playlist. A whole
    /// listing read before then would undo that on screen, so it is read again instead.
    roster: [u64; 2],
    /// Reads the streaming playlists again after one changed elsewhere, without the rest of
    /// the shelf.
    relisting: Option<Task<()>>,
    // An empty map requests the full playlist list.
    pending_relist: Option<HashMap<ItemId, Option<Vec<u8>>>>,
    pin_targets_task: Option<Task<()>>,
    pin_task: Option<Task<()>>,
    pin_targets: Option<Vec<music::PinTarget>>,
    pending: HashMap<TrackId, Task<()>>,
    pending_albums: HashMap<ItemId, Task<()>>,
    pending_artists: HashMap<ItemId, Task<()>>,
    /// Favorite removals whose request waits for their toast to go, by id. Sending `false`
    /// takes one back before the provider hears of it.
    held_back: HashMap<(Family, Subject), oneshot::Sender<bool>>,
    /// Tracks and albums on their way into or out of the provider's own library, by id.
    pending_library: HashMap<Subject, Task<()>>,
    contents: HashMap<ItemId, Membership>,
    hidden_local_tracks: HashSet<TrackId>,
    reading: HashMap<ItemId, Rc<Task<()>>>,
    mosaics: mosaic::Tasks,
    snapshots: Snapshots,
    priming: [Option<Task<()>>; 2],
    /// Whether each shelf is done reading the last run's snapshot, found or not.
    primed: [bool; 2],
    /// The account each shelf last read its snapshot for, so the session settling again on the
    /// same account does not read it twice.
    asked: [Option<String>; 2],
    /// Counts the accounts and folder sets each shelf has had, so an Undo made under one never
    /// acts on the next.
    epochs: [u64; 2],
    /// The streaming provider whose snapshots are in use, kept until `SessionEvent::SignedOut`
    /// purges them so a provider switch never forgets the incoming provider instead.
    streaming_provider: Option<&'static str>,
    /// A rescan of the same roots still writes to the same local playlists.
    local_roots: HashSet<PathBuf>,
    /// Every installed scan replaces the client, even when the folder set stays the same.
    local_scan: u64,
    sweeps: HashMap<usize, Sweep>,
    /// The sweep each family is gathering this turn's removals into.
    gathering: HashMap<Family, usize>,
    next_sweep: usize,
    raised: HashMap<Family, Raised>,
    /// Row removals the provider has not been asked for yet or has not answered, oldest first.
    held_rows: HeldQueue,
    /// Normal quits and update drains allow accepted removals to finish before exiting.
    quitting: Option<Task<()>>,
    /// Coordinates normal quits, CLI quit waiters, and pre-install update handoffs.
    quit: crate::QuitGate,
    /// Holds the short flush wait before `cx.quit()` once shutdown is committed.
    quit_commit: Option<Task<()>>,
    /// Waits for the change running now before the next held row removal is written.
    rows_timer: Option<Task<()>>,
    /// Retries local hold reconciliation after a store read failure or scan mismatch.
    local_sync_timer: Option<Task<()>>,
    /// In-flight off-thread durable lookup for `sync_local_holds`.
    local_sync_task: Option<Task<()>>,
    /// In-flight off-thread durable lookups triggered by playlist reads, keyed by playlist id.
    local_reconcile_tasks: HashMap<ItemId, Task<()>>,
    /// The smart playlist the rules editor has open, once `open_smart_playlist` answers.
    pub smart_editing: Option<SmartEditing>,
    /// Counts the opens so a slow read for an earlier playlist never lands over a later
    /// one's answer.
    smart_opening: u64,
    /// The new orders not written yet, by playlist id.
    reorders: HashMap<ItemId, PendingOrder>,
    /// Waits out a pause in the listener's moves before the next order is written.
    reorder_timer: Option<Task<()>>,
    /// The playlist whose new order is being written now.
    writing_order: Option<ItemId>,
    /// Waits out a pause in the favorite answers before the library announces it.
    settling: Option<Task<()>>,
}

impl Library {
    pub fn new(
        session: Entity<Session>,
        io: Io,
        cache: storage::Cache,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, session, event, cx| match event {
            SessionEvent::SignedIn => {
                this.epochs[Shelf::Streaming.slot()] += 1;
                this.streaming_provider = session.read(cx).provider_slug();
                this.smart_opening += 1;
                this.smart_editing = None;
                this.pin_task = None;
                this.relisting = None;
                this.pending_relist = None;
                if !session.read(cx).authenticated() {
                    let local = this.drop_streaming_change();
                    this.forget_reorders(cx);
                    this.forget_held_rows(false, local, cx);
                    this.pin_targets_task = None;
                    this.pin_targets = None;
                    this.held_mut(Shelf::Streaming).clear(Shape::Saved);
                    cx.notify();
                    return;
                }
                let local = this.drop_streaming_change();
                this.forget_reorders(cx);
                this.forget_held_rows(false, local, cx);
                this.pending.clear();
                this.pending_albums.clear();
                this.pending_artists.clear();
                let favorite = |family: &Family| {
                    matches!(
                        family,
                        Family::SavedTracks | Family::SavedAlbums | Family::SavedArtists
                    )
                };
                this.sweeps.retain(|_, sweep| !favorite(&sweep.family));
                this.gathering.retain(|family, _| !favorite(family));
                this.pin_targets = None;
                this.sync_pin_targets(cx);
                // writes queued before this sign-in were another sign-in's, which may have been
                // another account's
                this.snapshots.retire();
                // rows the launch started from, or an earlier account left behind across an
                // offline transition, belong to that account, so another account signing in
                // begins from nothing rather than from them
                let account = session.read(cx).account_id().map(str::to_owned);
                let scope = this.scope_of(Shelf::Streaming, cx);
                let held = this.held_mut(Shelf::Streaming);
                if (held.owner.is_some() && held.owner != scope)
                    || (held.primed_for.is_some() && held.primed_for != account)
                {
                    let shape = held.shape;
                    held.clear(shape);
                    held.state = LibraryState::Loading;
                }
                this.prime(Shelf::Streaming, cx);
                this.load(Shelf::Streaming, cx);
            }
            SessionEvent::SignedOut => {
                this.epochs[Shelf::Streaming.slot()] += 1;
                this.smart_opening += 1;
                this.smart_editing = None;
                this.sweeps.clear();
                this.gathering.clear();
                this.raised.clear();
                this.held_back.clear();
                this.forget(Shelf::Streaming, cx);
                this.pin_task = None;
                this.pin_targets_task = None;
                this.pin_targets = None;
                this.contents.clear();
                this.reading.clear();
                this.mosaics.clear();
                let local = this.drop_streaming_change();
                this.relisting = None;
                this.pending_relist = None;
                this.forget_reorders(cx);
                this.forget_held_rows(true, local, cx);
                this.pending.clear();
                this.pending_albums.clear();
                this.pending_artists.clear();
                this.pending_library.clear();
                this.held_mut(Shelf::Streaming).clear(Shape::Saved);
                // once every entity has let go of the account's rows, the heap is handed back
                let io = this.io.clone();
                cx.defer(move |_| io.trim_heap_after_burst());
                cx.notify();
            }
            // What was loaded stays up, read through the downloads filter.
            SessionEvent::WentOffline => {}
            // a load begun before the connection came back may hang on the dead one
            SessionEvent::Reconnected => this.refresh_now(Shelf::Streaming, cx),
            SessionEvent::LocalChanged => {
                this.local_scan += 1;
                let roots = session.read(cx).local_roots();
                let client = session.read(cx).client_of(Shelf::Local);
                this.local_reconcile_tasks.clear();
                // a membership read of the earlier scan must not land over this one's
                this.reading.retain(|id, _| !id.is_local());
                if this.local_roots != roots || client.is_none() {
                    this.local_roots = roots;
                    this.epochs[Shelf::Local.slot()] += 1;
                    this.local_sync_timer = None;
                    this.local_sync_task = None;
                    let local = this.held_mut(Shelf::Local);
                    local.stale.clear();
                    local.retry_listing = false;
                    this.release_local_held_rows(cx);
                } else {
                    this.sync_local_holds(false, cx);
                }
                this.hidden_local_tracks.clear();
                match client {
                    Some(_) => this.load(Shelf::Local, cx),
                    None => {
                        this.held_mut(Shelf::Local)
                            .clear(Shape::Catalog(Catalog::Fixed));
                        cx.notify();
                    }
                }
            }
        })
        .detach();
        // An account still signing back in, or kept offline, which never signs in at all, starts
        // from what the last run kept of the stored account the moment the session says which
        // that is, whether at launch or after a switch. Deferred so a `SignedOut` emitted in the
        // same session update clears the outgoing provider before this adopts and primes the next.
        cx.observe(&session, |_, _, cx| {
            let library = cx.weak_entity();
            cx.defer(move |cx| {
                library
                    .update(cx, |this, cx| {
                        let session = this.session.read(cx);
                        let settling = matches!(
                            session.state(),
                            SessionState::Restoring | SessionState::Offline(_)
                        );
                        if settling {
                            this.streaming_provider = session.provider_slug();
                        }
                        let held = this.held(Shelf::Streaming);
                        let bare = held.primed_for.is_none()
                            && matches!(held.state, LibraryState::Empty | LibraryState::Loading);
                        let account = session.saved_account();
                        if settling
                            && bare
                            && account.is_some()
                            && account != this.asked[Shelf::Streaming.slot()]
                        {
                            this.prime(Shelf::Streaming, cx);
                        }
                    })
                    .ok();
            });
        })
        .detach();

        let streaming_provider = session.read(cx).provider_slug();
        let local_roots = session.read(cx).local_roots();
        let mut library = Self {
            shelves: [
                Held::empty(Shape::Saved),
                Held::empty(Shape::Catalog(Catalog::Fixed)),
            ],
            session,
            io,
            playlist_task: None,
            playlist_shelf: Shelf::Streaming,
            roster: [0; 2],
            relisting: None,
            pending_relist: None,
            pin_targets_task: None,
            pin_task: None,
            pin_targets: None,
            pending: HashMap::new(),
            pending_albums: HashMap::new(),
            pending_artists: HashMap::new(),
            held_back: HashMap::new(),
            pending_library: HashMap::new(),
            contents: HashMap::new(),
            hidden_local_tracks: HashSet::new(),
            reading: HashMap::new(),
            mosaics: HashMap::new(),
            snapshots: Snapshots::new(cache),
            priming: [None, None],
            primed: [true, true],
            asked: [None, None],
            epochs: [0, 0],
            streaming_provider,
            local_roots,
            local_scan: 0,
            sweeps: HashMap::new(),
            gathering: HashMap::new(),
            next_sweep: 0,
            raised: HashMap::new(),
            held_rows: HeldQueue::default(),
            quitting: None,
            quit: crate::QuitGate::default(),
            quit_commit: None,
            rows_timer: None,
            local_sync_timer: None,
            local_sync_task: None,
            local_reconcile_tasks: HashMap::new(),
            smart_editing: None,
            smart_opening: 0,
            reorders: HashMap::new(),
            reorder_timer: None,
            writing_order: None,
            settling: None,
        };
        library.held_mut(Shelf::Streaming).state = LibraryState::Loading;
        library.prime(Shelf::Streaming, cx);
        match library.session.read(cx).client_of(Shelf::Local).is_some() {
            true => library.load(Shelf::Local, cx),
            false => library.prime(Shelf::Local, cx),
        }
        library
    }

    /// Puts the last run's rows on a shelf while this run's are still on their way, so a launch
    /// shows a library before the provider has answered. Every part stays awaited, so the page
    /// still reads as loading, and each part's primed rows stay until the provider has sent all
    /// of that part.
    /// A shelf that has already heard from its provider is left alone.
    fn prime(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let provider = match shelf {
            Shelf::Streaming => session.provider_slug(),
            Shelf::Local => (!session.local_paths().is_empty()).then(|| session.local_slug()),
        };
        let Some(provider) = provider else {
            return;
        };
        // only the account the app is known to be using may start from its snapshot, and with
        // none known nothing is read, rather than rows another account kept
        let Some(owner) = self.saved_owner_of(shelf, cx) else {
            return;
        };
        self.asked[shelf.slot()] = Some(owner.clone());
        let epoch = self.epochs[shelf.slot()];

        let snapshots = self.snapshots.clone();
        let io = self.io.clone();
        self.primed[shelf.slot()] = false;
        self.priming[shelf.slot()] = Some(cx.spawn(async move |this, cx| {
            let remembered = io
                .spawn_blocking(move || snapshots.restore(provider, &owner))
                .await
                .ok()
                .flatten();
            this.update(cx, |this, cx| {
                this.primed[shelf.slot()] = true;
                cx.notify();
                let Some(remembered) = remembered else {
                    return;
                };
                // the session may have moved to another account, or signed in or out, while
                // the snapshot was read
                let current = this.saved_owner_of(shelf, cx);
                if this.epochs[shelf.slot()] != epoch
                    || current.as_deref() != Some(remembered.owner.as_str())
                {
                    log::debug!(
                        "library: the {} snapshot was read for an account no longer in use",
                        shelf.name()
                    );
                    return;
                }
                if !matches!(
                    this.held(shelf).state,
                    LibraryState::Empty | LibraryState::Loading
                ) {
                    return;
                }
                let Remembered {
                    owner,
                    shape,
                    totals,
                    parts,
                    mut tracks,
                    playlists,
                    albums,
                    artists,
                    mut starred_tracks,
                    starred_albums,
                    starred_artists,
                } = remembered;
                if shelf.local() {
                    filter_hidden_tracks(&mut tracks, &this.hidden_local_tracks);
                    filter_hidden_tracks(&mut starred_tracks, &this.hidden_local_tracks);
                }
                let held = this.held_mut(shelf);
                log::debug!(
                    "library: the {} shelf starts from a snapshot of {} songs, {} playlists, \
                     {} albums and {} artists",
                    shelf.name(),
                    tracks.len(),
                    playlists.len(),
                    albums.len(),
                    artists.len()
                );
                held.owner = Some(crate::kept_pages::scope_of(provider, &owner));
                held.primed_for = Some(owner);
                held.shape = shape;
                held.expected = totals;
                held.stale = parts.into_iter().collect();
                held.awaited = LibraryPart::ALL.to_vec();
                held.starred = Starred {
                    tracks: starred_tracks.into(),
                    albums: starred_albums.into(),
                    artists: starred_artists.into(),
                    dates: OnceCell::new(),
                };
                held.state = LibraryState::Ready(Ready {
                    tracks: tracks.into(),
                    playlists: playlists.into(),
                    albums: albums.into(),
                    artists: artists.into(),
                    problems: Vec::new(),
                });
                cx.notify();
            })
            .ok();
        }));
    }

    /// Remembers a list that has just arrived in full, for the next launch to show. A part that
    /// failed keeps whatever was remembered before it.
    fn keep(&self, shelf: Shelf, kind: Kind, part: LibraryPart, cx: &App) {
        if part == LibraryPart::Playlists && self.held_rows.provisional(shelf) {
            return;
        }
        let Some(provider) = self.provider_of(shelf, cx) else {
            return;
        };
        // rows nobody can be named the owner of are not worth a launch's trust
        let Some(owner) = self.owner_of(shelf, cx) else {
            return;
        };
        let held = self.held(shelf);
        let rows = match kind {
            Kind::Listed => {
                let LibraryState::Ready(ready) = &held.state else {
                    return;
                };
                if ready.problems.iter().any(|problem| problem.part == part) {
                    return;
                }
                Kept::listed(ready, part)
            }
            Kind::Starred => Kept::starred(&held.starred, part),
        };

        let snapshots = self.snapshots.clone();
        let filed = snapshots.filed(provider, owner);
        let shape = held.shape;
        let io = self.io.clone();
        drop(self.io.spawn_blocking(move || {
            let written = match rows {
                Kept::Tracks(rows) => {
                    snapshots.keep(&filed, kind, part, shape, &rows);
                    rows.len()
                }
                Kept::Playlists(rows) => {
                    snapshots.keep(&filed, kind, part, shape, &rows);
                    rows.len()
                }
                Kept::Albums(rows) => {
                    snapshots.keep(&filed, kind, part, shape, &rows);
                    rows.len()
                }
                Kept::Artists(rows) => {
                    snapshots.keep(&filed, kind, part, shape, &rows);
                    rows.len()
                }
            };
            // the snapshot's text of a long list is a burst as big as the list itself
            if written >= TRIM_ROWS {
                io.trim_heap_after_burst();
            }
        }));
    }

    /// Drops what a shelf remembered, so signing out of a provider takes its library with it.
    fn forget(&mut self, shelf: Shelf, cx: &App) {
        let provider = match shelf {
            Shelf::Streaming => self.streaming_provider.take(),
            Shelf::Local => self.provider_of(shelf, cx),
        };
        let Some(provider) = provider else {
            return;
        };
        self.priming[shelf.slot()] = None;
        self.primed[shelf.slot()] = true;
        self.asked[shelf.slot()] = None;
        let snapshots = self.snapshots.clone();
        // writes still queued were the account's that is going, so none of them lands after this
        snapshots.retire();
        snapshots.doom(provider);
        drop(self.io.spawn_blocking(move || snapshots.forget(provider)));
    }

    /// Whether `shelf`'s loaded rows belong to `scope` (`<provider>/<account>`). The local
    /// shelf belongs to this computer rather than to any account.
    pub(crate) fn owns(&self, shelf: Shelf, scope: Option<&str>) -> bool {
        self.held(shelf).owns(shelf, scope)
    }

    /// The account a shelf's snapshots belong to: the signed-in account's for the streaming
    /// shelf, and for the local shelf this computer's own files, which no account owns.
    fn owner_of(&self, shelf: Shelf, cx: &App) -> Option<String> {
        let session = self.session.read(cx);
        match shelf {
            Shelf::Streaming => session.account_id().map(str::to_owned),
            Shelf::Local => Some(session.local_slug().to_owned()),
        }
    }

    /// The account whose snapshots a shelf may start from: the signed-in account, or while a
    /// stored sign-in signs back in or carries on offline, that stored account, for the
    /// streaming shelf, and for the local shelf this computer's own files. `None` when the
    /// account cannot be told, so no snapshot is read.
    fn saved_owner_of(&self, shelf: Shelf, cx: &App) -> Option<String> {
        let session = self.session.read(cx);
        match shelf {
            Shelf::Streaming => session.saved_account(),
            Shelf::Local => Some(session.local_slug().to_owned()),
        }
    }

    /// The `<provider>/<account>` scope that owns `shelf`'s live rows, or `None` when no
    /// provider or account is signed in.
    fn scope_of(&self, shelf: Shelf, cx: &App) -> Option<String> {
        self.provider_of(shelf, cx)
            .zip(self.owner_of(shelf, cx))
            .map(|(provider, account)| crate::kept_pages::scope_of(provider, &account))
    }

    /// The provider whose name a shelf's snapshots are filed under.
    fn provider_of(&self, shelf: Shelf, cx: &App) -> Option<&'static str> {
        let session = self.session.read(cx);
        match shelf {
            Shelf::Streaming => session.provider_slug(),
            Shelf::Local => Some(session.local_slug()),
        }
    }

    pub fn pin_targets(&self) -> Option<&[music::PinTarget]> {
        self.pin_targets.as_deref()
    }

    pub fn pin_pending(&self) -> bool {
        self.pin_task.is_some()
    }

    /// Changes the provider's own pin for the item of `kind` and `id` and calls `done` with
    /// whether it stuck. A second
    /// change replaces the one in flight, so the last one wins and only its `done` runs. A pin
    /// the provider turns away for being past its limit or outside the library counts as stuck
    /// too, since Musicat keeps the pin itself and the sidebar has no limit of its own.
    pub fn set_pinned(
        &mut self,
        kind: PinTargetKind,
        id: ItemId,
        pinned: bool,
        done: impl FnOnce(bool, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) {
        if pinned
            && self
                .pin_targets
                .as_ref()
                .is_some_and(|items| holds_pin(items, kind, &id))
        {
            return;
        }
        let Some(pins) = self
            .session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn Pins>()
        else {
            return;
        };
        // Keep an older refresh from overwriting the result of this mutation.
        self.pin_targets_task = None;
        let io = self.io.clone();
        self.pin_task = Some(cx.spawn(async move |this, cx| {
            let result = join(io.spawn(async move {
                let result = pins.set_pinned(kind, id.as_str(), pinned).await?;
                if result != music::PinOutcome::Updated {
                    return Ok((result, None));
                }
                let items = pins.pin_targets().await?;
                anyhow::ensure!(
                    holds_pin(&items, kind, &id) == pinned,
                    "the provider did not confirm the updated library pin"
                );
                Ok((result, Some(items)))
            }))
            .await;
            this.update(cx, |this, cx| {
                this.pin_task = None;
                match result {
                    Ok((music::PinOutcome::Updated, items)) => {
                        this.pin_targets = items;
                        done(true, cx);
                    }
                    Ok((music::PinOutcome::Accepted, _)) => done(true, cx),
                    Ok((music::PinOutcome::LimitReached, _)) => {
                        log::debug!(
                            "library: the provider's pin limit is reached, pinning locally"
                        );
                        done(true, cx);
                    }
                    Ok((music::PinOutcome::Outside, _)) => {
                        log::debug!("library: the item is not in the library, pinning locally");
                        done(true, cx);
                    }
                    Err(error) => {
                        log::warn!("library: cannot update the library pin: {error:#}");
                        Toasts::show(Outcome::Failed, "toast-library-pin-failed", cx);
                        done(false, cx);
                    }
                }
                // the change stopped the pin reads, which pick up again from here
                this.sync_pin_targets(cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Reads pins from providers that keep them. Polling repeats every `PIN_POLL` while the provider
    /// needs it and still has pins.
    fn sync_pin_targets(&mut self, cx: &mut Context<Self>) {
        if self.pin_pending() {
            return;
        }
        self.pin_targets_task = None;
        let session = self.session.read(cx);
        let Some(pins) = session.features_of(Shelf::Streaming).get::<dyn Pins>() else {
            if self.pin_targets.take().is_some() {
                cx.notify();
            }
            return;
        };
        let Some(client) = session.client_of(Shelf::Streaming) else {
            return;
        };
        let live = client.connect().is_some();
        let io = self.io.clone();
        self.pin_targets_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let pins = pins.clone();
                let loaded = join(io.spawn(async move { pins.pin_targets().await })).await;
                if this
                    .update(cx, |this, cx| match loaded {
                        Ok(items) if this.pin_targets.as_ref() != Some(&items) => {
                            this.pin_targets = Some(items);
                            cx.notify();
                        }
                        Ok(_) => {}
                        Err(error) => {
                            log::warn!("library: cannot read the provider's pins: {error:#}");
                            crate::noted(&error, cx);
                        }
                    })
                    .is_err()
                    || live
                {
                    break;
                }
                cx.background_executor().timer(PIN_POLL).await;
            }
        }));
    }

    fn held(&self, shelf: Shelf) -> &Held {
        &self.shelves[shelf.slot()]
    }

    fn held_mut(&mut self, shelf: Shelf) -> &mut Held {
        &mut self.shelves[shelf.slot()]
    }

    /// The feature `T` of the provider holding `shelf`, when that provider offers it.
    fn feature<T: Feature + ?Sized>(&self, shelf: Shelf, cx: &App) -> Option<Arc<T>> {
        self.session.read(cx).features_of(shelf).get::<T>()
    }

    /// How `shelf`'s provider names a recording, for matching a song added back to a playlist.
    fn recordings(&self, shelf: Shelf, cx: &App) -> Recordings {
        Recordings(self.feature::<dyn SongIdentity>(shelf, cx))
    }

    pub fn state(&self, shelf: Shelf) -> &LibraryState {
        &self.held(shelf).state
    }

    /// Shared snapshot of `shelf`'s separate favorite tracks on a `Shape::Catalog` shelf, when
    /// any are loaded. Returns `None` on `Shape::Saved` shelves where `state(shelf)` already
    /// holds the favorites.
    pub(crate) fn starred_tracks(&self, shelf: Shelf) -> Option<Arc<Vec<Track>>> {
        self.held(shelf).starred_tracks()
    }

    /// Whether the songs or albums of `shelf` are still arriving page by page, as on a first
    /// sync. A reader that shares the rows meanwhile makes every page copy them whole.
    pub(crate) fn filling(&self, shelf: Shelf) -> bool {
        self.held(shelf).filling()
    }

    /// How `shelf` files its playlists into folders.
    pub fn outline(&self, shelf: Shelf) -> &Outline {
        &self.held(shelf).outline
    }

    /// Whether the folders of `shelf` or its playlists are still on their way, so a folder not
    /// found yet may still turn up.
    pub fn outlining(&self, shelf: Shelf, cx: &App) -> bool {
        self.held(shelf).outlining.is_some() || self.waiting(shelf, LibraryPart::Playlists, cx)
    }

    /// The picture a folder shows: the cover of the first playlist inside it that has one,
    /// however deep.
    pub fn folder_cover(&self, id: &ItemId) -> Option<String> {
        self.outline(Shelf::of(id))
            .playlists_in(id)
            .into_iter()
            .find_map(|playlist| self.playlist(playlist)?.cover.clone())
    }

    /// Reads how the provider holding `shelf` files its playlists into folders. A provider
    /// without folders is never asked, and a failed read keeps the outline already there.
    fn read_outline(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        let Some(folders) = self.feature::<dyn PlaylistFolders>(shelf, cx) else {
            return;
        };
        let task = self.io.load(
            async move { folders.playlist_outline().await },
            move |this, loaded, cx| {
                let held = this.held_mut(shelf);
                held.outlining = None;
                match loaded {
                    Ok(entries) => {
                        let mut outline = Outline::read(entries);
                        let shown = outline.settle(&held.still_unlisted());
                        held.unlisted.drain(..shown);
                        held.outline = outline;
                    }
                    Err(error) => {
                        log::warn!("library: cannot read the playlist folders: {error:#}")
                    }
                }
                cx.notify();
            },
            cx,
        );
        self.held_mut(shelf).outlining = Some(task);
    }

    /// Makes a folder called `name` inside `parent`, or at the top level of `shelf`, and moves
    /// `filing` into it once it is made. The outline takes the folder once the provider answers,
    /// since a provider's own listing can trail the change by minutes. A move that fails after
    /// the folder was made reads the folders again to show where things ended up.
    pub fn create_folder(
        &mut self,
        shelf: Shelf,
        name: String,
        parent: Option<ItemId>,
        filing: Option<Filed>,
        cx: &mut Context<Self>,
    ) {
        let toast = match filing {
            Some(_) => ("create folder", "toast-track-moved", Some(name.clone())),
            None => ("create folder", "toast-folder-created", None),
        };
        let (named, inside, filed) = (name.clone(), parent.clone(), filing.clone());
        self.write_folders(
            shelf,
            toast,
            move |edits| async move {
                let id = edits.create_folder(&name, parent.as_ref()).await?;
                if let Some(entry) = &filing {
                    edits.move_to_folder(entry, Some(&id)).await?;
                }
                Ok(id)
            },
            move |this, created, cx| match created {
                Ok(id) => {
                    let (name, parent) = (named, inside);
                    let folder = Some(id.clone());
                    this.confirm(shelf, OutlineChange::Add { id, name, parent });
                    if let Some(entry) = filed {
                        this.confirm(shelf, OutlineChange::Place { entry, folder });
                    }
                }
                Err(()) if filed.is_some() => this.read_outline(shelf, cx),
                Err(()) => {}
            },
            cx,
        );
    }

    pub fn rename_folder(&mut self, id: ItemId, name: String, cx: &mut Context<Self>) {
        let shelf = Shelf::of(&id);
        let (renamed, title) = (id.clone(), name.clone());
        self.write_folders(
            shelf,
            ("rename folder", "toast-folder-renamed", None),
            move |edits| async move { edits.rename_folder(&id, &name).await },
            move |this, result, _| {
                if result.is_ok() {
                    let (id, name) = (renamed, title);
                    this.confirm(shelf, OutlineChange::Rename { id, name });
                }
            },
            cx,
        );
    }

    /// Deletes the folder `id` after moving what it holds up into the folder around it, so no
    /// playlist goes with it. Each move that went through is kept as a change of its own, so a
    /// listing read later never puts a moved playlist back by an older move into the folder. What it holds is read again from the provider first and joined
    /// with what the outline knows, since either can miss a change made a moment ago. A failure
    /// part way reads the folders again to show where things ended up.
    pub fn delete_folder(&mut self, id: ItemId, cx: &mut Context<Self>) {
        let shelf = Shelf::of(&id);
        let Some(folder) = self.outline(shelf).folder(&id) else {
            return;
        };
        let parent = folder.parent.clone();
        let mut inside = folder.entries.clone();
        let listing = self.feature::<dyn PlaylistFolders>(shelf, cx);
        let unlisted = self.held_mut(shelf).still_unlisted();
        let deleted = id.clone();
        let above = parent.clone();
        let moved = Arc::new(Mutex::new(Vec::new()));
        let out = moved.clone();
        self.write_folders(
            shelf,
            ("delete folder", "toast-folder-deleted", None),
            move |edits| async move {
                if let Some(listing) = listing {
                    let mut fresh = Outline::read(listing.playlist_outline().await?);
                    fresh.settle(&unlisted);
                    let held = fresh.folder(&id).map(|folder| folder.entries.iter());
                    for entry in held.into_iter().flatten() {
                        if !inside.contains(entry) {
                            inside.push(entry.clone());
                        }
                    }
                }
                for entry in inside {
                    edits.move_to_folder(&entry, parent.as_ref()).await?;
                    out.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(entry);
                }
                edits.delete_folder(&id).await
            },
            move |this, result, cx| {
                let moved =
                    std::mem::take(&mut *moved.lock().unwrap_or_else(PoisonError::into_inner));
                for entry in moved {
                    let folder = above.clone();
                    this.confirm(shelf, OutlineChange::Place { entry, folder });
                }
                match result {
                    Ok(()) => {
                        this.confirm(shelf, OutlineChange::Dissolve(deleted.clone()));
                        cx.emit(LibraryEvent::FolderGone(deleted));
                    }
                    Err(()) => this.read_outline(shelf, cx),
                }
            },
            cx,
        );
    }

    /// Moves a playlist or folder to the end of `folder`, or to the top level. A move to where
    /// it already sits, or of a folder into itself, does nothing.
    pub fn move_to_folder(&mut self, entry: Filed, folder: Option<ItemId>, cx: &mut Context<Self>) {
        let shelf = Shelf::of(entry.id());
        let outline = self.outline(shelf);
        let inward = match (&entry, &folder) {
            (Filed::Folder(moved), Some(into)) => outline.holds(moved, into),
            _ => false,
        };
        if inward || outline.parent(&entry) == folder.as_ref() {
            return;
        }
        let toast = match folder.as_ref().and_then(|id| outline.folder(id)) {
            Some(into) => (
                "move to folder",
                "toast-track-moved",
                Some(into.name.clone()),
            ),
            None => ("move to folder", "toast-folder-left", None),
        };
        let (placed, into) = (entry.clone(), folder.clone());
        self.write_folders(
            shelf,
            toast,
            move |edits| async move { edits.move_to_folder(&entry, folder.as_ref()).await },
            move |this, result, _| {
                if result.is_ok() {
                    let (entry, folder) = (placed, into);
                    this.confirm(shelf, OutlineChange::Place { entry, folder });
                }
            },
            cx,
        );
    }

    /// Whether the shelf has rows to show, this run's or a snapshot's. The sidebar asks, so
    /// Your Library is there from the first frame a snapshot is read rather than from the
    /// moment the session finishes restoring.
    pub fn stocked(&self, shelf: Shelf) -> bool {
        self.held(shelf).ready().is_some()
    }

    /// What the shelf's pages list: favorites on a `Saved` shelf, everything on a `Catalog` one.
    pub fn shape(&self, shelf: Shelf) -> Shape {
        self.held(shelf).shape
    }

    /// The favorite songs of `shelf` in the provider's order, when the library holds all of them.
    /// Playing the favorites starts from these rather than reading every page from the provider
    /// again. `None` sends the read to the provider instead.
    pub(crate) fn whole_favorites(&self, shelf: Shelf) -> Option<Arc<Vec<Track>>> {
        self.held(shelf).whole_favorites()
    }

    /// When the listener favorited an item of `part`, on a catalog shelf whose rows carry the day
    /// each item joined the catalog instead. `None` for an item that is not a favorite and on a
    /// shelf whose rows are the favorites, since their `added_at` already holds that day.
    pub fn liked_at(&self, part: LibraryPart, id: &ItemId) -> Option<i64> {
        let held = self.held(Shelf::of(id));
        if !held.shape.is_catalog() {
            return None;
        }
        held.starred.dates().of(part)?.get(id).copied()
    }

    /// The day the favorite track `id` was made, as [`Library::liked_at`] gives it for an album
    /// or an artist.
    pub fn track_liked_at(&self, id: &TrackId) -> Option<i64> {
        let held = self.held(Shelf::of_track(id)?);
        if !held.shape.is_catalog() {
            return None;
        }
        held.starred.dates().tracks.get(id).copied()
    }

    /// When the listener favorited the track `id`, on whichever kind of shelf it is kept.
    /// `None` for a track that is no favorite and for one whose day the provider does not tell.
    pub fn track_saved_at(&self, id: &TrackId) -> Option<i64> {
        self.track_favorites(id)?.tracks.find(id)?.added_at
    }

    /// Whether a catalog shelf knows the day any favorite of `part` was made, so a Date liked
    /// column has something to show.
    pub fn dates_likes(&self, part: LibraryPart) -> bool {
        [Shelf::Streaming, Shelf::Local].into_iter().any(|shelf| {
            let held = self.held(shelf);
            held.shape.is_catalog() && held.starred.dates().any(part)
        })
    }

    /// How many rows a part will have once it has all arrived, when the provider said on the
    /// first page. Nothing while nothing is known and nothing once the part has arrived, since
    /// the rows kept are then the count and the provider's total may have counted unplayable ones.
    pub fn expected(&self, shelf: Shelf, part: LibraryPart) -> Option<usize> {
        self.held(shelf).expected.get(&part).copied()
    }

    pub fn part_failed(&self, shelf: Shelf, part: LibraryPart) -> bool {
        self.part_problem(shelf, part).is_some()
    }

    /// Why a part of a shelf is empty, when it failed rather than arrived empty.
    pub fn part_problem(&self, shelf: Shelf, part: LibraryPart) -> Option<&str> {
        self.held(shelf)
            .ready()?
            .problems
            .iter()
            .find(|problem| problem.part == part)
            .map(|problem| problem.reason.as_str())
    }

    pub fn add_local_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.add_local_folder(path, cx));
    }

    pub fn add_local_folders(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.add_local_folders(paths, cx));
    }

    pub fn remove_local_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.remove_local_folder(&path, cx));
    }

    /// Reads the local folders again, trusting as much of the last scan as `depth` allows.
    pub fn rescan_local(&mut self, depth: ScanDepth, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.rescan_local(depth, cx));
    }

    pub fn hide_local_tracks(&mut self, ids: &[TrackId], cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        {
            let held = self.held_mut(Shelf::Local);
            if let Some(ready) = held.ready_mut() {
                ready
                    .tracks
                    .retain(|track| !track.id.as_ref().is_some_and(|id| ids.contains(id)));
            }
            held.starred.dates.take();
            held.starred
                .tracks
                .retain(|track| !track.id.as_ref().is_some_and(|id| ids.contains(id)));
        }
        let deleted = ids.iter().cloned().collect();
        let changes = self.held_rows.prune_deleted(&deleted);
        self.update_hold_toasts(&changes, cx);
        if !changes.closed.is_empty() && self.held_rows.has_waiting() {
            self.write_held_rows(cx);
        }
        self.hidden_local_tracks.extend(deleted);
        cx.emit(LibraryEvent::TracksHidden(ids.to_vec()));
        cx.notify();
    }

    pub(crate) fn has_hidden_local_tracks(&self) -> bool {
        !self.hidden_local_tracks.is_empty()
    }

    pub fn local_track_hidden(&self, id: &TrackId) -> bool {
        self.hidden_local_tracks.contains(id)
    }

    /// Whether this run's provider listed a part of `shelf` in full: the shelf is ready, the part
    /// came whole, did not fail and no longer shows the last run's snapshot. Only then does a row
    /// missing from it mean the provider no longer has it.
    pub fn listed(&self, shelf: Shelf, part: LibraryPart) -> bool {
        let held = self.held(shelf);
        let LibraryState::Ready(ready) = &held.state else {
            return false;
        };
        !held.awaited.contains(&part)
            && !held.stale.contains(&part)
            && !ready.problems.iter().any(|problem| problem.part == part)
    }

    pub fn loading(&self, shelf: Shelf, part: LibraryPart) -> bool {
        let held = self.held(shelf);
        matches!(held.state, LibraryState::Loading) || held.awaited.contains(&part)
    }

    /// Whether a part of `shelf` still has rows on their way. While offline mode keeps the shelf
    /// to its downloads the provider sends nothing, so only the last run's snapshot is waited on.
    pub fn waiting(&self, shelf: Shelf, part: LibraryPart, cx: &App) -> bool {
        match Network::downloads_only(shelf, cx) {
            true => !self.primed[shelf.slot()],
            false => self.loading(shelf, part),
        }
    }

    /// Favorites credited to this artist, including collaborations, without cloning the library.
    pub fn favorites_by_artist<'a>(
        &'a self,
        artist_id: &'a ItemId,
    ) -> impl Iterator<Item = &'a Track> {
        self.favorites(artist_id)
            .into_iter()
            .flat_map(|favorites| favorites.tracks.iter())
            .filter(move |track| {
                track
                    .artist_refs
                    .iter()
                    .any(|artist| artist.id.as_ref() == Some(artist_id))
            })
    }

    pub fn saved(&self, track_id: &TrackId) -> bool {
        self.track_favorites(track_id)
            .is_some_and(|favorites| favorites.tracks.holds(track_id))
    }

    fn favorites(&self, id: &ItemId) -> Option<Favorites<'_>> {
        self.held(Shelf::of(id)).favorites()
    }

    fn track_favorites(&self, id: &TrackId) -> Option<Favorites<'_>> {
        self.held(Shelf::of_track(id)?).favorites()
    }

    /// Exclude removals during both the Undo window and the provider write. A matching
    /// favorite edit replaces the removal as soon as the song is restored.
    pub(crate) fn withheld_saved(&self) -> HashSet<TrackId> {
        self.held(Shelf::Streaming)
            .edits
            .iter()
            .filter(|(_, track)| track.is_none())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Whether a favorite change of the track is out with the provider. A removal its toast
    /// still holds back is not, so the heart can take it back.
    pub fn pending(&self, track_id: &TrackId) -> bool {
        self.pending.contains_key(track_id)
            && !self
                .held_back
                .contains_key(&(Family::SavedTracks, Subject::Track(track_id.clone())))
    }

    /// Flips the heart on a track. A removal is reported in a toast with an Undo, and the
    /// heart takes it back too while the toast is up.
    pub fn toggle(&mut self, track: Track, cx: &mut Context<Self>) {
        self.toggle_saved(track, true, None, cx);
    }

    /// Sets one track's favorite state and reports whether the provider accepted the change.
    pub fn save_track(
        &mut self,
        track: Track,
        saved: bool,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<bool> {
        let (completion, result) = oneshot::channel();
        let Some(id) = track.id.as_ref() else {
            finish_save(Some(completion), false);
            return result;
        };
        if self.pending(id) {
            finish_save(Some(completion), false);
            return result;
        }
        if self.saved(id) == saved {
            finish_save(Some(completion), true);
            return result;
        }
        self.toggle_saved(track, false, Some(completion), cx);
        result
    }

    /// Favorites every track not yet a favorite, or takes every favorite out. Taking them out
    /// is reported in one toast with an Undo.
    pub fn save_tracks(&mut self, tracks: Vec<Track>, saved: bool, cx: &mut Context<Self>) {
        // read everything first, so the row index is built once
        let mut seen: HashSet<TrackId> = HashSet::new();
        let mut taken_back: HashSet<Subject> = HashSet::new();
        let mut changes: [Vec<(Track, Option<Track>)>; 2] = [Vec::new(), Vec::new()];
        for mut track in tracks {
            let Some(id) = track.id.clone() else {
                continue;
            };
            let Some(shelf) = Shelf::of_track(&id) else {
                continue;
            };
            // favoriting a track whose removal its toast still holds back takes the removal back
            let key = Subject::Track(id.clone());
            if saved && self.release(Family::SavedTracks, &key, false) {
                taken_back.insert(key);
                continue;
            }
            if self.saved(&id) == saved || self.pending(&id) || !seen.insert(id.clone()) {
                continue;
            }
            if saved {
                track.stamp_added();
            }
            let previous = self
                .track_favorites(&id)
                .and_then(|held| held.tracks.find(&id).cloned());
            changes[shelf.slot()].push((track, previous));
        }
        if !taken_back.is_empty() {
            self.withdraw(Family::SavedTracks, &taken_back, cx);
        }

        for shelf in [Shelf::Streaming, Shelf::Local] {
            let changes = std::mem::take(&mut changes[shelf.slot()]);
            // a shelf whose provider keeps no song favorites changes nothing, the other still does
            if changes.is_empty()
                || !self.session.read(cx).saves(shelf, MediaKind::Track)
                || self.refuse_guest(shelf, cx)
            {
                continue;
            }
            let Some(client) = self.session.read(cx).client_of(shelf) else {
                continue;
            };
            for (track, previous) in &changes {
                let wait = previous.as_ref().and_then(|previous| {
                    let (go, wait) = oneshot::channel();
                    let id = track.id.clone()?;
                    self.held_back
                        .insert((Family::SavedTracks, Subject::Track(id)), go);
                    let sweep = self.gather(Family::SavedTracks, cx);
                    self.answer(sweep, Some(Gone::SavedTrack(previous.clone())), cx);
                    Some(wait)
                });
                self.send_saved(
                    track.clone(),
                    previous.clone(),
                    wait,
                    None,
                    client.clone(),
                    cx,
                );
            }
            self.set_saved_all(shelf, &changes);
        }
        cx.notify();
    }

    /// Whether the album `id` is in the shelf's own library, apart from its favorites. Only a
    /// `Catalog::Editable` provider draws the distinction, and there the pages list the library,
    /// so this is what they list.
    pub fn in_library(&self, id: &ItemId) -> bool {
        self.held(Shelf::of(id))
            .ready()
            .is_some_and(|ready| ready.albums.holds(id))
    }

    /// Whether the album `id` is on its way into or out of the provider's own library.
    pub fn pending_library(&self, id: &ItemId) -> bool {
        self.pending_library
            .contains_key(&Subject::Item(id.clone()))
    }

    /// Whether the track `id` is in the shelf's own library.
    pub fn track_in_library(&self, id: &TrackId) -> bool {
        Shelf::of_track(id).is_some_and(|shelf| {
            self.held(shelf)
                .ready()
                .is_some_and(|ready| ready.tracks.holds(id))
        })
    }

    /// Whether a request to put the track `id` into the library or take it out is under way.
    pub fn pending_track_library(&self, id: &TrackId) -> bool {
        self.pending_library
            .contains_key(&Subject::Track(id.clone()))
    }

    pub fn set_track_in_library(
        &mut self,
        mut track: Track,
        present: bool,
        cx: &mut Context<Self>,
    ) {
        let gone = Gone::LibraryTrack(track.clone());
        let arrival = track
            .id
            .as_ref()
            .and_then(|id| self.held(Shelf::of_track(id)?).arrival)
            .unwrap_or(Arrival::NewestFirst);
        track.stamp_added();
        self.set_in_library(MediaKind::Track, present, gone, cx, move |this, shelf| {
            if let Some(ready) = this.held_mut(shelf).ready_mut() {
                ready.tracks.retain(|known| known.id != track.id);
                if present {
                    arrival.admit(&mut ready.tracks, track);
                    return;
                }
            }
            if !present {
                this.set_saved(track, false);
            }
        });
    }

    pub fn set_album_in_library(
        &mut self,
        mut album: Album,
        present: bool,
        cx: &mut Context<Self>,
    ) {
        let gone = Gone::LibraryAlbum(album.clone());
        album.stamp_added();
        self.set_in_library(MediaKind::Album, present, gone, cx, move |this, shelf| {
            if let Some(ready) = this.held_mut(shelf).ready_mut() {
                ready.albums.retain(|known| known.id != album.id);
                if present {
                    ready.albums.insert(0, album);
                    return;
                }
            }
            if !present {
                this.set_album_saved(album, false);
            }
        });
    }

    /// Asks the provider to put one item into its library or take it out, and applies
    /// `place` once it agrees, so the shelf's pages follow without a reload. A favorite on a
    /// `Catalog::Editable` provider is a mark on the library item, so `place` also drops the
    /// favorite of an item that left. A second ask about the same item while the first is out
    /// is dropped. A removal is reported with an Undo that puts `gone` back, and removals in the
    /// same turn share one toast.
    fn set_in_library(
        &mut self,
        kind: MediaKind,
        present: bool,
        gone: Gone,
        cx: &mut Context<Self>,
        place: impl FnOnce(&mut Self, Shelf) + 'static,
    ) {
        let Some(id) = gone.id() else {
            return;
        };
        let name = gone.title().to_owned();
        if self.pending_library.contains_key(&id) {
            return;
        }
        let Some(shelf) = id.shelf() else {
            return;
        };
        if self.refuse_guest(shelf, cx) {
            return;
        }
        let Some(editable) = self.feature::<dyn EditableLibrary>(shelf, cx) else {
            return;
        };
        let sweep = (!present).then(|| self.gather(gone.family(), cx));
        let asked = id.to_string();
        let answered = id.clone();
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            let result =
                join(io.spawn(async move { editable.set_in_library(kind, &asked, present).await }))
                    .await;
            this.update(cx, |this, cx| {
                this.pending_library.remove(&answered);
                match result {
                    Ok(()) => {
                        place(this, shelf);
                        match sweep {
                            Some(sweep) => this.answer(sweep, Some(gone), cx),
                            None => Toasts::show(Outcome::Done, "toast-library-added", cx),
                        }
                    }
                    Err(error) => {
                        if let Some(sweep) = sweep {
                            this.answer(sweep, None, cx);
                        }
                        log::warn!("library: cannot change the library: {error:#}");
                        let failed = match present {
                            true => "toast-library-add-failed",
                            false => "toast-library-remove-failed",
                        };
                        Toasts::linked(Outcome::Failed, failed, name, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.pending_library.insert(id, task);
    }

    pub fn saved_album(&self, album_id: &ItemId) -> bool {
        self.favorites(album_id)
            .is_some_and(|favorites| favorites.albums.holds(album_id))
    }

    pub fn pending_album(&self, album_id: &ItemId) -> bool {
        self.pending_albums.contains_key(album_id)
            && !self
                .held_back
                .contains_key(&(Family::SavedAlbums, Subject::Item(album_id.clone())))
    }

    /// Favorites an album or takes it out of the favorites. A removal is reported with an Undo,
    /// and removals in the same turn share one toast.
    pub fn toggle_album(&mut self, album: Album, cx: &mut Context<Self>) {
        self.toggle_saved(album, true, None, cx);
    }

    /// Flips the heart on an album. Nothing is announced, since the heart is the way back.
    pub fn heart_album(&mut self, album: Album, cx: &mut Context<Self>) {
        self.toggle_saved(album, false, None, cx);
    }

    fn set_album_saved(&mut self, album: Album, saved: bool) {
        let Some(favorites) = self.held_mut(Shelf::of(&album.id)).favorites_mut() else {
            return;
        };
        let albums = favorites.albums;
        match saved {
            true if !albums.iter().any(|known| known.id == album.id) => albums.push(album),
            false => albums.retain(|known| known.id != album.id),
            _ => {}
        }
    }

    pub fn saved_artist(&self, artist_id: &ItemId) -> bool {
        self.favorites(artist_id)
            .is_some_and(|favorites| favorites.artists.holds(artist_id))
    }

    pub fn pending_artist(&self, artist_id: &ItemId) -> bool {
        self.pending_artists.contains_key(artist_id)
            && !self
                .held_back
                .contains_key(&(Family::SavedArtists, Subject::Item(artist_id.clone())))
    }

    /// A listed artist, from the shelf's pages or its favorites.
    pub fn artist(&self, id: &ItemId) -> Option<&SavedArtist> {
        let held = self.held(Shelf::of(id));
        held.ready()
            .and_then(|ready| ready.artists.find(id))
            .or_else(|| held.starred.artists.find(id))
    }

    /// Follows an artist or unfollows them. An unfollow is reported with an Undo, and
    /// unfollows in the same turn share one toast.
    pub fn toggle_artist(&mut self, artist: SavedArtist, cx: &mut Context<Self>) {
        self.toggle_saved(artist, true, None, cx);
    }

    /// Flips the heart on an artist. Nothing is announced, since the heart is the way back.
    pub fn heart_artist(&mut self, artist: SavedArtist, cx: &mut Context<Self>) {
        self.toggle_saved(artist, false, None, cx);
    }

    fn set_artist_saved(&mut self, artist: SavedArtist, saved: bool) {
        let Some(favorites) = self.held_mut(Shelf::of(&artist.id)).favorites_mut() else {
            return;
        };
        let artists = favorites.artists;
        match saved {
            true if !artists.iter().any(|known| known.id == artist.id) => artists.push(artist),
            false => artists.retain(|known| known.id != artist.id),
            _ => {}
        }
    }

    /// Makes a playlist called `name` from the queue's `tracks`, in their order, and says how
    /// much of it the provider took. The songs go in one by one, so one the provider turns down
    /// leaves the rest in, and the toast counts what the playlist holds afterwards rather than
    /// what was sent. A provider whose playlists hold a song once gets each song at its first
    /// place, and the toast says so. An outside song goes in where the provider keeps outside
    /// songs, and otherwise counts as one that did not go in, so the toast never hides it.
    pub fn save_queue(&mut self, name: String, tracks: Vec<Track>, cx: &mut Context<Self>) {
        let shelf = Shelf::Streaming;
        let outside = self.feature::<dyn OutsideInPlaylists>(shelf, cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "save the queue as a playlist",
                done: None,
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf,
            },
            move |client| async move {
                let plan = QueuePlan::of(
                    tracks,
                    |service| outside.as_ref().is_some_and(|it| it.takes(service)),
                    client.playlist_repeats(),
                );
                if plan.unsupported > 0 {
                    log::info!(
                        "library: {} outside songs of the queue cannot go in this account's playlists",
                        plan.unsupported
                    );
                }
                let id = client.create_playlist(&name).await?;
                // a repeat counts as saved once only when its first place went in
                let mut folded = 0;
                for (track, later) in &plan.songs {
                    let added =
                        put_songs(&client, outside.as_ref(), &id, std::slice::from_ref(track))
                            .await;
                    match added {
                        Ok(added) if !added.is_empty() => folded += later,
                        Ok(_) => {},
                        Err(error) => {
                            log::warn!("library: a song of the queue did not go in: {error:#}")
                        }
                    }
                }
                let (playlist, held) = match client.playlist(&id).await {
                    Ok(detail) if detail.continuation.is_none() => {
                        let held = detail.tracks.len();
                        (detail.playlist, Some(held))
                    }
                    Ok(detail) => {
                        let listed = client.playlist_tracks(&id).await;
                        (detail.playlist, listed.ok().map(|listed| listed.len()))
                    }
                    Err(error) => {
                        log::warn!(
                            "library: the playlist made from the queue is unreadable: {error:#}"
                        );
                        let playlist = Playlist {
                            id: shelf.id(id),
                            name,
                            owned: true,
                            ..Default::default()
                        };
                        (playlist, None)
                    }
                };
                Ok(SavedQueue {
                    playlist,
                    // what the account cannot hold counts too, so the toast never says it all went in
                    sent: plan.songs.len() + plan.unsupported,
                    held,
                    folded,
                })
            },
            move |this, saved, cx| {
                Toasts::post(saved.toast(), cx);
                this.insert_playlist(saved.playlist, cx);
                this.read_playlists(shelf, cx);
            },
            cx,
        );
    }

    /// Creates a playlist called `name` and fills it with `addition`, which may be empty. A
    /// playlist made before an add failed still shows, with a lasting warning that not every song
    /// went in, so trying again does not make a second one of the same name.
    pub fn create_playlist(
        &mut self,
        name: String,
        addition: Addition,
        shelf: Shelf,
        cx: &mut Context<Self>,
    ) {
        let outside = self.feature::<dyn OutsideInPlaylists>(shelf, cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "create playlist",
                done: None,
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf,
            },
            move |client| async move {
                let artist = matches!(addition, Addition::Artist(_));
                let songs = addition.resolve(&client).await?;
                if artist && songs.is_empty() {
                    return Ok(None);
                }
                if let Some(provider) = &outside {
                    provider.validate_new_playlist(&songs)?;
                }
                let id = client.create_playlist(&name).await?;
                let (tracks, short) = match put_songs(&client, outside.as_ref(), &id, &songs).await
                {
                    Ok(inserted) => (inserted, false),
                    Err(error) => {
                        log::warn!("library: a new playlist did not take every song: {error:#}");
                        (song_ids(&songs), true)
                    }
                };
                let (playlist, contents) = match client.playlist(&id).await {
                    Ok(detail) => {
                        let contents = if tracks.is_empty() {
                            Some(HashSet::new())
                        } else if detail.continuation.is_none()
                            && (short || detail.tracks.len() >= tracks.len())
                        {
                            Some(
                                detail
                                    .tracks
                                    .into_iter()
                                    .filter_map(|track| track.id)
                                    .collect(),
                            )
                        } else {
                            client.playlist_tracks(&id).await.ok().and_then(|listed| {
                                (listed.len() >= tracks.len()).then(|| {
                                    listed.into_iter().filter_map(|track| track.id).collect()
                                })
                            })
                        };
                        (detail.playlist, contents)
                    }
                    Err(error) => {
                        log::warn!("library: a new playlist is not readable yet: {error:#}");
                        let playlist = Playlist {
                            id: shelf.id(id),
                            name,
                            owned: true,
                            track_count: match short {
                                true => 0,
                                false => tracks.len() as u32,
                            },
                            ..Default::default()
                        };
                        let contents = (tracks.is_empty() && !short).then(HashSet::new);
                        (playlist, contents)
                    }
                };
                Ok(Some((playlist, contents, short)))
            },
            move |this, result, cx| {
                let Some((playlist, contents, short)) = result else {
                    return Toasts::show(Outcome::Info, "toast-playlist-no-uploads", cx);
                };
                match short {
                    true => {
                        let toast = Toast::new(Outcome::Warning, "toast-playlist-created-partly")
                            .name(playlist.name.clone());
                        Toasts::post(toast, cx);
                    }
                    false => Toasts::show(Outcome::Done, "toast-playlist-created", cx),
                }
                let unread = contents.is_none();
                if let Some(tracks) = contents {
                    this.contents
                        .insert(playlist.id.clone(), Membership::new(tracks, None));
                }
                this.insert_playlist(playlist, cx);
                if unread {
                    this.read_playlists(shelf, cx);
                }
            },
            cx,
        );
    }

    /// Opens a playlist in the rules editor: the provider's smart view lands in
    /// `smart_editing` and `LibraryEvent::SmartPlaylistReady` tells the editor. Ordinary
    /// playlists answer with `None` rules, which adding rules turns smart.
    pub fn open_smart_playlist(&mut self, id: ItemId, shelf: Shelf, cx: &mut Context<Self>) {
        self.smart_opening += 1;
        let opening = self.smart_opening;
        let epoch = self.epochs[shelf.slot()];
        self.smart_editing = None;
        if self.refuse_guest(shelf, cx) {
            return;
        }
        if self.session.read(cx).client_of(shelf).is_none() {
            Toasts::show(Outcome::Failed, "toast-playlist-signed-out", cx);
            return;
        }
        let smart = self.feature::<dyn SmartPlaylists>(shelf, cx);
        let io = self.io.clone();
        let asked = id.clone();
        cx.spawn(async move |this, cx| {
            let result = join(io.spawn(async move {
                smart
                    .context("this provider has no smart playlists")?
                    .smart_playlist(asked.as_str())
                    .await
            }))
            .await;
            this.update(cx, |this, cx| {
                // A newer open answers instead, and an answer from before an account
                // change belongs to the account that asked, not this one.
                if this.smart_opening != opening || this.epochs[shelf.slot()] != epoch {
                    return;
                }
                this.smart_editing = Some(SmartEditing {
                    id: id.clone(),
                    outcome: result.map_err(|error| format!("{error:#}")),
                    epoch,
                });
                cx.emit(LibraryEvent::SmartPlaylistReady(id));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Closes the rules editor: any read still out for it is too old to land.
    pub fn close_smart_playlist(&mut self, cx: &mut Context<Self>) {
        self.smart_opening += 1;
        self.smart_editing = None;
        cx.notify();
    }

    /// Makes a smart playlist from a name and its rules. The provider answers with the new
    /// playlist, which joins the shelf like any other.
    pub fn create_smart_playlist<F>(
        &mut self,
        name: String,
        rules: music::SmartRules,
        shelf: Shelf,
        on_done: F,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    {
        let smart = self.feature::<dyn SmartPlaylists>(shelf, cx);
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "create smart playlist",
                done: Some("toast-playlist-created"),
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf,
            },
            move |_| async move {
                let smart = smart.context("this provider has no smart playlists")?;
                let id = smart.create_smart_playlist(&name, &rules).await?;
                let fetched = smart.smart_playlist(&id).await;
                Ok(fetched.unwrap_or_else(|error| {
                    log::warn!("library: a new smart playlist is not readable yet: {error:#}");
                    music::SmartPlaylist {
                        id,
                        name,
                        owned: true,
                        rules: Some(rules),
                        ..Default::default()
                    }
                }))
            },
            move |this, result, cx| match result {
                Ok(created) => {
                    this.insert_playlist(
                        Playlist {
                            id: shelf.id(created.id),
                            name: created.name,
                            owner: created.owner,
                            owned: created.owned,
                            public: created.public,
                            track_count: created.track_count,
                            read_only: true,
                            ..Default::default()
                        },
                        cx,
                    );
                    on_done(this, true, cx);
                }
                Err(()) => on_done(this, false, cx),
            },
            cx,
        );
    }

    /// Saves the fields a rules editor changed. Only the `Some` fields leave the app, so a
    /// name the editor did not touch stays as it is. The playlist's cached pages go stale:
    /// new rules make a different track list.
    pub fn save_smart_playlist<F>(
        &mut self,
        id: ItemId,
        update: music::SmartPlaylistUpdate,
        on_done: F,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    {
        // An editor whose rules were read under another account must not write them here:
        // the same playlist id on a new account is a different playlist's rules.
        let epoch = self.epochs[Shelf::of(&id).slot()];
        let fresh = self
            .smart_editing
            .as_ref()
            .is_some_and(|editing| editing.id == id && editing.epoch == epoch);
        if !fresh {
            log::warn!("library: refusing a smart playlist save from a stale editor");
            Toasts::show(Outcome::Failed, "toast-playlist-failed", cx);
            on_done(self, false, cx);
            return;
        }
        let changed = id.clone();
        let smart = self.feature::<dyn SmartPlaylists>(Shelf::of(&id), cx);
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "edit smart playlist",
                done: Some("toast-playlist-updated"),
                name: None,
                target: None,
                invalidated: vec![id.clone()],
                shelf: Shelf::of(&id),
            },
            move |_| async move {
                smart
                    .context("this provider has no smart playlists")?
                    .update_smart_playlist(id.as_str(), update)
                    .await
            },
            move |this, result, cx| match result {
                Ok(saved) => {
                    let name = saved.name.clone();
                    let public = saved.public;
                    let track_count = saved.track_count;
                    let read_only = saved.rules.is_some();
                    this.amend_playlist(
                        &changed,
                        |playlist| {
                            playlist.name = name;
                            playlist.public = public;
                            playlist.track_count = track_count;
                            playlist.read_only = read_only;
                        },
                        cx,
                    );
                    if let Some(editing) = &mut this.smart_editing
                        && editing.id == changed
                    {
                        editing.outcome = Ok(saved);
                    }
                    cx.emit(LibraryEvent::PlaylistChanged(changed.clone()));
                    cx.emit(LibraryEvent::SmartPlaylistReady(changed));
                    on_done(this, true, cx);
                }
                Err(()) => on_done(this, false, cx),
            },
            cx,
        );
    }

    /// Reads the M3U playlist at `path`, or gathers the folder at `path`, into a new local
    /// playlist named after what was picked. The toast says how many songs were left out for not
    /// being in the library, and nothing is made when none of them is.
    ///
    /// A folder the library does not scan holds no songs it knows, so it is refused by name
    /// rather than reported empty, and the toast offers to add it as a music folder.
    pub fn import_playlist(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if path.is_dir() && !self.session.read(cx).scans(&path) {
            let session = self.session.clone();
            let folder = path.clone();
            Toasts::post(
                Toast::new(Outcome::Failed, "toast-playlist-folder-unscanned")
                    .name(folder_name(&path))
                    .action("settings-add-folder", move |cx| {
                        session.update(cx, |session, cx| {
                            session.add_local_folder(folder.clone(), cx)
                        });
                    }),
                cx,
            );
            return;
        }
        let files = self.feature::<dyn PlaylistFiles>(Shelf::Local, cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "import playlist",
                done: None,
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf: Shelf::Local,
            },
            move |_| async move {
                files
                    .context("this provider cannot import playlist files")?
                    .import_playlist(&path)
                    .await
            },
            |this, imported, cx| {
                let ImportedPlaylist {
                    playlist,
                    name,
                    skipped,
                } = imported;
                let Some(playlist) = playlist else {
                    Toasts::about(Outcome::Failed, "toast-playlist-import-empty", name, cx);
                    return;
                };
                let target = Some(Target::Playlist(SharedString::from(playlist.id.text())));
                let key = match skipped {
                    0 => "toast-playlist-imported",
                    _ => "toast-playlist-imported-partly",
                };
                this.insert_playlist(playlist, cx);
                Toasts::post(
                    Toast::new(Outcome::Done, key)
                        .name(name)
                        .count(skipped)
                        .target(target),
                    cx,
                );
            },
            cx,
        );
    }

    /// Writes a local playlist to `path` as M3U8.
    pub fn export_playlist(&mut self, id: ItemId, path: PathBuf, cx: &mut Context<Self>) {
        let files = self.feature::<dyn PlaylistFiles>(Shelf::of(&id), cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "export playlist",
                done: Some("toast-playlist-exported"),
                name: None,
                target: None,
                invalidated: Vec::new(),
                shelf: Shelf::of(&id),
            },
            move |_| async move {
                files
                    .context("this provider cannot export playlist files")?
                    .export_playlist(id.as_str(), &path)
                    .await
            },
            |_, (), _| {},
            cx,
        );
    }

    pub fn rename_playlist(&mut self, id: ItemId, name: String, cx: &mut Context<Self>) {
        if self
            .feature::<dyn PlaylistManagement>(Shelf::of(&id), cx)
            .is_some_and(|management| management.manages(id.as_str()))
        {
            let revision = self
                .playlist(&id)
                .and_then(|playlist| playlist.revision.clone());
            self.edit_playlist_details(
                id,
                revision,
                PlaylistPatch {
                    name: Some(name),
                    description: None,
                },
                cx,
            );
            return;
        }
        let renamed = (id.clone(), name.clone());
        self.mutate_playlist(
            PlaylistMutation {
                action: "rename playlist",
                done: Some("toast-playlist-renamed"),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |client| async move { client.rename_playlist(id.as_str(), &name).await },
            move |this, _, cx| {
                let (id, name) = renamed;
                this.amend_playlist(&id, |playlist| playlist.name = name, cx);
            },
            cx,
        );
    }

    /// Saves a playlist's name and/or description through [`PlaylistManagement`] against
    /// `base_revision`, the revision the listener saw when opening the editor.
    pub fn edit_playlist_details(
        &mut self,
        id: ItemId,
        base_revision: Option<Vec<u8>>,
        patch: PlaylistPatch,
        cx: &mut Context<Self>,
    ) {
        self.edit_managed_playlist(id, base_revision, patch, CoverEdit::Keep, cx);
    }

    /// Saves a managed playlist's metadata, cover, or both in a single mutation against
    /// `base_revision`. Combined edits read any replacement image within [`MAX_COVER_BYTES`]
    /// off the UI thread first, send metadata updates against `base_revision`, and then apply the
    /// cover change against the updated revision returned by the metadata write.
    pub fn edit_managed_playlist(
        &mut self,
        id: ItemId,
        base_revision: Option<Vec<u8>>,
        patch: PlaylistPatch,
        cover: CoverEdit,
        cx: &mut Context<Self>,
    ) {
        if patch.is_empty() && cover == CoverEdit::Keep {
            return;
        }
        let done = managed_edit_done_toast(&patch, &cover);
        let cover_changed = cover != CoverEdit::Keep;
        let replacing = matches!(cover, CoverEdit::Replace(_));
        let changed = id.clone();
        let shelf = Shelf::of(&id);
        let management = self
            .feature::<dyn PlaylistManagement>(shelf, cx)
            .filter(|management| management.manages(id.as_str()));
        let covers = management
            .as_ref()
            .and_then(|_| self.feature::<dyn ManagedPlaylistCovers>(shelf, cx));
        let edit = ManagedEdit {
            playlist_id: id.as_str().to_owned(),
            base_revision,
            patch,
            cover,
            management,
            covers,
            max_cover_bytes: MAX_COVER_BYTES,
        };
        let upload_attempted = Arc::new(AtomicBool::new(false));
        let attempted = upload_attempted.clone();
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "update playlist",
                done: None,
                name: None,
                target: None,
                shelf,
                invalidated: vec![id],
            },
            move |_| async move { edit.run(&attempted).await },
            move |this, result, cx| {
                let Ok(outcome) = result else {
                    let attempted = upload_attempted.load(Ordering::Acquire);
                    if replacing && attempted {
                        this.amend_playlist_quietly(&changed, |playlist| {
                            downgrade_provider_cover_if_attempted(
                                &mut playlist.cover_origin,
                                replacing,
                                attempted,
                            );
                        });
                    }
                    return;
                };
                match outcome {
                    ManagedPlaylistOutcome::Saved(detail) => {
                        if cover_changed {
                            this.mosaics.remove(&detail.playlist.id);
                        }
                        this.sync_playlist_with_cover(&detail.playlist, cover_changed, detail.continuation.is_none().then_some(detail.tracks.as_slice()), cx);
                        if cover_changed && detail.playlist.cover.is_none() {
                            this.restore_playlist_mosaic(&detail, cx);
                        }
                        cx.emit(LibraryEvent::PlaylistUpdated(Arc::new(detail)));
                        Toasts::show(Outcome::Done, done, cx);
                    }
                    ManagedPlaylistOutcome::MetadataOnly {
                        saved,
                        removing_cover,
                        error,
                    } => {
                        log::warn!(
                            "library: saved playlist details, but cannot change playlist cover: {error:#}"
                        );
                        if music::Gone::of(&error) {
                            Toasts::show(Outcome::Failed, "toast-playlist-gone", cx);
                            this.forget_playlist(&saved.playlist.id, cx);
                            return;
                        }
                        this.sync_playlist(&saved.playlist, cx);
                        let attempted = upload_attempted.load(Ordering::Acquire);
                        if !removing_cover && attempted {
                            this.amend_playlist_quietly(&saved.playlist.id, |playlist| {
                                downgrade_provider_cover_if_attempted(
                                    &mut playlist.cover_origin,
                                    !removing_cover,
                                    attempted,
                                );
                            });
                        }
                        Toasts::post(partial_cover_toast(removing_cover, &error), cx);
                        let id = saved.playlist.id;
                        if shelf == Shelf::Streaming {
                            this.relist(HashMap::from([(id.clone(), None)]), cx);
                        }
                        cx.emit(LibraryEvent::PlaylistChanged(id));
                    }
                }
            },
            cx,
        );
    }

    pub fn set_playlist_public(&mut self, id: ItemId, public: bool, cx: &mut Context<Self>) {
        let changed = id.clone();
        let visibility = self.feature::<dyn PlaylistVisibility>(Shelf::of(&id), cx);
        self.mutate_playlist(
            PlaylistMutation {
                action: "change playlist visibility",
                done: Some("toast-playlist-visibility"),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |_| async move {
                visibility
                    .context("this provider cannot change a playlist's visibility")?
                    .set_playlist_public(id.as_str(), public)
                    .await
            },
            move |this, _, cx| {
                this.amend_playlist(&changed, |playlist| playlist.public = public, cx);
            },
            cx,
        );
    }

    /// Saves what the edit dialog changed about a playlist: a new name, a new cover or both, in
    /// one write. The playlist then shows the cover the provider reports, or the picked file
    /// while the provider still reports the old one.
    pub fn edit_playlist(
        &mut self,
        id: ItemId,
        name: Option<String>,
        cover: CoverEdit,
        cx: &mut Context<Self>,
    ) {
        let picture = match cover {
            CoverEdit::Keep => {
                if let Some(name) = name {
                    self.rename_playlist(id, name, cx);
                }
                return;
            }
            CoverEdit::Replace(path) => Some(path),
            CoverEdit::Remove => None,
        };
        let before = self
            .playlist(&id)
            .and_then(|playlist| playlist.cover.clone());
        let changed = id.clone();
        let renamed = name.clone();
        let replacing = picture.is_some();
        let shown = before.clone();
        let done = match (name.is_some(), picture.is_some()) {
            (true, _) => "toast-playlist-updated",
            (false, true) => "toast-playlist-cover-changed",
            (false, false) => "toast-playlist-cover-removed",
        };
        let covers = self.feature::<dyn PlaylistCovers>(Shelf::of(&id), cx);
        let upload_attempted = Arc::new(AtomicBool::new(false));
        let attempted = upload_attempted.clone();
        self.mutate_playlist_result(
            PlaylistMutation {
                action: "edit playlist",
                done: Some(done),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |_| async move {
                run_playlist_cover_edit(
                    covers,
                    id.as_str(),
                    name.as_deref(),
                    picture.as_deref(),
                    before.as_deref(),
                    &attempted,
                )
                .await
            },
            move |this, result, cx| {
                let Ok((cover, refresh)) = result else {
                    // A replace can fail after the picture landed, as when Deezer attaches it
                    // and then refuses the rename, so the cover is no longer known to be the
                    // provider's own.
                    let attempted = upload_attempted.load(Ordering::Acquire);
                    if replacing && attempted {
                        this.amend_playlist_quietly(&changed, |playlist| {
                            downgrade_provider_cover_if_attempted(
                                &mut playlist.cover_origin,
                                replacing,
                                attempted,
                            );
                        });
                    }
                    return;
                };
                let bare = cover.is_none();
                this.amend_playlist(
                    &changed,
                    |playlist| {
                        let origin = std::mem::take(&mut playlist.cover_origin);
                        playlist.cover_origin = match replacing {
                            true => origin.replaced(shown),
                            false => origin.removed(),
                        };
                        playlist.cover = cover;
                        if let Some(name) = renamed {
                            playlist.name = name;
                        }
                    },
                    cx,
                );
                if bare {
                    this.build_mosaics(cx);
                }
                if refresh || this.playlist(&changed).is_none() {
                    cx.emit(LibraryEvent::PlaylistChanged(changed));
                }
            },
            cx,
        );
    }

    pub fn add_to_playlist(
        &mut self,
        playlist_id: ItemId,
        track_id: TrackId,
        cx: &mut Context<Self>,
    ) {
        self.add_tracks_to_playlist(playlist_id, Addition::Tracks(vec![track_id]), cx);
    }

    /// Musicat checks for duplicates against the destination revision at write time.
    /// For services that permit repeats, skip known tracks on collection imports.
    pub fn add_tracks_to_playlist(
        &mut self,
        playlist_id: ItemId,
        addition: Addition,
        cx: &mut Context<Self>,
    ) {
        if self
            .playlist(&playlist_id)
            .is_some_and(|playlist| playlist.read_only)
        {
            Toasts::show(Outcome::Info, "toast-playlist-ruled", cx);
            return;
        }
        if addition.is_empty() {
            self.write_held_rows(cx);
            return;
        }
        let added = playlist_id.clone();
        let shelf = Shelf::of(&playlist_id);
        // The playlist task keeps unwritten holds from reaching the provider during the read.
        let before = self.held_rows.next;
        let pending = self.withheld(&playlist_id);
        let targets = self.held_targets(&playlist_id);
        let recordings = self.recordings(shelf, cx);
        let outside = self.feature::<dyn OutsideInPlaylists>(shelf, cx);
        let known = match addition {
            Addition::Album(_) | Addition::Artist(_) if !shelf.local() && outside.is_none() => self
                .contents
                .get(&playlist_id)
                .map(|membership| membership.tracks.clone())
                .unwrap_or_default(),
            _ => HashSet::new(),
        };
        let name = self
            .playlist(&playlist_id)
            .map(|playlist| playlist.name.clone());
        let target = Some(Target::Playlist(SharedString::from(playlist_id.text())));
        let epoch = self.epochs[shelf.slot()];
        let scan = self.local_scan;
        self.mutate_playlist(
            PlaylistMutation {
                action: "add track to playlist",
                done: None,
                name: None,
                target: None,
                shelf,
                invalidated: vec![playlist_id.clone()],
            },
            move |client| async move {
                let mut songs = addition.resolve(&client).await?;
                let back = Readds::resolve(
                    &mut songs,
                    &pending,
                    &recordings,
                    destination_membership(client.as_ref(), &playlist_id),
                )
                .await?;
                let pending_keys: HashSet<_> =
                    pending.iter().map(TrackId::membership_key).collect();
                songs.retain(|song| {
                    song.id.as_ref().is_some_and(|id| {
                        let key = id.membership_key();
                        pending_keys.contains(key.as_ref()) || !known.contains(key.as_ref())
                    })
                });
                if songs.is_empty() {
                    return Ok((back, None));
                }
                let inserted = match put_songs(
                    &client,
                    outside.as_ref(),
                    playlist_id.as_str(),
                    &songs,
                )
                .await
                {
                    Ok(inserted) => inserted,
                    Err(error) => return Err(back.failed(error, &recordings)),
                };
                let addition = reconcile_addition(
                    &playlist_id,
                    inserted,
                    client.playlist(playlist_id.as_str()),
                )
                .await;
                Ok((back, Some(addition)))
            },
            move |this, (back, addition), cx| {
                let restored = !back.restore.is_empty();
                let unchanged = !restored
                    && match &addition {
                        None => true,
                        Some(PlaylistAddition::Streaming(ids)) => ids.is_empty(),
                        Some(PlaylistAddition::Local { .. } | PlaylistAddition::Refresh) => false,
                    };
                if shelf.local() && this.epochs[shelf.slot()] != epoch {
                    if !back.restore.is_empty() {
                        this.cancel_stale_targets(&added, &back.restore, &targets, before, cx);
                    }
                    if !back.append.is_empty() {
                        this.cancel_stale_targets(&added, &back.append, &targets, before, cx);
                    }
                    this.refresh(shelf, cx);
                    this.write_held_rows(cx);
                    if !unchanged {
                        match name {
                            Some(name) => {
                                Toasts::linked(Outcome::Done, "toast-track-added", name, target, cx)
                            }
                            None => Toasts::show(Outcome::Done, "toast-playlist-added-tracks", cx),
                        }
                    }
                    return;
                }
                if !back.restore.is_empty() {
                    this.take_back_targets(&added, &back.restore, &targets, before, cx);
                }
                if !back.append.is_empty() {
                    this.forget_replaced_targets(&added, &back.append, &targets, before, cx);
                }
                if let Some(addition) = addition {
                    this.note_added(&added, addition, scan, cx);
                }
                this.write_held_rows(cx);
                if unchanged {
                    Toasts::show(Outcome::Info, "toast-playlist-no-new-songs", cx);
                } else {
                    match name {
                        Some(name) => {
                            Toasts::linked(Outcome::Done, "toast-track-added", name, target, cx)
                        }
                        None => Toasts::show(Outcome::Done, "toast-playlist-added-tracks", cx),
                    }
                }
            },
            cx,
        );
        self.write_held_rows(cx);
    }

    /// Adds a track to a playlist and takes it out of `leaving`, reported in one toast whose
    /// Undo reverses both. Both go in the same change, so nothing leaves when the add fails.
    pub fn move_to_playlist(
        &mut self,
        playlist_id: ItemId,
        track_id: TrackId,
        leaving: Leaving,
        cx: &mut Context<Self>,
    ) {
        // Only holds predating this move can be superseded by a destination write.
        let before = self.held_rows.next;
        let targets = self.held_targets(&playlist_id);
        // The held rows go by their own ids, which can differ from the one the track moves under.
        let readded = self.held_rows.restorable(
            &playlist_id,
            self.epochs[Shelf::of(&playlist_id).slot()],
            &track_id,
            &self.recordings(Shelf::of(&playlist_id), cx),
        );
        let restore = !readded.is_empty();
        let cancelled: Vec<TrackId> = std::iter::once(track_id.clone()).chain(readded).collect();
        let protected = cancelled.clone();
        // The provider takes out every copy, so an Undo must not touch a track already there.
        let held = self.holds(&playlist_id, &track_id) == Some(true);
        let (origin, liked) = match leaving {
            Leaving::Playlist(origin) => (Some(origin), None),
            Leaving::Liked => (None, self.favorite(&track_id)),
        };
        let mut invalidated = vec![playlist_id.clone()];
        invalidated.extend(origin.clone());
        let outside = self.feature::<dyn OutsideInPlaylists>(Shelf::of(&playlist_id), cx);
        let reports_insertions = outside.is_some();
        let (target, track, from, unlike) = (
            playlist_id.clone(),
            track_id.clone(),
            origin.clone(),
            liked.is_some(),
        );
        let shelf = Shelf::of(&playlist_id);
        let epoch = self.epochs[shelf.slot()];
        let scan = self.local_scan;
        let insert = self.feature::<dyn music::features::PlaylistInsert>(shelf, cx);
        // A membership not read yet says nothing, so only an answer from the write itself
        // may tell Undo that the song was new to the destination.
        let confirms_insertion = reports_insertions || insert.is_some();
        self.mutate_playlist(
            PlaylistMutation {
                action: "move track to playlist",
                done: None,
                name: None,
                target: None,
                shelf,
                invalidated,
            },
            move |client| async move {
                let track_text = track.to_string();
                let ensure = || async {
                    // Use the same atomic, migration-aware check both before removing the
                    // source and when verifying that the destination still owns the song.
                    if let Some(insert) = insert.as_ref()
                        && (restore || !reports_insertions)
                    {
                        return Ok(!insert.insert_track(target.as_str(), &track).await?);
                    }
                    if !restore && reports_insertions {
                        let inserted = put_songs(
                            &client,
                            outside.as_ref(),
                            target.as_str(),
                            std::slice::from_ref(&bare(track.clone())),
                        )
                        .await?;
                        return Ok(inserted.is_empty());
                    }
                    ensure_destination(
                        restore,
                        async {
                            Ok(destination_membership(client.as_ref(), &target)
                                .await?
                                .contains(track.membership_key().as_ref()))
                        },
                        async {
                            put_songs(
                                &client,
                                outside.as_ref(),
                                target.as_str(),
                                std::slice::from_ref(&bare(track.clone())),
                            )
                            .await
                            .map(drop)
                        },
                    )
                    .await
                };
                let mut present = transfer_song(&target, &protected, ensure(), async {
                    if let Some(from) = &from {
                        let removed = client
                            .remove_track_from_playlist(from.as_str(), &track_text)
                            .await;
                        check_source_removal(removed, restore, async {
                            Ok(destination_membership(client.as_ref(), from)
                                .await?
                                .contains(track.membership_key().as_ref()))
                        })
                        .await?;
                    }
                    if unlike {
                        let removed = client.set_track_saved(&track_text, false).await;
                        check_source_removal(removed, restore, async {
                            Ok(client.saved_tracks().await?.iter().any(|song| {
                                song.id
                                    .as_ref()
                                    .is_some_and(|id| id.membership_key() == track.membership_key())
                            }))
                        })
                        .await?;
                    }
                    Ok(())
                })
                .await?;
                if present && (from.is_some() || unlike) {
                    present = verify_move(ensure(), async {
                        match &from {
                            Some(id) => {
                                restore_playlist_song(
                                    &track,
                                    async {
                                        put_songs(
                                            &client,
                                            outside.as_ref(),
                                            id.as_str(),
                                            std::slice::from_ref(&bare(track.clone())),
                                        )
                                        .await
                                        .map(drop)
                                    },
                                    destination_membership(client.as_ref(), id),
                                )
                                .await
                            }
                            None => client.set_track_saved(&track_text, true).await,
                        }
                    })
                    .await
                    .map_err(|error| {
                        DestinationWrite::reconcile(error, &target, &protected, false)
                    })?;
                }
                Ok(match present {
                    true => None,
                    false => Some(
                        reconcile_addition(&target, vec![track], client.playlist(target.as_str()))
                            .await,
                    ),
                })
            },
            move |this, addition, cx| {
                if shelf.local() && this.epochs[shelf.slot()] != epoch {
                    this.cancel_stale_targets(&playlist_id, &cancelled, &targets, before, cx);
                    this.refresh(shelf, cx);
                    this.write_held_rows(cx);
                    return;
                }
                let already_present = match addition {
                    None => {
                        if restore {
                            this.take_back_targets(&playlist_id, &cancelled, &targets, before, cx);
                        } else {
                            // Destination already held the song remotely; refresh stale membership.
                            this.note_added(
                                &playlist_id,
                                PlaylistAddition::Streaming(Vec::new()),
                                scan,
                                cx,
                            );
                        }
                        true
                    }
                    Some(addition) => {
                        if restore {
                            this.forget_replaced_targets(
                                &playlist_id,
                                &cancelled,
                                &targets,
                                before,
                                cx,
                            );
                        }
                        this.note_added(&playlist_id, addition, scan, cx);
                        match confirms_insertion {
                            true => false,
                            false => !restore && held,
                        }
                    }
                };
                let left = match (origin, liked) {
                    (Some(origin), _) => {
                        this.note_removed(&origin, vec![track_id.clone()], 1, cx);
                        Some(Left::Playlist(origin))
                    }
                    (None, Some(track)) => {
                        this.set_saved(track.clone(), false);
                        cx.emit(LibraryEvent::TrackUnsaved);
                        cx.notify();
                        Some(Left::Liked(Box::new(track)))
                    }
                    (None, None) => None,
                };
                this.raise_move(playlist_id, track_id, left, already_present, cx);
                this.write_held_rows(cx);
            },
            cx,
        );
    }

    /// The favorite a moved track leaves, kept whole so the Undo can favorite it again. Only a
    /// favorite the shelf lists and no request is changing can leave.
    fn favorite(&self, track_id: &TrackId) -> Option<Track> {
        let track = self
            .held(Shelf::Streaming)
            .ready()
            .and_then(|ready| ready.tracks.find(track_id))
            .filter(|_| self.saved(track_id) && !self.pending(track_id))
            .cloned();
        if track.is_none() {
            log::warn!("library: cannot unlike a moved track the favorites do not list");
        }
        track
    }

    /// Reports a move in one toast. Its Undo takes the track back out of the playlist, unless
    /// the playlist `held` it already, and puts it back where it came from. A track that left
    /// nothing was only added, and is reported that way.
    fn raise_move(
        &mut self,
        playlist_id: ItemId,
        track_id: TrackId,
        left: Option<Left>,
        held: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = self
            .playlist(&playlist_id)
            .map(|playlist| playlist.name.clone())
        else {
            return;
        };
        let target = Some(Target::Playlist(SharedString::from(playlist_id.text())));
        let Some(left) = left else {
            Toasts::linked(Outcome::Done, "toast-track-added", name, target, cx);
            return;
        };
        let library = cx.weak_entity();
        let epoch = self.epochs[Shelf::of(&playlist_id).slot()];
        let toast = Toast::new(Outcome::Done, "toast-track-moved")
            .name(name)
            .target(target)
            .undo(move |cx| {
                let (playlist_id, track_id, left) =
                    (playlist_id.clone(), track_id.clone(), left.clone());
                library
                    .update(cx, |this, cx| {
                        if this.epochs[Shelf::of(&playlist_id).slot()] == epoch {
                            this.unmove(playlist_id, track_id, left, held, cx);
                        }
                    })
                    .ok();
            });
        Toasts::post(toast, cx);
    }

    /// Reverses a move for its Undo in one change, since a second playlist change would be
    /// refused as busy. An origin that holds the track again is left alone.
    fn unmove(
        &mut self,
        playlist_id: ItemId,
        track_id: TrackId,
        left: Left,
        held: bool,
        cx: &mut Context<Self>,
    ) {
        let (origin, liked) = match left {
            Left::Playlist(origin) => {
                let again = self.holds(&origin, &track_id) == Some(true);
                ((!again).then_some(origin), None)
            }
            Left::Liked(track) => (None, Some(*track)),
        };
        if held && origin.is_none() && liked.is_none() {
            return;
        }
        // A removal still held from the origin keeps the song there, so it is taken back
        // rather than a copy added for that removal to delete. Recovery reads the first id.
        let before = self.held_rows.next;
        let pending = origin
            .as_ref()
            .map(|origin| self.withheld(origin))
            .unwrap_or_default();
        let targets = origin
            .as_ref()
            .map(|origin| self.held_targets(origin))
            .unwrap_or_default();
        let recordings = origin
            .as_ref()
            .map(|origin| self.recordings(Shelf::of(origin), cx))
            .unwrap_or_default();
        let epoch = self.epochs[Shelf::of(&playlist_id).slot()];
        let mut invalidated: Vec<ItemId> = origin.iter().cloned().collect();
        invalidated.push(playlist_id.clone());
        // the favorite goes back as it was shown, so it keeps its album where the account can
        let keeper = self.feature::<dyn SongFavorites>(Shelf::of(&playlist_id), cx);
        let outside = self.feature::<dyn OutsideInPlaylists>(Shelf::of(&playlist_id), cx);
        let (target, track, back, relike) = (
            playlist_id.clone(),
            track_id.clone(),
            origin.clone(),
            liked.clone(),
        );
        let scan = self.local_scan;
        self.mutate_playlist(
            PlaylistMutation {
                action: "undo a move",
                done: None,
                name: None,
                target: None,
                shelf: Shelf::of(&playlist_id),
                invalidated,
            },
            move |client| async move {
                let mut songs = Vec::new();
                let mut readds = Readds::default();
                let mut inserted = Vec::new();
                if let Some(back) = &back {
                    songs.push(bare(track.clone()));
                    readds = Readds::resolve(
                        &mut songs,
                        &pending,
                        &recordings,
                        destination_membership(client.as_ref(), back),
                    )
                    .await?;
                    inserted =
                        match put_songs(&client, outside.as_ref(), back.as_str(), &songs).await {
                            Ok(inserted) => inserted,
                            Err(error) => return Err(readds.failed(error, &recordings)),
                        };
                }
                let wrote_back = !songs.is_empty();
                // From here the origin holds the song again, so its held removal must not run.
                let kept = |readds: Readds, error: anyhow::Error| match readds.restore.is_empty()
                    && readds.append.is_empty()
                {
                    true => error,
                    false => error.context(readds),
                };
                let track_text = track.to_string();
                if let Some(relike) = relike {
                    send_favorite(client.clone(), keeper, relike, true).await?;
                }
                if !held {
                    let removed = client
                        .remove_track_from_playlist(target.as_str(), &track_text)
                        .await;
                    if let Err(error) = removed {
                        let error = kept(readds, error);
                        return Err(match wrote_back {
                            true => error.context(PartialPlaylistMove),
                            false => error,
                        });
                    }
                }
                let restored = match &back {
                    Some(back) if wrote_back => Some(
                        reconcile_addition(back, inserted, client.playlist(back.as_str())).await,
                    ),
                    _ => None,
                };
                Ok((readds, restored))
            },
            move |this, (readds, restored), cx| {
                if let Some(origin) = &origin {
                    let shelf = Shelf::of(origin);
                    let stale = shelf.local() && this.epochs[shelf.slot()] != epoch;
                    for (tracks, restore) in [(&readds.restore, true), (&readds.append, false)] {
                        match (tracks.is_empty(), stale, restore) {
                            (true, _, _) => {}
                            (false, true, _) => {
                                this.cancel_stale_targets(origin, tracks, &targets, before, cx)
                            }
                            (false, false, true) => {
                                this.take_back_targets(origin, tracks, &targets, before, cx)
                            }
                            (false, false, false) => {
                                this.forget_replaced_targets(origin, tracks, &targets, before, cx)
                            }
                        }
                    }
                }
                if let Some((origin, addition)) = origin.zip(restored) {
                    this.note_added(&origin, addition, scan, cx);
                }
                if let Some(track) = liked {
                    this.set_saved(track, true);
                    cx.emit(LibraryEvent::TrackSaved);
                    cx.notify();
                }
                if !held {
                    this.note_removed(&playlist_id, vec![track_id], 1, cx);
                }
            },
            cx,
        );
    }

    /// Records tracks a provider added to a playlist.
    fn note_added(
        &mut self,
        playlist_id: &ItemId,
        addition: PlaylistAddition,
        scan: u64,
        cx: &mut Context<Self>,
    ) {
        self.reading.remove(playlist_id);
        let mut relist_streaming = false;
        let event = match addition {
            PlaylistAddition::Streaming(mut track_ids) => {
                if track_ids.is_empty() {
                    relist_streaming = true;
                    let event = record_insertions(&mut self.contents, playlist_id, track_ids);
                    if !self.contents.contains_key(playlist_id) {
                        self.read_playlists(Shelf::of(playlist_id), cx);
                    }
                    event
                } else {
                    // A removal created while this write ran still hides the appended song.
                    let withheld = membership_keys(self.withheld(playlist_id));
                    track_ids.retain(|id| !withheld.contains(id.membership_key().as_ref()));
                    let added_count = track_ids.len() as u32;
                    if added_count > 0 {
                        self.amend_playlist(
                            playlist_id,
                            |playlist| playlist.track_count += added_count,
                            cx,
                        );
                        let event = record_insertions(&mut self.contents, playlist_id, track_ids);
                        if !self.contents.contains_key(playlist_id) {
                            self.read_playlists(Shelf::of(playlist_id), cx);
                        }
                        event
                    } else {
                        if !self.contents.contains_key(playlist_id) {
                            self.read_playlists(Shelf::of(playlist_id), cx);
                        }
                        LibraryEvent::TrackAdded {
                            playlist: playlist_id.to_owned(),
                        }
                    }
                }
            }
            PlaylistAddition::Local {
                track_count,
                cover,
                cover_origin,
                modified_at,
                mut membership,
                tracks,
            } if self.local_scan == scan => {
                self.reconcile_holds_for_scan(
                    playlist_id,
                    &tracks,
                    self.local_scan_id(cx),
                    ReconcileSnapshot::Addition(track_count),
                    cx,
                );
                let withheld = self.withheld(playlist_id);
                let track_count = adjusted_track_count(
                    track_count,
                    &withheld,
                    self.withheld_count(playlist_id),
                    Some(&tracks),
                );
                for held in &withheld {
                    membership.remove(held);
                }
                let found = self.amend_playlist_quietly(playlist_id, |row| {
                    row.track_count = track_count;
                    row.cover = cover;
                    row.cover_origin = cover_origin;
                    row.modified_at = modified_at;
                    row.revision.clone_from(&membership.revision);
                });
                self.contents.insert(playlist_id.clone(), membership);
                if found {
                    cx.notify();
                }
                if !found || self.loading(Shelf::Local, LibraryPart::Playlists) {
                    self.refresh(Shelf::Local, cx);
                }
                LibraryEvent::TrackAdded {
                    playlist: playlist_id.to_owned(),
                }
            }
            // A rescan replaced the client while the write was running.
            PlaylistAddition::Local { .. } | PlaylistAddition::Refresh => {
                self.contents.remove(playlist_id);
                self.refresh(Shelf::Local, cx);
                LibraryEvent::TrackAdded {
                    playlist: playlist_id.to_owned(),
                }
            }
        };
        // The count can change remotely even when playlist editing features
        // are unavailable. A zero delta tells us nothing about the new count.
        if relist_streaming && Shelf::of(playlist_id) == Shelf::Streaming {
            self.relist(HashMap::from([(playlist_id.clone(), None)]), cx);
        } else {
            self.refresh_managed_revision(playlist_id, cx);
        }
        cx.emit(event);
    }

    /// Records tracks a provider took out of a playlist, `dropped_count` rows in all.
    fn note_removed(
        &mut self,
        playlist_id: &ItemId,
        track_ids: Vec<TrackId>,
        dropped_count: u32,
        cx: &mut Context<Self>,
    ) {
        // Moves and their Undo bypass the held-row writer but invalidate in-flight reads too.
        self.held_rows.record_removal(playlist_id);
        let refresh_count = needs_removal_count_refresh(playlist_id, &track_ids);
        self.reading.remove(playlist_id);
        self.amend_playlist(
            playlist_id,
            |playlist| playlist.track_count = playlist.track_count.saturating_sub(dropped_count),
            cx,
        );
        if let Some(membership) = self.contents.get_mut(playlist_id) {
            membership.revision = None;
            for track in &track_ids {
                membership.remove(track);
            }
        } else {
            self.read_playlists(Shelf::of(playlist_id), cx);
        }
        cx.emit(LibraryEvent::TracksDropped {
            playlist: playlist_id.to_owned(),
            tracks: track_ids,
        });
        if refresh_count {
            self.relist(HashMap::from([(playlist_id.clone(), None)]), cx);
        } else {
            self.refresh_managed_revision(playlist_id, cx);
        }
    }

    /// Remove the recordings checked in the Save to menu, including legacy copies.
    pub fn remove_selection_from_playlist(
        &mut self,
        playlist_id: ItemId,
        selection: &[TrackId],
        cx: &mut Context<Self>,
    ) {
        let Some(membership) = self.contents.get(&playlist_id) else {
            return;
        };
        let rows = membership.selected_rows(selection);
        self.remove_tracks_from_playlist(playlist_id, rows, cx);
    }

    /// Takes tracks out of a playlist at once and reports it in a toast with an Undo. The
    /// provider hears of it only once that toast goes, so an Undo shows the rows where they were.
    /// Every copy of a named track goes, the way the page drops every row of it, so `rows` names
    /// a track once for each copy the playlist holds and the count follows it. Says whether the
    /// change started.
    pub fn remove_tracks_from_playlist(
        &mut self,
        playlist_id: ItemId,
        rows: Vec<TrackId>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.quit.accepts_removals() {
            log::warn!("library: cannot remove tracks while quitting");
            return false;
        }
        let hidden = membership_keys(self.withheld(&playlist_id));
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|id| !hidden.contains(id.membership_key().as_ref()))
            .collect();
        if rows.is_empty() {
            return true;
        }
        if self
            .playlist(&playlist_id)
            .is_some_and(|playlist| playlist.read_only)
        {
            Toasts::show(Outcome::Info, "toast-playlist-ruled", cx);
            return false;
        }
        let shelf = Shelf::of(&playlist_id);
        if self.reordering(&playlist_id) {
            log::warn!(
                "library: cannot remove tracks before the new order of the playlist is written"
            );
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            self.arm_reorders(Duration::ZERO, cx);
            return false;
        }
        if self.refuse_guest(shelf, cx) {
            return false;
        }
        if self.session.read(cx).client_of(shelf).is_none() {
            log::warn!("library: cannot remove tracks from a playlist while signed out");
            Toasts::show(Outcome::Failed, "toast-playlist-signed-out", cx);
            return false;
        }
        let tracks = distinct(&rows);
        let dropped_count = rows.len() as u32;
        // The provider has not been asked yet, so the playlist's revision stays intact until
        // the removal is confirmed.
        if self.amend_playlist_quietly(&playlist_id, |playlist| {
            playlist.track_count = playlist.track_count.saturating_sub(dropped_count);
        }) {
            cx.notify();
        }
        if let Some(membership) = self.contents.get_mut(&playlist_id) {
            for track in &tracks {
                membership.remove(track);
            }
        }
        cx.emit(LibraryEvent::TracksHeld {
            playlist: playlist_id.clone(),
            tracks,
        });
        self.hold_rows(playlist_id, rows, cx);
        true
    }

    /// [`Library::remove_tracks_from_playlist`] for rows whose songs are at hand.
    pub fn remove_songs_from_playlist(
        &mut self,
        playlist_id: ItemId,
        rows: Vec<Track>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.remove_tracks_from_playlist(playlist_id, song_ids(&rows), cx)
    }

    /// The tracks taken out of a playlist that the provider still lists, which a page leaves
    /// out of what it loads.
    pub fn withheld(&self, playlist_id: &ItemId) -> HashSet<TrackId> {
        let epoch = self.epochs[Shelf::of(playlist_id).slot()];
        self.held_rows.withheld(playlist_id, epoch)
    }

    /// A page fetched before this removal completed may still include the deleted rows.
    pub(crate) fn removal_generation(&self, playlist: &ItemId) -> u64 {
        self.held_rows
            .last_removal
            .get(playlist)
            .copied()
            .unwrap_or_default()
    }

    /// How many rows of `playlist_id` are held back from the provider in the current epoch.
    fn withheld_count(&self, playlist_id: &ItemId) -> u32 {
        let epoch = self.epochs[Shelf::of(playlist_id).slot()];
        self.held_rows.withheld_count(playlist_id, epoch)
    }

    /// Without a previous count a partial page cannot tell whether the write landed.
    pub(crate) fn defer_partial_count(&self, id: &ItemId) -> bool {
        self.held_rows.writing_playlist(id) && self.playlist(id).is_none()
    }

    /// Adjusts `provider_count` for rows currently withheld from `playlist_id`. Passing the full
    /// track list in `complete_tracks` avoids subtracting twice when the snapshot already excludes
    /// a withheld row.
    pub fn adjusted_playlist_count(
        &self,
        playlist_id: &ItemId,
        provider_count: u32,
        complete_tracks: Option<&[Track]>,
    ) -> u32 {
        let epoch = self.epochs[Shelf::of(playlist_id).slot()];
        if complete_tracks.is_none()
            && self.held_rows.writing_playlist(playlist_id)
            && let Some(current) = self.playlist(playlist_id)
        {
            return current.track_count;
        }
        let withheld = self.held_rows.withheld(playlist_id, epoch);
        let withheld_rows = self.held_rows.withheld_count(playlist_id, epoch);
        adjusted_track_count(provider_count, &withheld, withheld_rows, complete_tracks)
    }

    /// A hard refresh may have cleared the only reliable count. In that case, retry
    /// the listing after the write instead of publishing a possibly stale summary.
    fn adjust_playlists(
        &mut self,
        shelf: Shelf,
        playlists: &mut [Playlist],
        started: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        for playlist in playlists {
            let id = &playlist.id;
            let Some(count) = self.held_rows.summary_count(
                id,
                started,
                || self.playlist(id).map(|row| row.track_count),
                || self.adjusted_playlist_count(id, playlist.track_count, None),
            ) else {
                self.retry_playlists(shelf, cx);
                return false;
            };
            playlist.track_count = count;
        }
        true
    }

    /// Repeat only the playlist read. If a write is still active its completion resumes this.
    fn retry_playlists(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        if self.held_rows.is_writing() {
            self.held_mut(shelf).retry_listing = true;
            return;
        }
        let Some(client) = self.session.read(cx).client_of(shelf) else {
            return;
        };
        let task = self.playlist_listing(shelf, client, cx);
        self.held_mut(shelf).tasks.push(task);
    }

    /// Notes that `shelf` gained or lost a playlist, so whole listings read before now are stale.
    fn mark_roster(&mut self, shelf: Shelf) {
        self.held_rows.generation += 1;
        self.roster[shelf.slot()] = self.held_rows.generation;
    }

    /// Whether a whole listing of `shelf` started at `started` missed a playlist created or
    /// deleted since, so it must be read again rather than landed.
    fn outdated_listing(&self, shelf: Shelf, started: u64) -> bool {
        self.roster[shelf.slot()] > started
    }

    /// Publish a listing only when its counts can be reconciled with local removals.
    fn playlist_listing(
        &self,
        shelf: Shelf,
        client: Arc<dyn MusicApi>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let started = self.held_rows.generation;
        self.io.load(
            async move { client.playlists().await },
            move |this, mut loaded, cx| {
                if loaded.is_ok() && this.outdated_listing(shelf, started) {
                    this.retry_playlists(shelf, cx);
                    return;
                }
                if let Ok(rows) = &mut loaded
                    && !this.adjust_playlists(shelf, rows, started, cx)
                {
                    return;
                }
                this.land(shelf, Landed::Playlists(loaded), cx);
            },
            cx,
        )
    }

    /// Holds `rows` back from the provider while a toast reports them. The toast still up for
    /// the same playlist counts these too, and its Undo takes all of them back.
    fn hold_rows(&mut self, playlist_id: ItemId, rows: Vec<TrackId>, cx: &mut Context<Self>) {
        let name = self
            .playlist(&playlist_id)
            .map(|playlist| playlist.name.clone());
        let shelf = Shelf::of(&playlist_id);
        let epoch = self.epochs[shelf.slot()];
        let local = shelf.local().then(|| {
            let session = self.session.read(cx);
            LocalHold {
                scan: self.local_scan,
                client: session.client_of(Shelf::Local),
                migrations: session
                    .features_of(Shelf::Local)
                    .get::<dyn PlaylistMigrations>(),
                entries: Vec::new(),
            }
        });
        let at = self
            .held_rows
            .hold_with(playlist_id, name, epoch, rows, local, |toast| {
                showing(toast, cx)
            });
        let toast = Self::rows_toast(&self.held_rows.items[at], cx);
        let shown = match self.held_rows.items[at].stage {
            Stage::Shown(shown) => {
                Toasts::settle(shown, toast, cx);
                shown
            }
            _ => Toasts::post(toast, cx),
        };
        self.held_rows.items[at].stage = Stage::Shown(shown);
        self.write_held_rows(cx);
    }

    /// The toast that reports a held row removal. Its Undo takes the rows back, and its going
    /// any other way lets the provider hear of the removal.
    fn rows_toast(held: &HeldRows, cx: &mut Context<Self>) -> Toast {
        let target = Some(Target::Playlist(SharedString::from(held.playlist.text())));
        // A playlist no longer in the library has no name to fill `$name`, so it gets the
        // message that does without one.
        let mut toast = match (held.rows.len(), held.name.is_some()) {
            (1, true) => Toast::new(Outcome::Done, "toast-track-removed"),
            (1, false) => Toast::new(Outcome::Done, "toast-track-removed-unnamed"),
            (count, true) => Toast::new(Outcome::Done, "toast-tracks-removed").count(count),
            (count, false) => {
                Toast::new(Outcome::Done, "toast-tracks-removed-unnamed").count(count)
            }
        }
        .target(target);
        if let Some(name) = held.name.clone() {
            toast = toast.name(name);
        }
        let hold = held.id;
        let library = cx.weak_entity();
        let release = move |cx: &mut App| {
            library
                .update(cx, |this, cx| this.release_rows(hold, cx))
                .ok();
        };
        let library = cx.weak_entity();
        toast
            .undo(move |cx| {
                library
                    .update(cx, |this, cx| this.take_back_rows(hold, cx))
                    .ok();
            })
            .on_dismiss(release.clone())
            .on_expire(release)
    }

    /// Lets the row removal held back as `hold` reach the provider, as its toast has gone.
    fn release_rows(&mut self, hold: usize, cx: &mut Context<Self>) {
        self.held_rows.release(hold);
        self.write_held_rows(cx);
    }

    /// Shows the rows of the removal held back as `hold` again for an Undo. The provider never
    /// heard of the removal, so nothing is written. A streaming removal made under an account that
    /// has gone since is dropped; a local removal from an earlier folder set still writes.
    fn take_back_rows(&mut self, hold: usize, cx: &mut Context<Self>) {
        let Some(held) = self.held_rows.take_back_hold(hold, self.epochs) else {
            self.write_held_rows(cx);
            return;
        };
        self.restore_rows(held.playlist, &held.rows, cx);
        self.write_held_rows(cx);
    }

    /// Counts the rows of a removal the provider never made as part of their playlist again,
    /// and has the pages that left them out show them where they were.
    fn restore_rows(&mut self, playlist_id: ItemId, rows: &[TrackId], cx: &mut Context<Self>) {
        let tracks = distinct(rows);
        let restored = rows.len() as u32;
        if self.amend_playlist_quietly(&playlist_id, |playlist| {
            playlist.track_count += restored;
        }) {
            cx.notify();
        }
        if let Some(membership) = self.contents.get_mut(&playlist_id) {
            membership.extend(tracks.iter().cloned());
        }
        cx.emit(LibraryEvent::TracksRestored {
            playlist: playlist_id,
            tracks,
        });
    }

    /// Captures stable row identities for unwritten local holds currently visible in `playlist_id`.
    fn held_targets(&self, playlist_id: &ItemId) -> HeldTargets {
        let epoch = self.epochs[Shelf::of(playlist_id).slot()];
        self.held_rows.targets(playlist_id, epoch)
    }

    /// Takes `tracks` out of pending removals from a playlist using the stable row identities
    /// captured when an Add or Move started, restoring their current visible IDs.
    fn take_back_targets(
        &mut self,
        playlist_id: &ItemId,
        tracks: &[TrackId],
        targets: &HeldTargets,
        before: usize,
        cx: &mut Context<Self>,
    ) {
        let rows = self.cancel_targets(playlist_id, tracks, targets, before, cx);
        if !rows.is_empty() {
            self.restore_rows(playlist_id.clone(), &rows, cx);
        }
    }

    /// Drops replaced rows from unwritten holds using the stable row identities captured when an
    /// Add or Move started.
    fn forget_replaced_targets(
        &mut self,
        id: &ItemId,
        tracks: &[TrackId],
        targets: &HeldTargets,
        before: usize,
        cx: &mut Context<Self>,
    ) {
        let rows = self.cancel_targets(id, tracks, targets, before, cx);
        if !rows.is_empty() {
            self.held_rows.record_removal(id);
            cx.emit(LibraryEvent::TracksDropped {
                playlist: id.clone(),
                tracks: distinct(&rows),
            });
        }
    }

    fn cancel_targets(
        &mut self,
        playlist_id: &ItemId,
        tracks: &[TrackId],
        targets: &HeldTargets,
        before: usize,
        cx: &mut Context<Self>,
    ) -> Vec<TrackId> {
        let epoch = self.epochs[Shelf::of(playlist_id).slot()];
        let taken = self.held_rows.take_back_targets(
            playlist_id,
            Some(epoch),
            tracks,
            targets,
            before,
            |toast| showing(toast, cx),
        );
        self.update_hold_toasts(&taken, cx);
        taken.rows
    }

    /// Cancels pre-root-change holds confirmed or replaced by an Add without restoring stale UI.
    fn cancel_stale_targets(
        &mut self,
        playlist_id: &ItemId,
        tracks: &[TrackId],
        targets: &HeldTargets,
        before: usize,
        cx: &mut Context<Self>,
    ) {
        let taken =
            self.held_rows
                .take_back_targets(playlist_id, None, tracks, targets, before, |toast| {
                    showing(toast, cx)
                });
        self.update_hold_toasts(&taken, cx);
    }

    fn update_hold_toasts(&self, taken: &TakenBack, cx: &mut Context<Self>) {
        for toast in taken.closed.iter().copied() {
            Toasts::close(toast, cx);
        }
        for (hold, toast) in taken.settled.iter().copied() {
            if let Some(held) = self.held_rows.get(hold) {
                let shown = Self::rows_toast(held, cx);
                Toasts::settle(toast, shown, cx);
            }
        }
    }

    /// Monotonic counter incremented whenever a new local scan or root set is installed.
    pub fn local_scan(&self) -> u64 {
        self.local_scan
    }

    /// The scan id of the active local client, used to pair playlist reads with durable lookups.
    fn local_scan_id(&self, cx: &App) -> Option<u64> {
        self.session
            .read(cx)
            .features_of(Shelf::Local)
            .get::<dyn PlaylistMigrations>()
            .map(|migrations| migrations.scan_id())
    }

    /// Reconciles local playlist holds against the active scan's migration view off the UI thread,
    /// scheduling a retry when a store read fails or reflects a different scan so holds are never
    /// dropped on error.
    fn sync_local_holds(&mut self, from_retry: bool, cx: &mut Context<Self>) {
        self.local_sync_timer = None;
        self.local_sync_task = None;
        let Some(current) = self
            .session
            .read(cx)
            .features_of(Shelf::Local)
            .get::<dyn PlaylistMigrations>()
        else {
            return;
        };
        let local_epoch = self.epochs[Shelf::Local.slot()];
        let started_scan = self.local_scan;
        let queries = self.held_rows.durable_queries(local_epoch, None);
        if queries.is_empty() {
            return;
        }
        let io = self.io.clone();
        self.local_sync_task = Some(cx.spawn(async move |this, cx| {
            let Ok(answers) = io
                .spawn_blocking(move || run_durable_queries(queries))
                .await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                this.local_sync_task = None;
                if this.local_scan != started_scan
                    || this.epochs[Shelf::Local.slot()] != local_epoch
                {
                    return;
                }
                let sync = this
                    .held_rows
                    .apply_local_sync(local_epoch, current.as_ref(), &answers);
                let changed = !sync.dropped.is_empty()
                    || !sync.held.is_empty()
                    || !sync.changes.closed.is_empty()
                    || !sync.changes.settled.is_empty();
                this.update_hold_toasts(&sync.changes, cx);
                for (playlist, tracks) in sync.dropped {
                    cx.emit(LibraryEvent::TracksDropped { playlist, tracks });
                }
                for (playlist, tracks) in sync.held {
                    if let Some(membership) = this.contents.get_mut(&playlist) {
                        for track in &tracks {
                            membership.remove(track);
                        }
                    }
                    cx.emit(LibraryEvent::TracksHeld { playlist, tracks });
                }
                this.write_held_rows(cx);
                let listed = !this
                    .held(Shelf::Local)
                    .awaited
                    .contains(&LibraryPart::Playlists);
                if changed && (from_retry || listed) {
                    this.refresh(Shelf::Local, cx);
                }
                if sync.retry {
                    this.schedule_local_sync(cx);
                }
                if changed {
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn schedule_local_sync(&mut self, cx: &mut Context<Self>) {
        if self.local_sync_timer.is_some() {
            return;
        }
        self.local_sync_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LOCAL_SYNC_RETRY).await;
            this.update(cx, |this, cx| this.sync_local_holds(true, cx))
                .ok();
        }));
    }

    /// Forget songs already absent from a complete provider page, including on Undo.
    fn reconcile_holds_for_scan(
        &mut self,
        playlist: &ItemId,
        tracks: &[Track],
        local_scan: Option<u64>,
        after: ReconcileSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.held_rows.has_pending(playlist) {
            return false;
        }
        let shelf = Shelf::of(playlist);
        let epoch = self.epochs[shelf.slot()];
        let track_ids: Vec<TrackId> = tracks.iter().filter_map(|track| track.id.clone()).collect();
        if playlist.is_local() {
            let queries = self.held_rows.durable_queries(epoch, Some(playlist));
            if !queries.is_empty() {
                let Some(expected_scan) = local_scan else {
                    self.schedule_local_sync(cx);
                    return true;
                };
                let started_scan = self.local_scan;
                let generation = self.removal_generation(playlist);
                let playlist_id = playlist.clone();
                let io = self.io.clone();
                let task = cx.spawn(async move |this, cx| {
                    let Ok(answers) = io
                        .spawn_blocking(move || run_durable_queries(queries))
                        .await
                    else {
                        return;
                    };
                    this.update(cx, |this, cx| {
                        this.local_reconcile_tasks.remove(&playlist_id);
                        if this.local_scan != started_scan
                            || this.epochs[Shelf::Local.slot()] != epoch
                            || this.removal_generation(&playlist_id) != generation
                            || this.held_rows.writing_playlist(&playlist_id)
                        {
                            return;
                        }
                        let changes = this.held_rows.apply_reconcile(
                            &playlist_id,
                            epoch,
                            &track_ids,
                            Some(expected_scan),
                            &answers,
                        );
                        let retry = this.apply_reconcile_changes(&playlist_id, changes, cx);
                        if retry || this.held_rows.writing_playlist(&playlist_id) {
                            return;
                        }
                        let withheld = this.withheld(&playlist_id);
                        let count = |raw| adjusted_track_count_ids(raw, &withheld, &track_ids);
                        match after {
                            ReconcileSnapshot::Detail(mut adjusted, replace_cover) => {
                                adjusted.track_count = count(adjusted.track_count);
                                this.sync_playlist_adjusted(&adjusted, replace_cover, cx);
                            }
                            ReconcileSnapshot::Addition(raw) => {
                                let adjusted = count(raw);
                                if this.amend_playlist_quietly(&playlist_id, |row| {
                                    row.track_count = adjusted
                                }) {
                                    cx.notify();
                                }
                            }
                        }
                    })
                    .ok();
                });
                self.local_reconcile_tasks.insert(playlist.clone(), task);
                return true;
            }
        }
        let changes = self.held_rows.apply_reconcile(
            playlist,
            epoch,
            &track_ids,
            local_scan,
            &HashMap::new(),
        );
        self.apply_reconcile_changes(playlist, changes, cx)
    }

    fn apply_reconcile_changes(
        &mut self,
        playlist: &ItemId,
        changes: TakenBack,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = !changes.rows.is_empty()
            || !changes.held.is_empty()
            || !changes.closed.is_empty()
            || !changes.settled.is_empty();
        self.update_hold_toasts(&changes, cx);
        if !changes.rows.is_empty() {
            cx.emit(LibraryEvent::TracksDropped {
                playlist: playlist.clone(),
                tracks: changes.rows,
            });
        }
        if !changes.held.is_empty() {
            if let Some(membership) = self.contents.get_mut(playlist) {
                for track in &changes.held {
                    membership.remove(track);
                }
            }
            cx.emit(LibraryEvent::TracksHeld {
                playlist: playlist.clone(),
                tracks: changes.held,
            });
        }
        if !changes.closed.is_empty() && self.held_rows.has_waiting() {
            self.write_held_rows(cx);
        }
        if changes.retry && playlist.is_local() {
            self.schedule_local_sync(cx);
        }
        if changed {
            cx.notify();
        }
        changes.retry
    }

    /// Whether shutting down has deferred playlist removals to drain before exiting.
    pub(crate) fn has_pending_quit(&self) -> bool {
        self.quit.is_pending(self.has_unwritten_edits())
    }

    /// Whether a playlist edit has yet to reach the provider: a held removal, a change running
    /// now, or a new order still waiting out its pause. Quitting and updating wait for all three.
    fn has_unwritten_edits(&self) -> bool {
        !self.held_rows.items.is_empty()
            || self.playlist_task.is_some()
            || !self.reorders.is_empty()
    }

    /// Drains pending playlist removals before an update swaps onto disk, answering `ready` with
    /// `Proceed` once the queue is empty and new removals are closed, or `Cancelled` on timeout or
    /// write failure.
    pub(crate) fn drain_for_update(
        &mut self,
        ready: tokio::sync::oneshot::Sender<crate::QuitOutcome>,
        cx: &mut Context<Self>,
    ) {
        let step = self.quit.request_update(ready, self.has_unwritten_edits());
        self.apply_quit_step(step, cx);
    }

    /// Commits shutdown immediately after an update swap succeeds, with no pending removals left.
    pub(crate) fn finish_update_quit(&mut self, cx: &mut Context<Self>) {
        let step = self.quit.finish_update();
        self.apply_quit_step(step, cx);
    }

    /// Releases an update drain or failed swap so normal playlist edits can resume unless a normal
    /// quit is also waiting to exit.
    pub(crate) fn abort_update_quit(&mut self, cx: &mut Context<Self>) {
        let step = self.quit.abort_update();
        self.apply_quit_step(step, cx);
    }

    /// Drain pending removals through the normal serialized writer. A stalled provider
    /// cancels the quit request so later removals are never silently abandoned.
    pub(crate) fn quit(&mut self, cx: &mut Context<Self>) {
        self.quit_with(None, cx);
    }

    /// Like [`Self::quit`], reporting whether shutdown proceeds or is cancelled to `waiter`.
    pub(crate) fn quit_with(&mut self, waiter: Option<crate::QuitWaiter>, cx: &mut Context<Self>) {
        let step = self.quit.request_quit(waiter, self.has_unwritten_edits());
        self.apply_quit_step(step, cx);
    }

    /// Carries out the transition decided by [`crate::QuitGate`].
    fn apply_quit_step(&mut self, step: crate::QuitStep, cx: &mut Context<Self>) {
        match step {
            crate::QuitStep::Wait => {}
            crate::QuitStep::Disarm => {
                self.quitting = None;
            }
            crate::QuitStep::Drain => {
                self.quitting = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(10))
                        .await;
                    log::warn!("library: timed out waiting for playlist removals at quit");
                    this.update(cx, |this, cx| {
                        if this.quitting.take().is_some() {
                            Toasts::show(Outcome::Info, "toast-playlist-quit-pending", cx);
                            this.cancel_quit(cx);
                        }
                    })
                    .ok();
                }));
                // an order still waiting out its pause is written now rather than abandoned
                if !self.reorders.is_empty() {
                    self.arm_reorders(Duration::ZERO, cx);
                }
                self.write_held_rows(cx);
            }
            crate::QuitStep::Commit => self.finish_quit(cx),
        }
    }

    /// Exits once any IPC quit reply has flushed, after [`crate::QuitGate`] has committed.
    fn finish_quit(&mut self, cx: &mut Context<Self>) {
        self.quitting = None;
        if self.quit_commit.is_some() {
            return;
        }
        if !self.quit.has_flushes() {
            cx.quit();
            return;
        }
        self.quit_commit = Some(cx.spawn(async move |this, cx| {
            loop {
                let pending = this
                    .update(cx, |this, _| this.quit.take_flushes())
                    .unwrap_or_default();
                if pending.is_empty() {
                    break;
                }
                let wait = futures::future::join_all(pending);
                let timer = cx.background_executor().timer(crate::QUIT_REPLY_FLUSH);
                let _ = futures::future::select(std::pin::pin!(wait), std::pin::pin!(timer)).await;
            }
            cx.update(|cx| cx.quit());
        }));
    }

    /// Cancels a draining quit or update after a playlist change failed, so the failure and what
    /// it put back stay in view, as a failed removal does.
    fn fail_drain(&mut self, cx: &mut Context<Self>) {
        if self.quitting.take().is_some() {
            self.cancel_quit(cx);
        }
    }

    /// Answers waiting quit and update callers with `Cancelled` and invokes the quit-cancelled
    /// window hook if a normal quit was active.
    fn cancel_quit(&mut self, cx: &mut Context<Self>) {
        if self.quit.cancel_drain() {
            crate::quit_cancelled(cx);
        }
    }

    /// Writes the oldest held row removal whose toast has gone, one at a time and after the
    /// playlist change running now. Streaming removals from an account that has since gone are
    /// dropped unwritten; local removals still write to the shared playlist store through the
    /// client that owned their track IDs.
    fn write_held_rows(&mut self, cx: &mut Context<Self>) {
        if self.quit.is_draining() {
            for toast in self.held_rows.release_all() {
                Toasts::close(toast, cx);
            }
        }
        if self.held_rows.is_writing() {
            return;
        }
        for shelf in [Shelf::Streaming, Shelf::Local] {
            if std::mem::take(&mut self.held_mut(shelf).retry_listing) {
                self.retry_playlists(shelf, cx);
            }
        }
        self.held_rows.drop_stale_waiting(self.epochs);
        if self.quit.is_draining() && !self.has_unwritten_edits() {
            let step = self.quit.on_drained();
            self.apply_quit_step(step, cx);
            return;
        }
        if !self.held_rows.has_waiting() {
            return;
        }
        if self.playlist_task.is_some() {
            self.rows_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REORDER_RETRY).await;
                this.update(cx, |this, cx| {
                    this.rows_timer = None;
                    this.write_held_rows(cx);
                })
                .ok();
            }));
            return;
        }
        let Some(at) = self.held_rows.start_next_waiting() else {
            return;
        };
        let held = &self.held_rows.items[at];
        let hold = held.id;
        let playlist_id = held.playlist.clone();
        let shelf = Shelf::of(&playlist_id);
        let stale_epoch = self.epochs[shelf.slot()] != held.epoch;
        let saved_client = held.local.as_ref().and_then(|local| local.client.clone());
        let tracks = self.held_rows.requested.clone();
        // A new order of the playlist waits for this write, so the guard that turns changes
        // away for an unwritten order must not see it.
        let order = self.reorders.remove(&playlist_id);
        let written = playlist_id.clone();
        let scan = self.local_scan;
        let detached = shelf.local() && self.session.read(cx).client_of(Shelf::Local).is_none();
        let started = match (detached, saved_client) {
            (true, Some(client)) => {
                self.write_detached_local_rows(hold, playlist_id.clone(), tracks, client, scan, cx);
                true
            }
            (_, saved_client) => self.mutate_playlist_result(
                PlaylistMutation {
                    action: "remove track from playlist",
                    done: None,
                    name: None,
                    target: None,
                    shelf,
                    invalidated: vec![playlist_id.clone()],
                },
                move |client| async move {
                    let writer = saved_client.unwrap_or_else(|| client.clone());
                    writer
                        .remove_tracks_from_playlist(written.as_str(), &texts(&tracks))
                        .await?;
                    if stale_epoch {
                        return Ok(LocalCoverUpdate::Refresh);
                    }
                    Ok(read_local_cover(&written, client.playlist(written.as_str())).await)
                },
                move |this, result, cx| this.held_rows_written(hold, result, scan, cx),
                cx,
            ),
        };
        if started && let Some(order) = order {
            self.reorders.insert(playlist_id, order);
        } else if !started && order.is_some() {
            cx.emit(LibraryEvent::ReorderFailed(playlist_id));
        }
    }

    /// Writes a queued local playlist removal through its captured local client after every
    /// configured music folder was removed, so the edit still lands in the shared playlist store.
    fn write_detached_local_rows(
        &mut self,
        hold: usize,
        playlist_id: ItemId,
        tracks: Arc<[TrackId]>,
        client: Arc<dyn MusicApi>,
        scan: u64,
        cx: &mut Context<Self>,
    ) {
        let written = playlist_id.clone();
        let io = self.io.clone();
        self.playlist_shelf = Shelf::Local;
        self.playlist_task = Some(cx.spawn(async move |this, cx| {
            let result = join(io.spawn(async move {
                client
                    .remove_tracks_from_playlist(written.as_str(), &texts(&tracks))
                    .await
            }))
            .await;
            this.update(cx, |this, cx| {
                this.playlist_task = None;
                match result {
                    Ok(()) => {
                        this.held_rows_written(hold, Ok(LocalCoverUpdate::Refresh), scan, cx);
                    }
                    Err(error) => {
                        log::warn!("library: cannot remove track from playlist: {error:#}");
                        if music::Gone::of(&error) {
                            if this.playlist(&playlist_id).is_some() {
                                Toasts::show(Outcome::Failed, "toast-playlist-gone", cx);
                                this.forget_playlist(&playlist_id, cx);
                            }
                        } else {
                            Toasts::show(Outcome::Failed, "toast-playlist-failed", cx);
                        }
                        this.held_rows_written(hold, Err(()), scan, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Settles a held row removal once the provider answers, and writes the next one. Rows the
    /// provider kept come back on the pages that left them out; a local removal from an earlier
    /// folder set refreshes the new scan without applying stale counts or row selections.
    fn held_rows_written(
        &mut self,
        hold: usize,
        written: Result<LocalCoverUpdate, ()>,
        scan: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some(held) = self.held_rows.finish(hold) {
            let shelf = Shelf::of(&held.playlist);
            if self.epochs[shelf.slot()] == held.epoch {
                match written {
                    Ok(cover) => {
                        let tracks = distinct(&held.rows);
                        self.note_removed(&held.playlist, tracks, 0, cx);
                        self.apply_local_cover(&held.playlist, cover, scan, cx);
                    }
                    Err(()) => {
                        // Keep the restored rows and the provider failure visible at quit.
                        let cancelled = self.quitting.take().is_some();
                        if self.reorders.remove(&held.playlist).is_some() {
                            cx.emit(LibraryEvent::ReorderFailed(held.playlist.clone()));
                        }
                        if !held.rows.is_empty() {
                            self.restore_rows(held.playlist, &held.rows, cx);
                        }
                        if cancelled {
                            self.cancel_quit(cx);
                        }
                    }
                }
            } else if shelf.local() {
                let cancelled = written.is_err() && self.quitting.take().is_some();
                if written.is_err() && self.reorders.remove(&held.playlist).is_some() {
                    cx.emit(LibraryEvent::ReorderFailed(held.playlist.clone()));
                }
                self.reading.remove(&held.playlist);
                self.contents.remove(&held.playlist);
                if let Some(catalog) = self.session.read(cx).catalog(Shelf::Local) {
                    catalog.forget_ahead(&held.playlist);
                }
                if self.session.read(cx).client_of(Shelf::Local).is_some() {
                    cx.emit(LibraryEvent::PlaylistChanged(held.playlist));
                    self.refresh(Shelf::Local, cx);
                }
                if cancelled {
                    self.cancel_quit(cx);
                }
            }
        }
        self.write_held_rows(cx);
    }

    /// Drops the running playlist change unless it writes local playlists, which do not belong
    /// to the account, and answers whether such a local change is still running.
    fn drop_streaming_change(&mut self) -> bool {
        if self.playlist_task.is_some() && self.playlist_shelf.local() {
            return true;
        }
        self.playlist_task = None;
        false
    }

    /// Drops the streaming row removals as the account they were made under goes, so the next
    /// account never hears of them. A local write in flight goes again, unless `local_running`
    /// says its playlist change was kept and will settle it. With `signed_out`, the toasts of
    /// local removals go too, so those are written.
    fn forget_held_rows(&mut self, signed_out: bool, local_running: bool, cx: &mut Context<Self>) {
        self.rows_timer = None;
        for toast in self.held_rows.forget_streaming(signed_out, local_running) {
            Toasts::close(toast, cx);
        }
        self.write_held_rows(cx);
    }

    /// Closes Undo toasts for local row removals from an earlier folder set and writes them to
    /// the shared playlist store immediately.
    fn release_local_held_rows(&mut self, cx: &mut Context<Self>) {
        let local_epoch = self.epochs[Shelf::Local.slot()];
        for toast in self.held_rows.release_stale_local(local_epoch) {
            Toasts::close(toast, cx);
        }
        self.write_held_rows(cx);
    }

    /// Lets the provider hear at once of the rows still held back from a playlist, closing their
    /// toast, since a change counted from the page's rows needs them gone first.
    fn release_held_rows(&mut self, playlist_id: &ItemId, cx: &mut Context<Self>) {
        for toast in self.held_rows.release_playlist(playlist_id) {
            Toasts::close(toast, cx);
        }
        self.write_held_rows(cx);
    }

    /// Takes the order the listener left a playlist's page in. `seen` is the order the page
    /// showed before this move, and only the first one taken since the last write counts, since
    /// the provider has not seen the moves after it. Moves made close together are written as
    /// one change once the listener pauses. A failure emits `ReorderFailed` and a success
    /// `PlaylistReordered`.
    pub fn reorder_playlist(
        &mut self,
        playlist_id: ItemId,
        seen: Vec<TrackId>,
        wanted: Vec<TrackId>,
        cx: &mut Context<Self>,
    ) {
        // once an update swap or shutdown is under way, the order would never be written
        if !self.quit.accepts_removals() {
            log::warn!("library: cannot reorder a playlist while Musicat is quitting");
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            cx.emit(LibraryEvent::ReorderFailed(playlist_id));
            return;
        }
        if let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&playlist_id)) {
            catalog.forget_ahead(&playlist_id);
        }
        self.release_held_rows(&playlist_id, cx);
        self.reorders
            .entry(playlist_id)
            .and_modify(|pending| pending.wanted.clone_from(&wanted))
            .or_insert(PendingOrder { base: seen, wanted });
        let pause = match self.quit.is_draining() {
            true => Duration::ZERO,
            false => REORDER_PAUSE,
        };
        self.arm_reorders(pause, cx);
    }

    /// Whether a playlist change is running, so another one cannot start yet.
    pub fn playlist_busy(&self) -> bool {
        self.playlist_task.is_some()
    }

    /// The account generation of `shelf`, so a delayed edit can refuse to run after a switch.
    pub fn shelf_epoch(&self, shelf: Shelf) -> u64 {
        self.epochs[shelf.slot()]
    }

    /// Whether the playlist has a new order that is not written yet, or is being written.
    pub fn reordering(&self, playlist_id: &ItemId) -> bool {
        self.reorders.contains_key(playlist_id) || self.writing_order.as_ref() == Some(playlist_id)
    }

    /// Writes the next pending order after `after`, replacing any write already waiting.
    fn arm_reorders(&mut self, after: Duration, cx: &mut Context<Self>) {
        self.reorder_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            this.update(cx, |this, cx| {
                this.reorder_timer = None;
                this.write_reorder(cx);
            })
            .ok();
        }));
    }

    /// Writes one playlist's pending order, or tries again shortly when another change runs.
    fn write_reorder(&mut self, cx: &mut Context<Self>) {
        if self.playlist_task.is_some() {
            self.arm_reorders(REORDER_RETRY, cx);
            return;
        }
        let Some(id) = self.reorders.keys().next().cloned() else {
            return;
        };
        // the order was counted without the rows held back, so the provider drops them first
        if self.held_rows.has_pending(&id) {
            self.arm_reorders(REORDER_RETRY, cx);
            return;
        }
        let Some(PendingOrder { base, wanted }) = self.reorders.remove(&id) else {
            return;
        };
        let scan = self.local_scan;
        if base == wanted {
            self.reordered(id, Ok((wanted, LocalCoverUpdate::Unchanged)), scan, cx);
            if self.quit.is_draining() {
                self.write_held_rows(cx);
            }
            return;
        }
        let changed = id.clone();
        self.writing_order = Some(id.clone());
        let order = self.feature::<dyn PlaylistOrder>(Shelf::of(&id), cx);
        let started = self.mutate_playlist(
            PlaylistMutation {
                action: "reorder a playlist",
                done: None,
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |client| async move {
                let written = match order {
                    Some(order) => {
                        order
                            .reorder_playlist(id.as_str(), &texts(&base), &texts(&wanted))
                            .await
                    }
                    None => Err(anyhow::anyhow!("this provider cannot reorder a playlist")),
                };
                let outcome = match written {
                    Ok(()) => {
                        let cover = read_local_cover(&id, client.playlist(id.as_str())).await;
                        Ok((wanted, cover))
                    }
                    Err(error) => Err(error),
                };
                Ok(outcome)
            },
            move |this, written, cx| this.reordered(changed, written, scan, cx),
            cx,
        );
        if !started && let Some(id) = self.writing_order.take() {
            self.reorders.remove(&id);
            cx.emit(LibraryEvent::ReorderFailed(id));
            if !self.reorders.is_empty() && self.reorder_timer.is_none() {
                self.arm_reorders(REORDER_RETRY, cx);
            }
            self.fail_drain(cx);
        }
    }

    /// Both reordering and removing songs can change the first available artwork.
    fn apply_local_cover(
        &mut self,
        id: &ItemId,
        cover: LocalCoverUpdate,
        scan: u64,
        cx: &mut Context<Self>,
    ) {
        match cover {
            LocalCoverUpdate::Unchanged => {}
            LocalCoverUpdate::Updated {
                cover,
                cover_origin,
                modified_at,
            } if self.local_scan == scan => {
                let found = self.amend_playlist_quietly(id, |row| {
                    row.cover = cover;
                    row.cover_origin = cover_origin;
                    row.modified_at = modified_at;
                });
                if found {
                    cx.notify();
                }
                if !found || self.loading(Shelf::Local, LibraryPart::Playlists) {
                    self.refresh(Shelf::Local, cx);
                }
            }
            LocalCoverUpdate::Updated { .. } | LocalCoverUpdate::Refresh => {
                self.refresh(Shelf::Local, cx);
            }
        }
    }

    /// Settles a written order. The next order of the same playlist builds on what was written,
    /// while a failure drops it too, since it was counted from an order the provider never took.
    fn reordered(
        &mut self,
        id: ItemId,
        written: anyhow::Result<(Vec<TrackId>, LocalCoverUpdate)>,
        scan: u64,
        cx: &mut Context<Self>,
    ) {
        self.writing_order = None;
        match written {
            Ok((order, cover)) => {
                if let Some(next) = self.reorders.get_mut(&id) {
                    next.base = order;
                }
                self.apply_local_cover(&id, cover, scan, cx);
                self.refresh_managed_revision(&id, cx);
                cx.emit(LibraryEvent::PlaylistReordered(id));
            }
            Err(error) => {
                log::warn!("library: cannot reorder a playlist: {error:#}");
                self.fail_drain(cx);
                self.reorders.remove(&id);
                if music::Gone::of(&error) {
                    Toasts::show(Outcome::Failed, "toast-playlist-gone", cx);
                    self.forget_playlist(&id, cx);
                } else {
                    let key = match music::Conflict::of(&error) {
                        true => {
                            if Shelf::of(&id) == Shelf::Streaming {
                                self.relist(HashMap::from([(id.clone(), None)]), cx);
                            }
                            "toast-playlist-conflict"
                        }
                        false => "toast-playlist-failed",
                    };
                    Toasts::show(Outcome::Failed, key, cx);
                    cx.emit(LibraryEvent::ReorderFailed(id));
                }
            }
        }
        if !self.reorders.is_empty() && self.reorder_timer.is_none() {
            self.arm_reorders(REORDER_RETRY, cx);
        }
    }

    /// Drops the streaming orders not written yet, as the account they were made under goes
    /// away, while local ones stay queued. The write in flight goes with the playlist task the
    /// caller dropped, so its page loads again like the pages of the dropped orders.
    fn forget_reorders(&mut self, cx: &mut Context<Self>) {
        let dropped: Vec<ItemId> = self
            .reorders
            .keys()
            .filter(|id| !Shelf::of(id).local())
            .cloned()
            .collect();
        for id in &dropped {
            self.reorders.remove(id);
        }
        // A local order being written went on with its playlist change.
        let cancelled = self.writing_order.take_if(|id| !Shelf::of(id).local());
        self.reorder_timer = None;
        for id in dropped.into_iter().chain(cancelled) {
            cx.emit(LibraryEvent::ReorderFailed(id));
        }
        if !self.reorders.is_empty() {
            self.arm_reorders(REORDER_RETRY, cx);
        }
    }

    pub fn delete_playlist(&mut self, id: ItemId, cx: &mut Context<Self>) {
        let revision = self
            .playlist(&id)
            .and_then(|playlist| playlist.revision.clone());
        self.delete_playlist_at(id, revision, cx);
    }

    /// Deletes playlist `id`, sending `base_revision` through [`PlaylistManagement`] when the
    /// provider manages revisions, or falling back to `MusicApi::delete_playlist` otherwise.
    pub fn delete_playlist_at(
        &mut self,
        id: ItemId,
        base_revision: Option<Vec<u8>>,
        cx: &mut Context<Self>,
    ) {
        let deleted = id.clone();
        let shelf = Shelf::of(&id);
        let management = self
            .feature::<dyn PlaylistManagement>(shelf, cx)
            .filter(|management| management.manages(id.as_str()));
        self.mutate_playlist(
            PlaylistMutation {
                action: "delete playlist",
                done: Some("toast-playlist-deleted"),
                name: None,
                target: None,
                shelf,
                invalidated: vec![id.clone()],
            },
            move |client| async move {
                match management {
                    Some(management) => {
                        management
                            .delete_playlist(id.as_str(), base_revision.as_deref())
                            .await
                    }
                    None => client.delete_playlist(id.as_str()).await,
                }
            },
            move |this, _, cx| this.forget_playlist(&deleted, cx),
            cx,
        );
    }

    pub fn add_playlist_to_library(&mut self, playlist: Playlist, cx: &mut Context<Self>) {
        let id = playlist.id.clone();
        self.mutate_playlist(
            PlaylistMutation {
                action: "add playlist to library",
                done: Some("toast-playlist-added"),
                name: None,
                target: None,
                shelf: Shelf::of(&id),
                invalidated: vec![id.clone()],
            },
            move |client| async move { client.add_playlist_to_library(id.as_str()).await },
            move |this, _, cx| this.insert_playlist(playlist, cx),
            cx,
        );
    }

    pub fn remove_playlist_from_library(&mut self, id: ItemId, cx: &mut Context<Self>) {
        self.remove_playlists_from_library(vec![id], cx);
    }

    /// Takes playlists out of the library in one change, and reports it with an Undo that puts
    /// them back. They all have to sit on the shelf of the first. A failure after some went
    /// through stops the rest, and only the ones that went are reported.
    pub fn remove_playlists_from_library(&mut self, ids: Vec<ItemId>, cx: &mut Context<Self>) {
        let Some(first) = ids.first() else {
            return;
        };
        let shelf = Shelf::of(first);
        let ids: Vec<ItemId> = ids
            .into_iter()
            .filter(|id| Shelf::of(id) == shelf)
            .collect();
        let known: Vec<Playlist> = ids
            .iter()
            .filter_map(|id| self.playlist(id).cloned())
            .collect();
        self.mutate_playlist(
            PlaylistMutation {
                action: "remove playlist from library",
                done: None,
                name: None,
                target: None,
                shelf,
                invalidated: ids.clone(),
            },
            move |client| async move {
                each(ids, |id| {
                    let client = client.clone();
                    async move { client.remove_playlist_from_library(id.as_str()).await }
                })
                .await
            },
            move |this, removed, cx| {
                for id in &removed {
                    this.forget_playlist(id, cx);
                }
                let epoch = this.epochs[shelf.slot()];
                let gone: Vec<Removed> = known
                    .into_iter()
                    .filter(|playlist| removed.contains(&playlist.id))
                    .map(|playlist| Removed {
                        gone: Gone::Playlist(playlist),
                        epoch,
                    })
                    .collect();
                match gone.is_empty() {
                    true => Toasts::show(Outcome::Done, "toast-playlist-removed", cx),
                    false => this.raise(Family::Playlists, gone, cx),
                }
            },
            cx,
        );
    }

    /// Follows playlists again for an Undo, in one change, and brings back the pins that left
    /// with them.
    fn follow_again(&mut self, playlists: Vec<Playlist>, cx: &mut Context<Self>) {
        let Some(first) = playlists.first() else {
            return;
        };
        let shelf = Shelf::of(&first.id);
        let ids: Vec<ItemId> = playlists
            .iter()
            .map(|playlist| playlist.id.clone())
            .collect();
        self.mutate_playlist(
            PlaylistMutation {
                action: "add playlist to library",
                done: Some("toast-playlist-added"),
                name: None,
                target: None,
                shelf,
                invalidated: ids.clone(),
            },
            move |client| async move {
                each(ids, |id| {
                    let client = client.clone();
                    async move { client.add_playlist_to_library(id.as_str()).await }
                })
                .await
            },
            move |this, added, cx| {
                for playlist in playlists {
                    if !added.contains(&playlist.id) {
                        continue;
                    }
                    let id = playlist.id.clone();
                    this.insert_playlist(playlist, cx);
                    cx.emit(LibraryEvent::PlaylistBack(id));
                }
            },
            cx,
        );
    }

    /// A listed album, from the shelf's pages or its favorites.
    pub fn album(&self, id: &ItemId) -> Option<&Album> {
        let held = self.held(Shelf::of(id));
        held.ready()
            .and_then(|ready| ready.albums.find(id))
            .or_else(|| held.starred.albums.find(id))
    }

    pub fn holds(&self, playlist_id: &ItemId, track_id: &TrackId) -> Option<bool> {
        Some(
            self.contents
                .get(playlist_id)?
                .tracks
                .contains(track_id.membership_key().as_ref()),
        )
    }

    /// Gives each coverless streaming playlist the mosaic already on disk for it, and answers
    /// the ones still to build with their stamps. The list is written only when a mosaic is
    /// found, so a snapshot write holding it is not copied for nothing.
    fn adopt_mosaics(&mut self) -> Vec<(ItemId, u32)> {
        let Some(ready) = self.held_mut(Shelf::Streaming).ready_mut() else {
            return Vec::new();
        };
        let playlists = &mut ready.playlists;
        let cache = mosaic::cache();

        let mut wanted = Vec::new();
        let mut adopted = Vec::new();
        for (index, playlist) in playlists.iter().enumerate() {
            if playlist
                .cover
                .as_deref()
                .is_some_and(|cover| cache.available(cover))
            {
                continue;
            }
            let enough_tracks = playlist.track_count as usize >= mosaic::TILES;
            let cover = enough_tracks
                .then(|| cache.cached(&playlist.id, playlist.track_count))
                .flatten();
            if cover.is_none() && enough_tracks {
                wanted.push((playlist.id.clone(), playlist.track_count));
            }
            if cover.is_some() || playlist.cover.is_some() {
                adopted.push((index, cover));
            }
        }
        for (index, cover) in adopted {
            playlists[index].cover = cover;
        }

        wanted
    }

    fn build_mosaics(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<_> = self
            .adopt_mosaics()
            .into_iter()
            .filter(|(id, _)| !self.mosaics.contains_key(id) && !self.is_editable(id))
            .collect();
        let Some(client) = self.session.read(cx).client() else {
            return;
        };
        self.mosaics.extend(mosaic::fetch_covers(
            &self.io,
            client,
            wanted,
            Some(&READS),
            |this| &mut this.mosaics,
            |this, id, stamp, covers, cx| {
                if this.mosaic_stamp(&id) == Some(stamp) {
                    this.paint_mosaic(id, stamp, covers, cx);
                }
            },
            cx,
        ));
    }

    fn mosaic_stamp(&self, id: &ItemId) -> Option<u32> {
        let playlist = self.playlist(id)?;

        (playlist.cover.is_none() && playlist.track_count as usize >= mosaic::TILES)
            .then_some(playlist.track_count)
    }

    /// Whether the listener may change the tracks of the playlist `id`: one they own or
    /// collaborate on whose provider does not choose its tracks itself.
    pub fn is_editable(&self, id: &ItemId) -> bool {
        self.playlist(id).is_some_and(Playlist::takes_tracks)
    }

    fn paint_mosaic(
        &mut self,
        id: ItemId,
        stamp: u32,
        covers: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if covers.len() < mosaic::TILES {
            self.mosaics.remove(&id);
            return;
        }

        let task = mosaic::paint(
            &self.io,
            id.clone(),
            stamp,
            covers,
            |this| &mut this.mosaics,
            Self::set_playlist_cover,
            cx,
        );
        self.mosaics.insert(id, task);
    }

    fn set_playlist_cover(&mut self, id: &ItemId, cover: String) {
        self.amend_playlist_quietly(id, |playlist| playlist.cover = Some(cover));
    }

    /// Reads the contents of every editable playlist on a shelf that is not known yet. A local
    /// playlist is always re-read, since its contents change without a mutation here.
    pub fn read_playlists(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        let wanted: Vec<ItemId> = self
            .state(shelf)
            .playlists()
            .iter()
            .filter(|playlist| playlist.owned || playlist.collaborative)
            .map(|playlist| playlist.id.clone())
            .filter(|id| {
                (shelf.local() || !self.contents.contains_key(id)) && !self.reading.contains_key(id)
            })
            .collect();
        let Some(client) = self.session.read(cx).client_of(shelf) else {
            return;
        };
        self.read_contents(wanted, client, cx);
    }

    fn read_contents(
        &mut self,
        wanted: Vec<ItemId>,
        client: Arc<dyn MusicApi>,
        cx: &mut Context<Self>,
    ) {
        if wanted.is_empty() {
            return;
        }
        let keys = wanted.clone();
        let wanted: Vec<_> = wanted
            .into_iter()
            .map(|id| {
                let stamp = self.mosaic_stamp(&id);
                (id, stamp)
            })
            .collect();
        let requests: Vec<_> = wanted
            .iter()
            .map(|(id, stamp)| (id.to_string(), stamp.map_or(0, |_| mosaic::TILES)))
            .collect();
        let task = Rc::new_cyclic(|batch| {
            let batch = batch.clone();
            self.io.load(
                async move {
                    let _turn = READS.acquire().await;
                    Ok(client.playlist_memberships(&requests).await)
                },
                move |this, listed, cx| {
                    let Some(batch) = batch.upgrade() else { return };
                    let mut listed = listed
                        .unwrap_or_else(|error| {
                            log::warn!("library: cannot read playlist membership: {error:#}");
                            Vec::new()
                        })
                        .into_iter();
                    for (id, requested_stamp) in wanted {
                        let result = listed.next();
                        if !this
                            .reading
                            .get(&id)
                            .is_some_and(|task| Rc::ptr_eq(task, &batch))
                        {
                            continue;
                        }
                        this.reading.remove(&id);
                        match result {
                            Some(Ok(membership)) => {
                                if !this.mosaics.contains_key(&id)
                                    && let Some(stamp) = requested_stamp
                                    && this.mosaic_stamp(&id) == Some(stamp)
                                {
                                    this.paint_mosaic(id.clone(), stamp, membership.covers, cx);
                                }
                                // the provider still lists rows held back from it
                                let mut saved =
                                    Membership::new(membership.tracks, membership.revision);
                                for held in this.withheld(&id) {
                                    saved.remove(&held);
                                }
                                this.contents.insert(id, saved);
                            }
                            Some(Err(error)) => {
                                log::warn!("library: cannot read a playlist: {error:#}")
                            }
                            None => {}
                        }
                    }
                    cx.notify();
                },
                cx,
            )
        });
        self.reading
            .extend(keys.into_iter().map(|id| (id, task.clone())));
    }

    pub fn playlist(&self, id: &ItemId) -> Option<&Playlist> {
        self.held(Shelf::of(id)).ready()?.playlists.find(id)
    }

    fn playlists_mut(&mut self, id: &ItemId) -> Option<&mut Rows<Playlist>> {
        self.held_mut(Shelf::of(id))
            .ready_mut()
            .map(|ready| &mut ready.playlists)
    }

    /// Runs one playlist change on the provider, and answers whether it started. Another change
    /// still running, a new order of the playlist not written yet, or no account to make it with
    /// turns it away with a toast. A waiting order is then written at once, so a retry works.
    fn mutate_playlist<F, R, T, A>(
        &mut self,
        mutation_info: PlaylistMutation,
        mutation: F,
        on_done: A,
        cx: &mut Context<Self>,
    ) -> bool
    where
        F: FnOnce(Arc<dyn MusicApi>) -> R + Send + 'static,
        R: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
        A: FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    {
        self.mutate_playlist_result(
            mutation_info,
            mutation,
            |this, result, cx| {
                if let Ok(outcome) = result {
                    on_done(this, outcome, cx);
                }
            },
            cx,
        )
    }

    fn mutate_playlist_result<F, R, T, A>(
        &mut self,
        mutation_info: PlaylistMutation,
        mutation: F,
        on_result: A,
        cx: &mut Context<Self>,
    ) -> bool
    where
        F: FnOnce(Arc<dyn MusicApi>) -> R + Send + 'static,
        R: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
        A: FnOnce(&mut Self, Result<T, ()>, &mut Context<Self>) + 'static,
    {
        let PlaylistMutation {
            action,
            done,
            name,
            target,
            invalidated,
            shelf,
        } = mutation_info;
        // once an update swap or shutdown is under way, a new change would be abandoned
        if !self.quit.accepts_removals() {
            log::warn!("library: cannot {action} while Musicat is quitting");
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            on_result(self, Err(()), cx);
            return false;
        }
        if self.playlist_task.is_some() {
            log::warn!("library: cannot {action} while another change is running");
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            on_result(self, Err(()), cx);
            return false;
        }
        if invalidated.iter().any(|id| self.reorders.contains_key(id)) {
            log::warn!("library: cannot {action} before the new order of the playlist is written");
            Toasts::show(Outcome::Failed, "toast-playlist-busy", cx);
            self.arm_reorders(Duration::ZERO, cx);
            on_result(self, Err(()), cx);
            return false;
        }
        if self.refuse_guest(shelf, cx) {
            log::debug!("library: cannot {action} as a guest");
            on_result(self, Err(()), cx);
            return false;
        }
        let Some(client) = self.session.read(cx).client_of(shelf) else {
            log::warn!("library: cannot {action} while signed out");
            Toasts::show(Outcome::Failed, "toast-playlist-signed-out", cx);
            on_result(self, Err(()), cx);
            return false;
        };
        // A read ahead of a press that lands while the change runs holds the rows from before
        // it, so the reads are fenced off as it starts and again once the provider answered.
        let catalog = self.session.read(cx).catalog(shelf);
        if let Some(catalog) = &catalog {
            invalidated.iter().for_each(|id| catalog.forget_ahead(id));
        }
        let stale = invalidated.clone();
        // Add and Move list the destination first. Error recovery must target the same
        // local rows even if a rescan renames them or a newer removal joins the toast.
        let epoch = self.epochs[shelf.slot()];
        let targets = invalidated
            .first()
            .filter(|_| shelf.local())
            .map(|id| self.held_targets(id))
            .unwrap_or_default();
        let before = self.held_rows.next;
        let io = self.io.clone();
        self.playlist_shelf = shelf;
        // an import writing one of these playlists finishes its one write first
        let gated: Vec<ItemId> = match shelf.local() {
            true => Vec::new(),
            false => invalidated.clone(),
        };
        self.playlist_task = Some(cx.spawn(async move |this, cx| {
            let result = join(io.spawn(async move {
                let _held = crate::gate::hold(&gated).await;
                let result = mutation(client).await;
                if let Some(catalog) = catalog {
                    stale.iter().for_each(|id| catalog.forget_ahead(id));
                }
                result
            }))
            .await;
            this.update(cx, |this, cx| {
                this.playlist_task = None;
                match result {
                    Ok(outcome) => {
                        for id in &invalidated {
                            this.local_reconcile_tasks.remove(id);
                        }
                        on_result(this, Ok(outcome), cx);
                        match (done, name) {
                            (Some(done), Some(name)) => {
                                Toasts::linked(Outcome::Done, done, name, target, cx)
                            }
                            (Some(done), None) => Toasts::show(Outcome::Done, done, cx),
                            (None, _) => {}
                        }
                    }
                    Err(error) => {
                        log::warn!("library: cannot {action}: {error:#}");
                        this.fail_drain(cx);
                        let partial_add = error.is::<music::PartialAddition>();
                        let partial_move = error.is::<PartialPlaylistMove>();
                        let partial = partial_add || partial_move;
                        if music::Gone::of(&error)
                            && invalidated.len() == 1
                            && !partial
                            && !error.is::<MoveRecovery>()
                            && !error.is::<DestinationWrite>()
                        {
                            Toasts::show(Outcome::Failed, "toast-playlist-gone", cx);
                            if let Some(id) = invalidated.into_iter().next() {
                                this.forget_playlist(&id, cx);
                            }
                        } else {
                            let conflict = music::Conflict::of(&error);
                            let moved = error.downcast_ref::<DestinationWrite>();
                            let (outcome, key) =
                                if let Some(recovery) = error.downcast_ref::<MoveRecovery>() {
                                    let key = match recovery.restored {
                                        true => "toast-move-restored",
                                        false => "toast-move-unconfirmed",
                                    };
                                    (Outcome::Failed, key)
                                } else if moved.is_some() {
                                    (Outcome::Failed, "toast-move-unconfirmed")
                                } else if partial_add {
                                    (Outcome::Warning, "toast-playlist-add-partly")
                                } else if conflict {
                                    (Outcome::Failed, "toast-playlist-conflict")
                                } else {
                                    let key = music::cover::unusable(&error)
                                        .map_or("toast-playlist-failed", cover_problem);
                                    (Outcome::Failed, key)
                                };
                            Toasts::show(outcome, key, cx);
                            let stale_local = shelf.local() && this.epochs[shelf.slot()] != epoch;
                            let recover =
                                |this: &mut Self,
                                 id: &ItemId,
                                 tracks: &[TrackId],
                                 restore: bool,
                                 cx: &mut Context<Self>| {
                                    if stale_local {
                                        this.cancel_stale_targets(id, tracks, &targets, before, cx);
                                    } else if restore {
                                        this.take_back_targets(id, tracks, &targets, before, cx);
                                    } else {
                                        this.forget_replaced_targets(
                                            id, tracks, &targets, before, cx,
                                        );
                                    }
                                };
                            if let Some(back) = error.downcast_ref::<Readds>()
                                && let Some(id) = invalidated.first()
                            {
                                if !back.restore.is_empty() {
                                    recover(this, id, &back.restore, true, cx);
                                }
                                if !back.append.is_empty() {
                                    recover(this, id, &back.append, false, cx);
                                }
                            }
                            // Protect the destination independently of the source outcome.
                            let protected = if let Some(added) = moved {
                                Some((&added.playlist, added.tracks.as_slice()))
                            } else if let Some(added) =
                                error.downcast_ref::<music::PartialAddition>()
                                && let [id] = invalidated.as_slice()
                            {
                                Some((id, added.0.as_slice()))
                            } else {
                                None
                            };
                            if let Some((id, tracks)) = protected {
                                recover(this, id, tracks, false, cx);
                                this.contents.remove(id);
                                this.reading.remove(id);
                            }
                            // Keep known failures in place. An interrupted response may
                            // follow a committed write, so read again without replaying it.
                            let uncertain = error.is::<music::UnconfirmedPlaylistWrite>();
                            if partial || uncertain {
                                for id in &invalidated {
                                    this.contents.remove(id);
                                    this.reading.remove(id);
                                }
                            }
                            if partial {
                                this.read_playlists(shelf, cx);
                            }
                            if (partial || conflict)
                                && shelf == Shelf::Streaming
                                && !invalidated.is_empty()
                            {
                                let changed =
                                    invalidated.iter().cloned().map(|id| (id, None)).collect();
                                this.relist(changed, cx);
                            }
                            if uncertain
                                || protected.is_some()
                                || (stale_local && error.is::<Readds>())
                            {
                                this.retry_playlists(shelf, cx);
                            }
                            let partial_removal = error.downcast_ref::<music::PartialRemoval>();
                            if let Some(partial_removal) = partial_removal
                                && let Some((id, removed)) =
                                    this.held_rows.confirm_prefix(partial_removal.0)
                            {
                                this.note_removed(&id, removed, 0, cx);
                                this.contents.remove(&id);
                                this.read_playlists(shelf, cx);
                            }
                            if !this.held_rows.is_writing()
                                || uncertain
                                || conflict
                                || partial_removal.is_some()
                            {
                                for id in invalidated {
                                    cx.emit(LibraryEvent::PlaylistChanged(id));
                                }
                            }
                        }
                        on_result(this, Err(()), cx);
                    }
                }
                // a quit waiting on this change goes on once it is done
                if this.quit.is_draining() {
                    this.write_held_rows(cx);
                }
                cx.notify();
            })
            .ok();
        }));
        true
    }

    /// Shows a folder change the provider confirmed and keeps it for the outline reads that
    /// come before the provider lists it.
    fn confirm(&mut self, shelf: Shelf, change: OutlineChange) {
        let held = self.held_mut(shelf);
        held.outline.apply(&change);
        held.unlisted.push((Instant::now(), change));
    }

    /// Runs one folder write on `shelf` through the same guard as a playlist change, then hands
    /// `on_result` its outcome. `toast` names the action for the log, the toast shown once it
    /// is done and the folder that toast links to. Nothing runs where the provider cannot
    /// change folders, since no menu offers it there.
    fn write_folders<F, R, T>(
        &mut self,
        shelf: Shelf,
        (action, done, name): (&'static str, &'static str, Option<String>),
        write: F,
        on_result: impl FnOnce(&mut Self, Result<T, ()>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(Arc<dyn FolderEdits>) -> R + Send + 'static,
        R: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let Some(edits) = self.feature::<dyn FolderEdits>(shelf, cx) else {
            return;
        };
        let mutation = PlaylistMutation {
            action,
            done: Some(done),
            name,
            target: None,
            invalidated: Vec::new(),
            shelf,
        };
        self.mutate_playlist_result(mutation, move |_| write(edits), on_result, cx);
    }

    /// Whether a change to `shelf` comes from a guest session, which can browse and play but not
    /// change anything on the account. A local shelf with a library of its own still takes the
    /// change. A refusal tells the listener to sign in, and the caller stops before asking.
    fn refuse_guest(&self, shelf: Shelf, cx: &mut Context<Self>) -> bool {
        let session = self.session.read(cx);
        if !session.guest() || (shelf.local() && session.client_of(shelf).is_some()) {
            return false;
        }
        let Some(provider) = session.provider_name() else {
            return false;
        };
        let toast = Toast::new(Outcome::Failed, "toast-guest-refused").name(provider);
        Toasts::post(toast, cx);
        true
    }

    fn insert_playlist(&mut self, playlist: Playlist, cx: &mut Context<Self>) {
        self.mark_roster(Shelf::of(&playlist.id));
        let Some(playlists) = self.playlists_mut(&playlist.id) else {
            return;
        };
        playlists.retain(|known| known.id != playlist.id);
        playlists.push(playlist);
        cx.notify();
    }

    /// Takes out a listed playlist the provider answered is gone, as a deletion confirmed by
    /// the provider does, without asking the provider anything. Says whether the library listed
    /// it; one it does not list is left alone.
    pub fn playlist_gone(&mut self, id: &ItemId, cx: &mut Context<Self>) -> bool {
        if self.playlist(id).is_none() {
            return false;
        }
        self.forget_playlist(id, cx);
        true
    }

    /// Forgets a playlist on the shelf and in the pin snapshot, notifying listeners of its removal.
    fn forget_playlist(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        self.local_reconcile_tasks.remove(id);
        // rows held back from a playlist that has gone have nowhere to be written
        for toast in self.held_rows.forget_playlist(id) {
            Toasts::close(toast, cx);
        }
        self.reading.remove(id);
        self.contents.remove(id);
        if let Some(targets) = self.pin_targets.as_mut() {
            targets.retain(|target| target.kind != PinTargetKind::Playlist || target.id != *id);
        }
        cx.emit(LibraryEvent::PlaylistGone(id.to_owned()));
        self.confirm(Shelf::of(id), OutlineChange::Forget(id.clone()));
        self.drop_playlist(id, cx);
    }

    /// Updates a listed playlist from a freshly loaded or updated snapshot, preserving its new
    /// revision along with any cover or visibility the snapshot omitted.
    pub fn sync_playlist(&mut self, fresh: &Playlist, cx: &mut Context<Self>) {
        self.sync_playlist_tracks(fresh, None, cx);
    }

    /// Updates a listed playlist from a freshly loaded page, adjusting its track count against
    /// `complete_tracks` when the full list is available so rows already absent are not
    /// subtracted twice.
    pub fn sync_playlist_tracks(
        &mut self,
        fresh: &Playlist,
        complete_tracks: Option<&[Track]>,
        cx: &mut Context<Self>,
    ) {
        let local_scan = fresh
            .id
            .is_local()
            .then(|| self.local_scan_id(cx))
            .flatten();
        self.sync_playlist_snapshot(fresh, false, complete_tracks, local_scan, cx);
    }

    /// Same as [`Self::sync_playlist_tracks`], tagging a local read with the scan id that produced
    /// `complete_tracks` so mismatched reads never release pending local holds.
    pub(crate) fn sync_playlist_tracks_for_scan(
        &mut self,
        fresh: &Playlist,
        complete_tracks: Option<&[Track]>,
        local_scan: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.sync_playlist_snapshot(fresh, false, complete_tracks, local_scan, cx);
    }

    fn sync_playlist_with_cover(
        &mut self,
        fresh: &Playlist,
        replace_cover: bool,
        complete_tracks: Option<&[Track]>,
        cx: &mut Context<Self>,
    ) {
        let local_scan = fresh
            .id
            .is_local()
            .then(|| self.local_scan_id(cx))
            .flatten();
        self.sync_playlist_snapshot(fresh, replace_cover, complete_tracks, local_scan, cx);
    }

    fn sync_playlist_snapshot(
        &mut self,
        fresh: &Playlist,
        replace_cover: bool,
        complete_tracks: Option<&[Track]>,
        local_scan: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tracks) = complete_tracks
            && self.reconcile_holds_for_scan(
                &fresh.id,
                tracks,
                local_scan,
                ReconcileSnapshot::Detail(Box::new(fresh.clone()), replace_cover),
                cx,
            )
        {
            return;
        }
        let mut adjusted = fresh.clone();
        if complete_tracks.is_none() && self.defer_partial_count(&fresh.id) {
            return;
        }
        adjusted.track_count =
            self.adjusted_playlist_count(&fresh.id, fresh.track_count, complete_tracks);
        self.sync_playlist_adjusted(&adjusted, replace_cover, cx);
    }

    fn sync_playlist_adjusted(
        &mut self,
        fresh: &Playlist,
        replace_cover: bool,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        self.amend_playlist_quietly(&fresh.id, |listed| {
            let updated = merged_playlist(listed, fresh, replace_cover);
            if *listed != updated {
                *listed = updated;
                changed = true;
            }
        });
        if changed {
            cx.notify();
        }
    }

    /// Restores the automatic mosaic for a streaming playlist whose custom cover was removed,
    /// adopting any cached mosaic on disk or painting one from `detail.tracks`.
    fn restore_playlist_mosaic(&mut self, detail: &PlaylistDetail, cx: &mut Context<Self>) {
        let id = &detail.playlist.id;
        self.mosaics.remove(id);
        if Shelf::of(id) != Shelf::Streaming {
            return;
        }
        let stamp = detail.playlist.track_count;
        if (stamp as usize) < mosaic::TILES {
            return;
        }
        if let Some(cached) = mosaic::cache().cached(id, stamp) {
            self.set_playlist_cover(id, cached);
            cx.notify();
            return;
        }
        let covers = music::distinct_covers(&detail.tracks, mosaic::TILES);
        if covers.len() >= mosaic::TILES {
            self.paint_mosaic(id.clone(), stamp, covers, cx);
        } else if detail.continuation.is_some()
            && let Some(client) = self.session.read(cx).client()
        {
            self.mosaics.extend(mosaic::fetch_covers(
                &self.io,
                client,
                vec![(id.clone(), stamp)],
                Some(&READS),
                |this| &mut this.mosaics,
                |this, id, stamp, covers, cx| {
                    if this.mosaic_stamp(&id) == Some(stamp) {
                        this.paint_mosaic(id, stamp, covers, cx);
                    }
                },
                cx,
            ));
        }
    }

    /// Refreshes a managed streaming playlist's listing after a track write so its stored revision
    /// catches up to the server's new revision before a follow-up edit or delete.
    fn refresh_managed_revision(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        if Shelf::of(id) == Shelf::Streaming
            && self
                .feature::<dyn PlaylistManagement>(Shelf::Streaming, cx)
                .is_some_and(|management| management.manages(id.as_str()))
        {
            self.relist(HashMap::from([(id.clone(), None)]), cx);
        }
    }

    fn drop_playlist(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        self.mark_roster(Shelf::of(id));
        let Some(playlists) = self.playlists_mut(id) else {
            return;
        };
        playlists.retain(|playlist| playlist.id != *id);
        cx.notify();
    }

    fn amend_playlist(
        &mut self,
        id: &ItemId,
        amend: impl FnOnce(&mut Playlist),
        cx: &mut Context<Self>,
    ) {
        if self.amend_playlist_quietly(id, |playlist| {
            amend(playlist);
            playlist.revision = None;
        }) {
            cx.notify();
        }
    }

    fn amend_playlist_quietly(&mut self, id: &ItemId, amend: impl FnOnce(&mut Playlist)) -> bool {
        let Some(playlists) = self.playlists_mut(id) else {
            return false;
        };
        let Some(playlist) = playlists.iter_mut().find(|playlist| playlist.id == *id) else {
            return false;
        };
        amend(playlist);
        true
    }

    /// Shows a like, or the taking back of one, made in another of the account's apps, without
    /// asking the provider again. `track` comes with a like; an unlike needs only `id`. A change
    /// still on its way from this app wins.
    pub fn liked_elsewhere(&mut self, id: &TrackId, track: Option<Track>, cx: &mut Context<Self>) {
        if self.pending.contains_key(id) {
            return;
        }
        match track {
            Some(_) if self.saved(id) => return,
            Some(mut track) => {
                track.added_at = Some(stamp());
                self.set_saved(track, true);
                cx.emit(LibraryEvent::TrackSaved);
            }
            None => {
                if let Some(track) = <Track as Savable>::saved_now(self, id) {
                    self.set_saved(track, false);
                }
                // A warmed collection may contain a song the shelf hasn't loaded yet.
                cx.emit(LibraryEvent::TrackUnsaved);
            }
        }
        cx.notify();
    }

    fn set_saved(&mut self, track: Track, saved: bool) {
        let Some(id) = track.id.clone() else {
            return;
        };
        let asked = self.pending.contains_key(&id);
        let Some(shelf) = Shelf::of_track(&id) else {
            return;
        };
        let held = self.held_mut(shelf);
        let arrival = held.arrival.unwrap_or(Arrival::OldestFirst);
        held.edits.retain(|(edited, _)| *edited != id);
        if asked || held.reading_favorites() {
            held.edits.push((id.clone(), saved.then(|| track.clone())));
        }
        let Some(favorites) = held.favorites_mut() else {
            return;
        };
        let tracks = favorites.tracks;
        let same = |held: &Track| held.id.as_ref() == Some(&id);
        match saved {
            true if !tracks.iter().any(same) => arrival.admit(tracks, track),
            false => tracks.retain(|held| !same(held)),
            _ => {}
        }
    }

    /// Writes a batch of favorite changes onto one shelf in a single pass.
    fn set_saved_all(&mut self, shelf: Shelf, changes: &[(Track, Option<Track>)]) {
        let changed: HashSet<&TrackId> = changes
            .iter()
            .filter_map(|(track, _)| track.id.as_ref())
            .collect();
        let held = self.held_mut(shelf);
        let arrival = held.arrival.unwrap_or(Arrival::OldestFirst);
        held.edits.retain(|(edited, _)| !changed.contains(edited));
        // every change is out with the provider, so a load landing before its answer keeps it
        for (track, previous) in changes {
            if let Some(id) = &track.id {
                held.edits
                    .push((id.clone(), previous.is_none().then(|| track.clone())));
            }
        }
        let Some(favorites) = held.favorites_mut() else {
            return;
        };
        let tracks = favorites.tracks;
        tracks.retain(|track| !track.id.as_ref().is_some_and(|id| changed.contains(id)));
        let adds = changes
            .iter()
            .filter(|(_, previous)| previous.is_none())
            .map(|(track, _)| track);
        match arrival {
            Arrival::OldestFirst => tracks.extend(adds.cloned()),
            Arrival::NewestFirst => {
                tracks.splice(0..0, adds.cloned().rev());
            }
        }
    }

    /// Reads again the songs, and with them the cover, of the playlist `id` an import just
    /// filled, the way the library's own edits of a playlist do. Its count first takes the
    /// `songs` the import knows it holds, so a mosaic is painted for that count rather than for
    /// the empty playlist the import made. One read of the playlist's songs; nothing when the
    /// library does not list the playlist yet, since its listing reads them once it lands. A
    /// mosaic painted for fewer songs, while the import was still writing or before an update,
    /// is dropped so the one for the songs it holds now is painted; its own picture stays.
    pub(crate) fn imported(&mut self, id: &ItemId, songs: u32, cx: &mut Context<Self>) {
        let cache = mosaic::cache();
        if !self.amend_playlist_quietly(id, |playlist| {
            playlist.track_count = playlist.track_count.max(songs);
            if playlist
                .cover
                .as_deref()
                .is_some_and(|cover| cache.painted(cover))
            {
                playlist.cover = None;
            }
        }) {
            return;
        }
        self.mosaics.remove(id);
        self.contents.remove(id);
        self.reading.remove(id);
        self.read_playlists(Shelf::of(id), cx);
        cx.notify();
    }

    /// Drops what is cached for the playlists another client changed, so their pages read
    /// again. Root-list changes refresh playlists and pins. Changes inside individual playlists
    /// refresh their summary rows.
    pub(crate) fn changed_elsewhere(
        &mut self,
        playlists: HashMap<ItemId, Option<Vec<u8>>>,
        library_changed: bool,
        list_changed: bool,
        cx: &mut Context<Self>,
    ) {
        let mut membership_only = false;
        for (id, revision) in &playlists {
            let membership_current = revision.as_ref().is_some_and(|revision| {
                self.contents.get(id).and_then(|row| row.revision.as_ref()) == Some(revision)
            });
            if !membership_current {
                self.reading.remove(id);
                self.contents.remove(id);
                membership_only |= revision.as_ref().is_some_and(|revision| {
                    self.playlist(id).and_then(|row| row.revision.as_ref()) == Some(revision)
                });
            }
            cx.emit(LibraryEvent::PlaylistChangedRemotely(
                id.clone(),
                revision.clone(),
            ));
        }
        if library_changed {
            self.refresh(Shelf::Streaming, cx);
            return;
        }
        if list_changed
            || self.pin_targets.as_deref().is_some_and(|pins| {
                pins.iter().any(|pin| {
                    pin.pinned
                        && pin.kind == PinTargetKind::Playlist
                        && playlists.contains_key(&pin.id)
                })
            })
        {
            self.sync_pin_targets(cx);
        }
        if membership_only && !list_changed {
            self.read_playlists(Shelf::Streaming, cx);
        }
        self.relist(
            if list_changed {
                HashMap::new()
            } else {
                playlists
            },
            cx,
        );
    }

    /// Reads the streaming shelf's playlists and coalesces notifications that arrive during a read.
    fn relist(&mut self, changed: HashMap<ItemId, Option<Vec<u8>>>, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client_of(Shelf::Streaming) else {
            return;
        };
        if self.relisting.is_some()
            || self
                .held(Shelf::Streaming)
                .awaited
                .contains(&LibraryPart::Playlists)
        {
            match self.pending_relist.as_mut() {
                Some(pending) if changed.is_empty() => pending.clear(),
                Some(pending) if !pending.is_empty() => pending.extend(changed),
                Some(_) => {}
                None => self.pending_relist = Some(changed),
            }
            return;
        }
        let selected = !changed.is_empty();
        if !matches!(self.held(Shelf::Streaming).state, LibraryState::Ready(_)) {
            return;
        }
        // a whole list read follows a change to the rootlist, which is where folders live
        if !selected {
            self.read_outline(Shelf::Streaming, cx);
        }
        let held = self.held_mut(Shelf::Streaming);
        let ids: Vec<_> = held
            .state
            .playlists()
            .iter()
            .filter(|playlist| {
                changed
                    .get(&playlist.id)
                    .is_some_and(|revision| revision.is_none() || playlist.revision != *revision)
            })
            .map(|playlist| playlist.id.clone())
            .collect();
        if selected && ids.is_empty() {
            return;
        }
        held.stale.insert(LibraryPart::Playlists);
        let started = self.held_rows.generation;
        self.relisting = Some(self.io.load(
            async move {
                let texts: Vec<String> = ids.iter().map(ItemId::to_string).collect();
                if selected && let Some(snapshots) = client.playlist_snapshots(texts).await {
                    let returned: HashSet<&ItemId> = snapshots.iter().map(|row| &row.id).collect();
                    if ids.iter().all(|id| returned.contains(id)) {
                        return Ok((true, snapshots));
                    }
                }
                client.playlists().await.map(|playlists| (false, playlists))
            },
            move |this, loaded, cx| {
                this.relisting = None;
                // a failed read leaves the playlists on screen as they were, with no problem
                // noted that only a full refresh would clear
                match loaded {
                    Ok((true, snapshots)) => this.land_playlist_snapshots(snapshots, started, cx),
                    // read the whole list again as the next relist, so it stays in turn
                    Ok((false, _)) if this.outdated_listing(Shelf::Streaming, started) => {
                        this.pending_relist = Some(HashMap::new());
                    }
                    Ok((false, mut playlists)) => {
                        if !this.adjust_playlists(Shelf::Streaming, &mut playlists, started, cx) {
                            return;
                        }
                        this.land(Shelf::Streaming, Landed::Playlists(Ok(playlists)), cx);
                    }
                    Err(error) => {
                        log::warn!("library: cannot read the changed playlists: {error:#}");
                        this.held_mut(Shelf::Streaming)
                            .stale
                            .remove(&LibraryPart::Playlists);
                    }
                }
                if let Some(changed) = this.pending_relist.take() {
                    this.relist(changed, cx);
                }
            },
            cx,
        ));
    }

    /// Updates only rows that arrived and keeps root-list visibility on each row.
    fn land_playlist_snapshots(
        &mut self,
        mut snapshots: Vec<Playlist>,
        started: u64,
        cx: &mut Context<Self>,
    ) {
        if snapshots.is_empty() {
            self.held_mut(Shelf::Streaming)
                .stale
                .remove(&LibraryPart::Playlists);
            return;
        }
        if !self.adjust_playlists(Shelf::Streaming, &mut snapshots, started, cx) {
            return;
        }
        let mut snapshots: HashMap<_, _> = snapshots
            .into_iter()
            .map(|playlist| (playlist.id.clone(), playlist))
            .collect();
        let playlists = self
            .state(Shelf::Streaming)
            .playlists()
            .iter()
            .map(|previous| {
                let Some(mut updated) = snapshots.remove(&previous.id) else {
                    return previous.clone();
                };
                updated.public = previous.public;
                updated
            })
            .collect();
        self.land(Shelf::Streaming, Landed::Playlists(Ok(playlists)), cx);
    }

    /// Loads a shelf again from its provider. A shelf that is showing rows keeps them, each part
    /// until all of its new rows have arrived, and its old problems are dropped so the fresh rows
    /// can be snapshotted. Asked while a load is under way, it runs once that load ends, so a
    /// burst of refreshes reads the provider twice at most.
    pub fn refresh(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        if self.held(shelf).loading() {
            self.refresh_after_load(shelf, cx);
            return;
        }
        self.refresh_now(shelf, cx);
    }

    /// Refreshes `shelf` once its load under way has ended. Asked again before then, it changes
    /// nothing. A new load drops the wait, since it reads everything the refresh would, and so
    /// does clearing the shelf on a sign-out.
    fn refresh_after_load(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        if self.held(shelf).again.is_some() {
            return;
        }
        let wait = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LOAD_CHECK).await;
                match this.read_with(cx, |this, _| this.held(shelf).loading()) {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(_) => return,
                }
            }
            this.update(cx, |this, cx| {
                this.held_mut(shelf).again = None;
                this.refresh_now(shelf, cx);
            })
            .ok();
        });
        self.held_mut(shelf).again = Some(wait);
    }

    /// Refreshes `shelf` at once, replacing any load under way.
    fn refresh_now(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        if shelf == Shelf::Streaming {
            self.sync_pin_targets(cx);
        }
        let held = self.held_mut(shelf);
        if let LibraryState::Ready(ready) = &mut held.state {
            ready.problems.clear();
            held.stale = LibraryPart::ALL.into_iter().collect();
        }
        self.load(shelf, cx);
    }

    /// Drops what a shelf shows and loads it again from its provider, so the page goes back to
    /// its loading state until the new rows land. This is the Refresh a user asks for, while
    /// `refresh` is the quiet one that keeps rows on screen. The local shelf is only as fresh as
    /// the last scan, so its folders are scanned again first and the shelf loads once that lands.
    /// Asked while a load is under way, it becomes a refresh once that load ends rather than a
    /// second read of the whole library beside it. A rescan goes ahead at once, since it replaces
    /// the scan under way.
    pub fn reload(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        let rescan = shelf == Shelf::Local && !self.session.read(cx).local_paths().is_empty();
        if !rescan && self.held(shelf).loading() {
            self.refresh_after_load(shelf, cx);
            return;
        }
        self.held_mut(shelf).stale.clear();
        match shelf {
            Shelf::Streaming => self.sync_pin_targets(cx),
            Shelf::Local if !self.session.read(cx).local_paths().is_empty() => {
                self.rescan_local(ScanDepth::Refresh, cx);
                return;
            }
            Shelf::Local => {}
        }
        self.load(shelf, cx);
    }

    /// Loads a shelf from its provider. A `Saved` shape reads the `saved_*` lists; a `Catalog`
    /// shape reads the `all_*` lists and the `saved_*` ones beside them for hearts and filters.
    /// Rows a snapshot primed stay on screen while this runs, each part until all of its own rows
    /// arrive, and so do the rows a refresh finds on screen; a shelf with nothing on it goes back
    /// to loading. The favorites stay up either way until the new ones land, so a Favorites only
    /// filter shows what it showed before rather than nothing. Edits in flight carry on through a
    /// load; only a new sign-in drops them.
    fn load(&mut self, shelf: Shelf, cx: &mut Context<Self>) {
        // a full load lands the playlists too, and two of them would list each one twice
        if shelf == Shelf::Streaming {
            self.relisting = None;
            self.pending_relist = None;
        }
        let session = self.session.read(cx);
        let Some(client) = session.client_of(shelf) else {
            return;
        };
        let shape = session.shape_of(shelf);
        let arrival = session
            .features_of(shelf)
            .get::<SongArrival>()
            .map(|arrival| arrival.0);

        // a change whose request is still out may be missed by the read about to start; one
        // the provider has answered is in what it reads
        let asked: HashSet<TrackId> = self.pending.keys().cloned().collect();
        let owner = self.scope_of(shelf, cx);
        let held = self.held_mut(shelf);
        held.adopt_owner(shelf, shape, owner);
        held.retry_listing = false;
        held.shape = shape;
        held.arrival = arrival;
        held.started = Some(Instant::now());
        held.again = None;
        held.edits.retain(|(id, _)| asked.contains(id));
        held.awaited = LibraryPart::ALL.to_vec();
        held.starring = shape.is_catalog();
        match held.stale.is_empty() {
            true => {
                held.state = LibraryState::Loading;
                held.expected.clear();
            }
            false => {
                for part in LibraryPart::ALL {
                    if !held.stale.contains(&part) {
                        held.expected.remove(&part);
                        empty(&mut held.state, part);
                    }
                }
            }
        }
        cx.notify();
        self.read_outline(shelf, cx);

        let tracks = client.clone();
        let playlists = client.clone();
        let albums = client.clone();
        let artists = client.clone();
        let (albums_out, albums_in) = oneshot::channel();
        let mut tasks = vec![
            self.stream(
                shelf,
                LibraryPart::Tracks,
                async move {
                    match shape {
                        Shape::Saved => match tracks.saved_collection_paged().await {
                            Some(pages) => {
                                albums_out.send(Some(pages.albums)).ok();
                                Ok(pages.tracks)
                            }
                            None => {
                                albums_out.send(None).ok();
                                tracks.saved_tracks_paged().await
                            }
                        },
                        Shape::Catalog(_) => tracks.all_tracks_paged().await,
                    }
                },
                Landed::Tracks,
                cx,
            ),
            self.playlist_listing(shelf, playlists, cx),
            self.stream(
                shelf,
                LibraryPart::Albums,
                async move {
                    match shape {
                        Shape::Saved => match albums_in.await? {
                            Some(pages) => Ok(pages),
                            None => albums.saved_albums_paged().await,
                        },
                        Shape::Catalog(_) => albums.all_albums_paged().await,
                    }
                },
                Landed::Albums,
                cx,
            ),
            self.stream(
                shelf,
                LibraryPart::Artists,
                async move {
                    match shape {
                        Shape::Saved => artists.saved_artists_paged().await,
                        Shape::Catalog(_) => artists.all_artists_paged().await,
                    }
                },
                Landed::Artists,
                cx,
            ),
        ];
        if shape.is_catalog() {
            let tracks = client.clone();
            let albums = client.clone();
            tasks.extend([
                self.io.load(
                    async move { tracks.saved_tracks().await },
                    move |this, loaded, cx| this.land_starred(shelf, Landed::Tracks(loaded), cx),
                    cx,
                ),
                self.io.load(
                    async move { albums.saved_albums().await },
                    move |this, loaded, cx| this.land_starred(shelf, Landed::Albums(loaded), cx),
                    cx,
                ),
                self.io.load(
                    async move { client.saved_artists().await },
                    move |this, loaded, cx| this.land_starred(shelf, Landed::Artists(loaded), cx),
                    cx,
                ),
            ]);
        }
        self.held_mut(shelf).tasks = tasks;
    }

    /// Loads one part a page at a time. A part with nothing primed shows each page as it lands
    /// and learns how many rows to expect from the first, so a long library reads from its first
    /// hundred rows rather than its last. A part a snapshot primed holds its pages back and swaps
    /// them in together once the last one lands, so the snapshot never shrinks to one page. A
    /// page that fails ends the part with that failure, and a primed part keeps its snapshot.
    fn stream<T, R>(
        &self,
        shelf: Shelf,
        part: LibraryPart,
        work: R,
        wrap: fn(anyhow::Result<Vec<T>>) -> Landed,
        cx: &mut Context<Self>,
    ) -> Task<()>
    where
        R: Future<Output = anyhow::Result<Pages<T>>> + Send + 'static,
        T: Send + 'static,
    {
        let io = self.io.clone();
        cx.spawn(async move |this, cx| {
            let mut pages = match join(io.spawn(work)).await {
                Ok(pages) => pages,
                Err(error) => {
                    this.update(cx, |this, cx| this.land(shelf, wrap(Err(error)), cx))
                        .ok();
                    return;
                }
            };
            let mut held_back = Vec::new();
            while let Some(page) = pages.recv().await {
                let landed = match page {
                    Ok(Page { total, items }) => {
                        let placed = this.update(cx, |this, cx| {
                            if this.held(shelf).stale.contains(&part) {
                                return Some(items);
                            }
                            let landed = this.filter_local(shelf, wrap(Ok(items)));
                            let held = this.held_mut(shelf);
                            if let Some(total) = total {
                                held.expected.insert(part, total);
                            }
                            extend(&mut held.state, landed);
                            cx.notify();
                            None
                        });
                        match placed {
                            Ok(Some(items)) => held_back.extend(items),
                            Ok(None) => {}
                            Err(_) => return,
                        }
                        continue;
                    }
                    Err(error) => wrap(Err(error)),
                };
                this.update(cx, |this, cx| this.land(shelf, landed, cx))
                    .ok();
                return;
            }
            this.update(cx, |this, cx| {
                let trim = held_back.len() >= TRIM_ROWS;
                let landed = this.filter_local(shelf, wrap(Ok(held_back)));
                let held = this.held_mut(shelf);
                held.expected.remove(&part);
                shed(&mut held.state, &mut held.stale, part);
                extend(&mut held.state, landed);
                // the primed rows this swap dropped are a burst worth handing back
                if trim {
                    this.io.trim_heap_after_burst();
                }
                let held = &mut this.shelves[shelf.slot()];
                if part == LibraryPart::Tracks && held.shape == Shape::Saved {
                    held.reapply_edits(|id| this.pending.contains_key(id));
                }
                settle(&mut held.state, &mut held.awaited, part, shelf.fatal());
                this.keep(shelf, Kind::Listed, part, cx);
                cx.notify();
            })
            .ok();
        })
    }

    /// Drops hidden local tracks from a landed batch before placing it on the local shelf.
    fn filter_local(&self, shelf: Shelf, landed: Landed) -> Landed {
        match shelf.local() {
            true => landed.without_hidden(&self.hidden_local_tracks),
            false => landed,
        }
    }

    fn land(&mut self, shelf: Shelf, landed: Landed, cx: &mut Context<Self>) {
        let landed = self.filter_local(shelf, landed);
        if !shelf.local() {
            match landed.reason() {
                Some(reason) => Network::failed(&reason, cx),
                None => Network::reached(cx),
            }
        }
        let part = landed.part();
        let arrived = landed.arrived();
        let counts = |this: &Self| -> HashMap<ItemId, u32> {
            this.state(shelf)
                .playlists()
                .iter()
                .map(|playlist| (playlist.id.clone(), playlist.track_count))
                .collect()
        };
        let before =
            (arrived && part == LibraryPart::Playlists && !shelf.local()).then(|| counts(self));
        let held = &mut self.shelves[shelf.slot()];
        let listed = shelf == Shelf::Streaming
            && part == LibraryPart::Playlists
            && held.awaited.contains(&part);
        held.expected.remove(&part);
        if arrived {
            shed(&mut held.state, &mut held.stale, part);
        }
        place(&mut held.state, &mut held.awaited, landed, shelf.fatal());
        if part == LibraryPart::Tracks && held.shape == Shape::Saved {
            held.reapply_edits(|id| self.pending.contains_key(id));
        }
        if arrived {
            self.keep(shelf, Kind::Listed, part, cx);
        }
        // A changed revision, or a changed count when revisions are unavailable, reloads membership.
        if let Some(before) = before {
            let fresh: HashMap<_, _> = self.shelves[shelf.slot()]
                .state
                .playlists()
                .iter()
                .map(|row| (row.id.as_str(), row))
                .collect();
            self.contents.retain(|id, membership| {
                Shelf::of(id) != shelf
                    || fresh.get(id.as_str()).is_some_and(|row| {
                        match row.revision.as_ref().zip(membership.revision.as_ref()) {
                            Some((new, old)) if !new.is_empty() && !old.is_empty() => new == old,
                            _ => before.get(id) == Some(&row.track_count),
                        }
                    })
            });
        }
        if part == LibraryPart::Playlists {
            self.read_playlists(shelf, cx);
            if shelf == Shelf::Streaming {
                self.build_mosaics(cx);
            }
        }
        if listed && let Some(changed) = self.pending_relist.take() {
            self.relist(changed, cx);
        }
        cx.notify();
    }

    fn land_starred(&mut self, shelf: Shelf, landed: Landed, cx: &mut Context<Self>) {
        let landed = self.filter_local(shelf, landed);
        let part = landed.part();
        let held = &mut self.shelves[shelf.slot()];
        if part == LibraryPart::Tracks {
            held.starring = false;
        }
        if star(held, landed) {
            if part == LibraryPart::Tracks && held.shape.is_catalog() {
                held.reapply_edits(|id| self.pending.contains_key(id));
            }
            self.keep(shelf, Kind::Starred, part, cx);
        }
        cx.notify();
    }
}

/// Whether toast `id` is still on screen.
fn showing(id: usize, cx: &mut App) -> bool {
    let toasts = Toasts::entity(cx);
    toasts.read(cx).shown().iter().any(|toast| toast.id == id)
}

/// Runs `step` for each id in turn and answers the ids it went through for. A failure fails
/// the whole while nothing has gone through yet, and afterwards only stops the rest.
async fn each<T: Clone, F, R>(ids: Vec<T>, mut step: F) -> anyhow::Result<Vec<T>>
where
    F: FnMut(T) -> R,
    R: Future<Output = anyhow::Result<()>>,
{
    let mut done = Vec::new();
    for id in ids {
        match step(id.clone()).await {
            Ok(()) => done.push(id),
            Err(error) if done.is_empty() => return Err(error),
            Err(error) => {
                log::warn!("library: cannot finish a playlist change: {error:#}");
                break;
            }
        }
    }
    Ok(done)
}

/// Reads a cover image from disk, failing with [`music::cover::Unusable`] when the file cannot
/// be opened or exceeds `limit` bytes.
async fn read_cover_bounded(path: &Path, limit: u64) -> anyhow::Result<Vec<u8>> {
    let file = tokio::fs::File::open(path).await.map_err(|error| {
        anyhow::Error::new(music::cover::Unusable::Unopenable)
            .context(format!("cannot read {}: {error}", path.display()))
    })?;
    if let Ok(meta) = file.metadata().await
        && meta.len() > limit
    {
        return Err(anyhow::Error::new(music::cover::Unusable::TooLarge));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| {
            anyhow::Error::new(music::cover::Unusable::Unopenable)
                .context(format!("cannot read {}: {error}", path.display()))
        })?;
    if bytes.len() as u64 > limit {
        return Err(anyhow::Error::new(music::cover::Unusable::TooLarge));
    }
    Ok(bytes)
}

/// The success toast for a managed playlist edit.
fn managed_edit_done_toast(patch: &PlaylistPatch, cover: &CoverEdit) -> &'static str {
    match (!patch.is_empty(), cover) {
        (true, CoverEdit::Keep) => match patch.description.is_some() {
            true => "toast-playlist-updated",
            false => "toast-playlist-renamed",
        },
        (false, CoverEdit::Replace(_)) => "toast-playlist-cover-changed",
        (false, CoverEdit::Remove) => "toast-playlist-cover-removed",
        _ => "toast-playlist-updated",
    }
}

/// Builds an honest warning toast when metadata saved but the follow-up cover write failed.
fn partial_cover_toast(removing_cover: bool, error: &anyhow::Error) -> Toast {
    let key = match removing_cover {
        true => "toast-playlist-cover-remove-partly",
        false => "toast-playlist-cover-update-partly",
    };
    let toast = Toast::new(Outcome::Warning, key);
    if music::Conflict::of(error) {
        toast.note("toast-playlist-changed-elsewhere")
    } else if let Some(unusable) = music::cover::unusable(error) {
        toast.note(cover_problem(unusable))
    } else {
        toast
    }
}

/// Merges a fresh playlist snapshot over the listed library row. When `replace_cover` is false, a
/// missing cover in `fresh` keeps the listed row's cover (such as a local mosaic); when true,
/// `fresh.cover` is authoritative so removing a custom cover clears the old URL.
fn merged_playlist(listed: &Playlist, fresh: &Playlist, replace_cover: bool) -> Playlist {
    let mut updated = fresh.clone();
    if !replace_cover && updated.cover.is_none() {
        updated.cover.clone_from(&listed.cover);
        if updated.cover_origin == music::CoverOrigin::Unknown {
            updated.cover_origin.clone_from(&listed.cover_origin);
        }
    }
    if updated.owner.is_empty() {
        updated.owner.clone_from(&listed.owner);
    }
    if updated.owner_id.is_empty() {
        updated.owner_id.clone_from(&listed.owner_id);
    }
    if updated.description.is_none()
        && updated.revision.is_some()
        && updated.revision == listed.revision
    {
        updated.description.clone_from(&listed.description);
    }
    updated.public = listed.public;
    updated
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use music::features::{
        DurablePlaylistTracks, ManagedPlaylistCovers, PlaylistCovers, PlaylistManagement,
        PlaylistMigrations, PlaylistPatch,
    };
    use music::{
        Catalog, Conflict, CoverOrigin, Features, ItemId, Playlist, PlaylistDetail, Shape, Track,
        TrackId,
    };

    use super::{
        Addition, CoverEdit, Held, HeldQueue, LOAD_PATIENCE, Landed, LibraryEvent, LibraryPart,
        LibraryState, LocalCoverUpdate, LocalHold, ManagedEdit, ManagedPlaylistOutcome, Membership,
        Outcome, PartialPlaylistMove, PlaylistAddition, QueuePlan, Stage, adjusted_track_count,
        bare, distinct, downgrade_provider_cover_if_attempted, extend, keeps_shown,
        managed_edit_done_toast, merged_playlist, needs_removal_count_refresh, partial_cover_toast,
        read_local_cover, reconcile_addition, record_insertions, run_playlist_cover_edit, shed,
        song_ids, star, whole,
    };

    type CoverCall = (Option<Vec<u8>>, Option<Vec<u8>>);

    struct FakeManagedProvider {
        metadata_calls: Mutex<Vec<(Option<Vec<u8>>, PlaylistPatch)>>,
        cover_calls: Mutex<Vec<CoverCall>>,
        metadata_result: Mutex<Option<anyhow::Result<PlaylistDetail>>>,
        cover_result: Mutex<Option<anyhow::Result<PlaylistDetail>>>,
    }

    impl FakeManagedProvider {
        fn new(
            metadata_result: Option<anyhow::Result<PlaylistDetail>>,
            cover_result: Option<anyhow::Result<PlaylistDetail>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                metadata_calls: Mutex::new(Vec::new()),
                cover_calls: Mutex::new(Vec::new()),
                metadata_result: Mutex::new(metadata_result),
                cover_result: Mutex::new(cover_result),
            })
        }
    }

    #[async_trait]
    impl PlaylistManagement for FakeManagedProvider {
        async fn update_playlist(
            &self,
            _playlist_id: &str,
            base_revision: Option<&[u8]>,
            patch: &PlaylistPatch,
        ) -> anyhow::Result<PlaylistDetail> {
            self.metadata_calls
                .lock()
                .unwrap()
                .push((base_revision.map(ToOwned::to_owned), patch.clone()));
            self.metadata_result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| anyhow::bail!("unexpected metadata write"))
        }

        async fn delete_playlist(
            &self,
            _playlist_id: &str,
            _base_revision: Option<&[u8]>,
        ) -> anyhow::Result<()> {
            anyhow::bail!("unused in test")
        }
    }

    #[async_trait]
    impl ManagedPlaylistCovers for FakeManagedProvider {
        async fn change_cover(
            &self,
            _playlist_id: &str,
            base_revision: Option<&[u8]>,
            image: Option<&[u8]>,
        ) -> anyhow::Result<PlaylistDetail> {
            self.cover_calls.lock().unwrap().push((
                base_revision.map(ToOwned::to_owned),
                image.map(ToOwned::to_owned),
            ));
            self.cover_result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| anyhow::bail!("unexpected cover write"))
        }
    }

    fn managed_detail(name: &str, revision: u32, cover: Option<&str>) -> PlaylistDetail {
        PlaylistDetail {
            playlist: Playlist {
                id: ItemId::provider("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11"),
                name: name.to_owned(),
                owned: true,
                cover: cover.map(str::to_owned),
                revision: Some(revision.to_be_bytes().to_vec()),
                ..Playlist::default()
            },
            tracks: Vec::new(),
            continuation: None,
        }
    }

    fn songs(names: &[&str]) -> Vec<Track> {
        names
            .iter()
            .map(|&name| bare(TrackId::from(name)))
            .collect()
    }

    fn kept(plan: &QueuePlan) -> Vec<TrackId> {
        plan.songs
            .iter()
            .filter_map(|(song, _)| song.id.clone())
            .collect()
    }

    const VIDEO: &str = "dQw4w9WgXcQ";

    #[test]
    fn no_insertions_discard_stale_membership_and_reload_the_page() {
        let playlist = ItemId::provider("list");
        let mut contents = HashMap::from([(playlist.clone(), Membership::new([], Some(vec![1])))]);
        let event = record_insertions(&mut contents, &playlist, Vec::new());
        assert!(!contents.contains_key(&playlist));
        assert!(matches!(event, LibraryEvent::PlaylistChanged(id) if id == playlist));
    }

    #[test]
    fn a_repeated_song_keeps_its_first_place_and_the_order_holds() {
        let plan = QueuePlan::of(songs(&["a", "b", "a", "c", "b"]), |_| true, false);

        assert_eq!(kept(&plan), song_ids(&songs(&["a", "b", "c"])));
        assert_eq!(plan.folded(), 2);
        assert_eq!(plan.unsupported, 0);
    }

    #[test]
    fn a_video_repeated_in_the_queue_is_folded_like_an_upload() {
        let video = TrackId::outside("youtube", VIDEO);
        let mut queue = songs(&["a"]);
        queue.push(bare(video.clone()));
        queue.extend(songs(&["b"]));
        queue.push(bare(video.clone()));
        let plan = QueuePlan::of(queue, |service| service == "youtube", false);

        assert_eq!(kept(&plan), [TrackId::from("a"), video, TrackId::from("b")]);
        assert_eq!(plan.folded(), 1);
    }

    #[test]
    fn a_song_the_account_cannot_hold_is_unsupported_and_never_a_repeat() {
        let video = TrackId::outside("youtube", VIDEO);
        let mut queue = songs(&["a"]);
        queue.push(bare(video.clone()));
        queue.push(bare(video));
        let plan = QueuePlan::of(queue, |_| false, false);

        assert_eq!(kept(&plan), [TrackId::from("a")]);
        assert_eq!(plan.unsupported, 2);
        assert_eq!(plan.folded(), 0);
    }

    /// A song favorited from an album goes to the account as it was shown, so it keeps the album
    /// a lookup by id would lose. A bare id and a removal go by id, and an outside song or a
    /// file never hands its text over.
    #[test]
    fn only_a_whole_song_of_the_account_is_favorited_as_shown() {
        let shown = Track {
            id: Some(TrackId::from(VIDEO)),
            name: "Song".to_owned(),
            album: "Record".into(),
            ..Track::default()
        };
        assert!(keeps_shown(&shown, true));
        assert!(!keeps_shown(&shown, false));
        assert!(!keeps_shown(&bare(TrackId::from(VIDEO)), true));
        for elsewhere in [
            TrackId::outside("youtube", VIDEO),
            TrackId::Local("C:/music/song.flac".into()),
        ] {
            let song = Track {
                id: Some(elsewhere),
                ..shown.clone()
            };
            assert!(!keeps_shown(&song, true));
        }
    }

    #[test]
    fn artist_import_ignores_unavailable_uploads_and_missing_ids() {
        let mut upload = bare(TrackId::outside(music::SOUNDCLOUD, "42"));
        upload.playable = false;
        let unnamed = music::Track {
            playable: true,
            ..Default::default()
        };
        assert!(super::playable_uploads(vec![upload.clone(), unnamed]).is_empty());
        upload.playable = true;
        assert_eq!(super::playable_uploads(vec![upload.clone()]), [upload]);
    }

    #[test]
    fn only_songs_with_a_title_go_to_the_playlist_whole() {
        let titled = Track {
            id: Some(TrackId::from("a")),
            name: "Title".to_owned(),
            ..Track::default()
        };
        assert!(whole(std::slice::from_ref(&titled)));
        assert!(!whole(&[]));
        assert!(!whole(&[titled, bare(TrackId::from("b"))]));
    }

    #[test]
    fn narrowing_songs_keeps_each_whole_and_in_order() {
        let video = Track {
            id: Some(TrackId::outside("youtube", "dQw4w9WgXcQ")),
            name: "Seen title".to_owned(),
            ..Track::default()
        };
        let mut picked = songs(&["a"]);
        picked.push(video.clone());
        picked.extend(songs(&["b"]));
        let Addition::Songs(left) = Addition::Songs(picked).only(|id| id.provider() != Some("a"))
        else {
            panic!("songs stay songs");
        };
        assert_eq!(left.len(), 2);
        assert_eq!(left[0].name, "Seen title");
        assert_eq!(left[0].id, video.id);
        assert_eq!(left[1].id, Some(TrackId::from("b")));
    }

    #[tokio::test]
    async fn managed_edit_chains_revisions_and_keeps_provider_cover_for_combined_edit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cover.png");
        std::fs::write(&file, b"image-bytes").unwrap();
        let rev1 = 1u32.to_be_bytes().to_vec();
        let rev2 = 2u32.to_be_bytes().to_vec();
        let rev3 = 3u32.to_be_bytes().to_vec();
        let provider = FakeManagedProvider::new(
            Some(Ok(managed_detail("Renamed", 2, None))),
            Some(Ok(managed_detail(
                "Renamed",
                3,
                Some("https://cdn.example/cover.webp"),
            ))),
        );
        let features = Features::default()
            .with::<dyn PlaylistManagement>(provider.clone())
            .with::<dyn ManagedPlaylistCovers>(provider.clone());
        let patch = PlaylistPatch {
            name: Some("Renamed".to_owned()),
            description: None,
        };
        let edit = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: Some(rev1.clone()),
            patch: patch.clone(),
            cover: CoverEdit::Replace(file),
            management: features.get::<dyn PlaylistManagement>(),
            covers: features.get::<dyn ManagedPlaylistCovers>(),
            max_cover_bytes: 1024,
        };

        let attempted = AtomicBool::new(false);
        let ManagedPlaylistOutcome::Saved(detail) = edit.run(&attempted).await.unwrap() else {
            panic!("combined edit should succeed");
        };
        assert!(attempted.load(Ordering::Acquire));
        assert_eq!(detail.playlist.revision, Some(rev3));
        assert_eq!(
            detail.playlist.cover.as_deref(),
            Some("https://cdn.example/cover.webp")
        );
        assert_eq!(
            *provider.metadata_calls.lock().unwrap(),
            vec![(Some(rev1), patch)]
        );
        assert_eq!(
            *provider.cover_calls.lock().unwrap(),
            vec![(Some(rev2), Some(b"image-bytes".to_vec()))]
        );
    }

    #[tokio::test]
    async fn managed_edit_cover_only_uses_original_revision_for_replace_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cover.webp");
        std::fs::write(&file, b"webp-data").unwrap();
        let rev4 = 4u32.to_be_bytes().to_vec();

        let replace_provider = FakeManagedProvider::new(
            None,
            Some(Ok(managed_detail(
                "Mix",
                5,
                Some("https://cdn.example/new.webp"),
            ))),
        );
        let replace = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: Some(rev4.clone()),
            patch: PlaylistPatch::default(),
            cover: CoverEdit::Replace(file),
            management: Some(replace_provider.clone()),
            covers: Some(replace_provider.clone()),
            max_cover_bytes: 1024,
        };
        let replace_attempted = AtomicBool::new(false);
        let ManagedPlaylistOutcome::Saved(replaced) =
            replace.run(&replace_attempted).await.unwrap()
        else {
            panic!("cover replace should succeed");
        };
        assert!(replace_attempted.load(Ordering::Acquire));
        assert_eq!(
            replaced.playlist.cover.as_deref(),
            Some("https://cdn.example/new.webp")
        );
        assert!(replace_provider.metadata_calls.lock().unwrap().is_empty());
        assert_eq!(
            *replace_provider.cover_calls.lock().unwrap(),
            vec![(Some(rev4.clone()), Some(b"webp-data".to_vec()))]
        );

        let remove_provider =
            FakeManagedProvider::new(None, Some(Ok(managed_detail("Mix", 5, None))));
        let remove = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: Some(rev4.clone()),
            patch: PlaylistPatch::default(),
            cover: CoverEdit::Remove,
            management: Some(remove_provider.clone()),
            covers: Some(remove_provider.clone()),
            max_cover_bytes: 1024,
        };
        let remove_attempted = AtomicBool::new(false);
        let ManagedPlaylistOutcome::Saved(removed) = remove.run(&remove_attempted).await.unwrap()
        else {
            panic!("cover remove should succeed");
        };
        assert!(!remove_attempted.load(Ordering::Acquire));
        assert_eq!(removed.playlist.cover, None);
        assert!(remove_provider.metadata_calls.lock().unwrap().is_empty());
        assert_eq!(
            *remove_provider.cover_calls.lock().unwrap(),
            vec![(Some(rev4), None)]
        );
    }

    #[tokio::test]
    async fn managed_edit_rejects_oversized_or_missing_cover_before_metadata_write() {
        let dir = tempfile::tempdir().unwrap();
        let huge = dir.path().join("huge.png");
        std::fs::write(&huge, b"123456789").unwrap();
        let patch = PlaylistPatch {
            name: Some("Renamed".to_owned()),
            description: None,
        };

        let provider = FakeManagedProvider::new(Some(Ok(managed_detail("Renamed", 2, None))), None);
        let oversized = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: Some(1u32.to_be_bytes().to_vec()),
            patch: patch.clone(),
            cover: CoverEdit::Replace(huge),
            management: Some(provider.clone()),
            covers: Some(provider.clone()),
            max_cover_bytes: 8,
        };
        let oversized_attempted = AtomicBool::new(false);
        let error = oversized
            .run(&oversized_attempted)
            .await
            .err()
            .expect("oversized file fails");
        assert!(!oversized_attempted.load(Ordering::Acquire));
        assert_eq!(
            music::cover::unusable(&error),
            Some(music::cover::Unusable::TooLarge)
        );
        assert!(provider.metadata_calls.lock().unwrap().is_empty());

        let missing = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: Some(1u32.to_be_bytes().to_vec()),
            patch,
            cover: CoverEdit::Replace(dir.path().join("missing.png")),
            management: Some(provider.clone()),
            covers: Some(provider.clone()),
            max_cover_bytes: 1024,
        };
        let missing_attempted = AtomicBool::new(false);
        let error = missing
            .run(&missing_attempted)
            .await
            .err()
            .expect("missing file fails");
        assert!(!missing_attempted.load(Ordering::Acquire));
        assert_eq!(
            music::cover::unusable(&error),
            Some(music::cover::Unusable::Unopenable)
        );
        assert!(provider.metadata_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn managed_edit_reports_partial_success_when_cover_fails_after_metadata_save() {
        let rev1 = 1u32.to_be_bytes().to_vec();
        let rev2 = 2u32.to_be_bytes().to_vec();
        let provider = FakeManagedProvider::new(
            Some(Ok(managed_detail(
                "Updated",
                2,
                Some("https://cdn.example/old.webp"),
            ))),
            Some(Err(anyhow::Error::new(Conflict))),
        );
        let edit = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: Some(rev1),
            patch: PlaylistPatch {
                name: Some("Updated".to_owned()),
                description: None,
            },
            cover: CoverEdit::Remove,
            management: Some(provider.clone()),
            covers: Some(provider.clone()),
            max_cover_bytes: 1024,
        };

        let attempted = AtomicBool::new(false);
        let ManagedPlaylistOutcome::MetadataOnly {
            saved,
            removing_cover,
            error,
        } = edit.run(&attempted).await.unwrap()
        else {
            panic!("cover failure after metadata save must report partial success");
        };
        assert!(!attempted.load(Ordering::Acquire));
        assert!(removing_cover);
        assert_eq!(saved.playlist.revision, Some(rev2.clone()));
        assert!(Conflict::of(&error));
        assert_eq!(
            *provider.cover_calls.lock().unwrap(),
            vec![(Some(rev2), None)]
        );

        let remove_toast = partial_cover_toast(true, &error);
        assert!(remove_toast.outcome == Outcome::Warning);
        assert_eq!(remove_toast.key, "toast-playlist-cover-remove-partly");
        assert_eq!(
            remove_toast.note.as_deref(),
            Some("toast-playlist-changed-elsewhere")
        );

        let update_toast = partial_cover_toast(false, &anyhow::anyhow!("network error"));
        assert!(update_toast.outcome == Outcome::Warning);
        assert_eq!(update_toast.key, "toast-playlist-cover-update-partly");
        assert_eq!(update_toast.note, None);
    }

    #[test]
    fn merged_playlist_clears_removed_cover_and_preserves_mosaic_on_metadata_only_sync() {
        let mut listed = managed_detail("Mix", 1, Some("https://cdn.example/custom.webp")).playlist;
        listed.cover_origin = CoverOrigin::Own { fallback: None };
        let mut cleared = managed_detail("Mix", 2, None).playlist;
        cleared.cover_origin = CoverOrigin::Provider;

        let removed = merged_playlist(&listed, &cleared, true);
        assert_eq!(
            removed.cover, None,
            "removing a custom cover must clear the stored URL so mosaic can be restored"
        );
        assert_eq!(removed.cover_origin, CoverOrigin::Provider);

        let mut mosaic_listed =
            managed_detail("Mix", 1, Some("file:///mosaics/mix-4.png")).playlist;
        mosaic_listed.cover_origin = CoverOrigin::Provider;
        let synced_mosaic = merged_playlist(&mosaic_listed, &cleared, false);
        assert_eq!(
            synced_mosaic.cover.as_deref(),
            Some("file:///mosaics/mix-4.png"),
            "metadata-only sync must keep existing cover or local mosaic"
        );
        assert_eq!(
            synced_mosaic.cover_origin,
            CoverOrigin::Provider,
            "a generated mosaic is never treated as a custom cover"
        );

        let legacy_fresh = managed_detail("Mix", 2, None).playlist;
        let kept_origin = merged_playlist(&mosaic_listed, &legacy_fresh, false);
        assert_eq!(kept_origin.cover_origin, CoverOrigin::Provider);

        let mut failed_download = managed_detail("Mix", 2, None).playlist;
        failed_download.cover_origin = CoverOrigin::Own { fallback: None };
        assert_eq!(
            merged_playlist(&mosaic_listed, &failed_download, false).cover_origin,
            CoverOrigin::Own { fallback: None },
            "an explicit custom cover stays removable even if its image download failed"
        );

        assert_eq!(
            managed_edit_done_toast(&PlaylistPatch::default(), &CoverEdit::Remove),
            "toast-playlist-cover-removed"
        );
        assert_eq!(
            managed_edit_done_toast(
                &PlaylistPatch {
                    name: Some("New".to_owned()),
                    description: None,
                },
                &CoverEdit::Keep
            ),
            "toast-playlist-renamed"
        );
        assert_eq!(
            managed_edit_done_toast(
                &PlaylistPatch {
                    name: Some("New".to_owned()),
                    description: None,
                },
                &CoverEdit::Remove
            ),
            "toast-playlist-updated"
        );
    }

    #[test]
    fn hidden_local_tracks_are_filtered_from_pending_and_held_back_loads() {
        let deleted = TrackId::Local("C:/music/deleted.flac".into());
        let kept = TrackId::Local("C:/music/kept.flac".into());
        let hidden = HashSet::from([deleted.clone()]);

        let page = || Landed::Tracks(Ok(vec![bare(deleted.clone()), bare(kept.clone())]));
        let mut state = LibraryState::Loading;
        extend(&mut state, page().without_hidden(&hidden));
        assert_eq!(song_ids(state.tracks()), std::slice::from_ref(&kept));

        // A replacement batch can already be buffered when the deletion succeeds.
        let mut stale = HashSet::from([LibraryPart::Tracks]);
        let buffered = page();
        shed(&mut state, &mut stale, LibraryPart::Tracks);
        extend(&mut state, buffered.without_hidden(&hidden));
        assert_eq!(song_ids(state.tracks()), [kept]);
    }

    #[test]
    fn starred_tracks_snapshot_shares_only_loaded_catalog_favorites() {
        let favorite = TrackId::from("fav-1");

        let mut saved = Held::empty(Shape::Saved);
        extend(
            &mut saved.state,
            Landed::Tracks(Ok(vec![bare(favorite.clone())])),
        );
        assert!(saved.starred_tracks().is_none());

        let mut catalog = Held::empty(Shape::Catalog(Catalog::Fixed));
        assert!(catalog.starred_tracks().is_none());
        assert!(star(
            &mut catalog,
            Landed::Tracks(Ok(vec![bare(favorite.clone())]))
        ));
        let shared = catalog
            .starred_tracks()
            .expect("catalog shelf should share loaded favorite tracks");
        assert_eq!(song_ids(&shared), [favorite]);
        assert!(Arc::ptr_eq(&shared, &catalog.starred.tracks.share()));
    }

    #[gpui::test]
    fn a_refresh_waits_only_on_a_young_load_still_reading(cx: &mut gpui::TestAppContext) {
        let mut held = Held::empty(Shape::Saved);
        assert!(!held.loading());

        held.started = Some(Instant::now());
        held.tasks = vec![gpui::Task::ready(())];
        // a load whose parts have all landed holds nothing up
        assert!(!held.loading());

        held.tasks
            .push(cx.executor().spawn(std::future::pending::<()>()));
        assert!(held.loading());

        // one that has read for longer than anyone waits is taken for stalled
        held.started = Instant::now().checked_sub(LOAD_PATIENCE + Duration::from_secs(1));
        assert!(!held.loading());

        held.started = Some(Instant::now());
        held.clear(Shape::Saved);
        // a cleared shelf forgets the load and any refresh waiting on it
        assert!(!held.loading());
        assert!(held.again.is_none());
    }

    #[test]
    fn favorites_start_from_the_library_only_once_held_whole() {
        let favorite = TrackId::from("fav-1");
        let mut saved = Held::empty(Shape::Saved);
        // nothing loaded yet
        assert!(saved.whole_favorites().is_none());

        saved.state = LibraryState::Ready(super::Ready {
            tracks: vec![bare(favorite.clone())].into(),
            ..super::Ready::default()
        });
        let whole = saved.whole_favorites().expect("every favorite is in");
        assert_eq!(song_ids(&whole), std::slice::from_ref(&favorite));

        // a snapshot stands whole while this run's pages arrive behind it
        saved.awaited = vec![LibraryPart::Tracks];
        saved.stale = HashSet::from([LibraryPart::Tracks]);
        assert!(saved.whole_favorites().is_some());

        // pages arriving with no snapshot in their place are only some of the favorites
        saved.stale.clear();
        assert!(saved.whole_favorites().is_none());

        saved.awaited.clear();
        if let LibraryState::Ready(ready) = &mut saved.state {
            ready.problems.push(super::Problem {
                part: LibraryPart::Tracks,
                reason: "offline".into(),
            });
        }
        assert!(saved.whole_favorites().is_none());

        let mut catalog = Held::empty(Shape::Catalog(Catalog::Fixed));
        assert!(catalog.whole_favorites().is_none());
        assert!(star(
            &mut catalog,
            Landed::Tracks(Ok(vec![bare(favorite.clone())]))
        ));
        let starred = catalog.whole_favorites().expect("starred songs land whole");
        assert_eq!(song_ids(&starred), [favorite]);
    }

    #[test]
    fn only_a_part_without_a_snapshot_fills_the_shelf() {
        let mut held = Held::empty(Shape::Saved);
        held.awaited = LibraryPart::ALL.to_vec();
        held.stale = HashSet::from([LibraryPart::Tracks, LibraryPart::Playlists]);
        // a partial snapshot awaits its missing albums, but nothing arrives until a load runs
        assert!(!held.filling());

        held.tasks.push(gpui::Task::ready(()));
        held.stale = LibraryPart::ALL.into_iter().collect();
        // a snapshot stays shared until its part swaps in whole
        assert!(!held.filling());

        held.stale.remove(&LibraryPart::Albums);
        assert!(held.filling());

        held.awaited = vec![LibraryPart::Playlists, LibraryPart::Artists];
        held.stale.clear();
        // playlists land whole and search never shares the artists
        assert!(!held.filling());
    }

    #[tokio::test]
    async fn provider_cover_origin_downgrades_only_when_upload_was_attempted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cover.png");
        std::fs::write(&file, b"image-bytes").unwrap();

        let mut preflight_rejected = CoverOrigin::Provider;
        downgrade_provider_cover_if_attempted(&mut preflight_rejected, true, false);
        assert_eq!(preflight_rejected, CoverOrigin::Provider);

        let mut own = CoverOrigin::Own {
            fallback: Some("file:///art/a.jpg".to_owned()),
        };
        downgrade_provider_cover_if_attempted(&mut own, true, true);
        assert_eq!(
            own,
            CoverOrigin::Own {
                fallback: Some("file:///art/a.jpg".to_owned()),
            }
        );

        let missing_covers = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: None,
            patch: PlaylistPatch::default(),
            cover: CoverEdit::Replace(file.clone()),
            management: None,
            covers: None,
            max_cover_bytes: 1024,
        };
        let attempted = AtomicBool::new(false);
        assert!(missing_covers.run(&attempted).await.is_err());
        assert!(!attempted.load(Ordering::Acquire));
        let mut origin = CoverOrigin::Provider;
        downgrade_provider_cover_if_attempted(&mut origin, true, attempted.load(Ordering::Acquire));
        assert_eq!(origin, CoverOrigin::Provider);

        let metadata_fails =
            FakeManagedProvider::new(Some(Err(anyhow::anyhow!("metadata failed"))), None);
        let before_upload = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: None,
            patch: PlaylistPatch {
                name: Some("Renamed".to_owned()),
                description: None,
            },
            cover: CoverEdit::Replace(file.clone()),
            management: Some(metadata_fails.clone()),
            covers: Some(metadata_fails),
            max_cover_bytes: 1024,
        };
        let attempted = AtomicBool::new(false);
        assert!(before_upload.run(&attempted).await.is_err());
        assert!(!attempted.load(Ordering::Acquire));
        downgrade_provider_cover_if_attempted(&mut origin, true, attempted.load(Ordering::Acquire));
        assert_eq!(origin, CoverOrigin::Provider);

        let upload_fails =
            FakeManagedProvider::new(None, Some(Err(anyhow::anyhow!("upload failed"))));
        let during_upload = ManagedEdit {
            playlist_id: "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11".to_owned(),
            base_revision: None,
            patch: PlaylistPatch::default(),
            cover: CoverEdit::Replace(file),
            management: Some(upload_fails.clone()),
            covers: Some(upload_fails),
            max_cover_bytes: 1024,
        };
        let attempted = AtomicBool::new(false);
        assert!(during_upload.run(&attempted).await.is_err());
        assert!(attempted.load(Ordering::Acquire));
        downgrade_provider_cover_if_attempted(&mut origin, true, attempted.load(Ordering::Acquire));
        assert_eq!(origin, CoverOrigin::Unknown);
    }

    #[tokio::test]
    async fn regular_cover_edit_retains_provider_origin_until_provider_call() {
        struct FakeCovers(Mutex<Option<anyhow::Result<Option<String>>>>);

        #[async_trait]
        impl PlaylistCovers for FakeCovers {
            async fn edit_playlist_appearance(
                &self,
                _playlist_id: &str,
                _name: Option<&str>,
                _image: Option<&[u8]>,
            ) -> anyhow::Result<Option<String>> {
                self.0
                    .lock()
                    .unwrap()
                    .take()
                    .expect("unexpected cover edit call")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cover.png");
        std::fs::write(&file, b"image-bytes").unwrap();

        let attempted = AtomicBool::new(false);
        assert!(
            run_playlist_cover_edit(None, "mix", None, Some(&file), None, &attempted)
                .await
                .is_err()
        );
        assert!(!attempted.load(Ordering::Acquire));
        let mut origin = CoverOrigin::Provider;
        downgrade_provider_cover_if_attempted(&mut origin, true, attempted.load(Ordering::Acquire));
        assert_eq!(origin, CoverOrigin::Provider);

        let invalid: Arc<dyn PlaylistCovers> = Arc::new(FakeCovers(Mutex::new(Some(Err(
            music::cover::Unusable::NotAPicture.into(),
        )))));
        assert!(
            run_playlist_cover_edit(Some(invalid), "mix", None, Some(&file), None, &attempted)
                .await
                .is_err()
        );
        assert!(!attempted.load(Ordering::Acquire));

        let missing = dir.path().join("missing.png");
        let covers: Arc<dyn PlaylistCovers> = Arc::new(FakeCovers(Mutex::new(None)));
        let attempted = AtomicBool::new(false);
        let error =
            run_playlist_cover_edit(Some(covers), "mix", None, Some(&missing), None, &attempted)
                .await
                .unwrap_err();
        assert_eq!(
            music::cover::unusable(&error),
            Some(music::cover::Unusable::Unopenable)
        );
        assert!(!attempted.load(Ordering::Acquire));
        downgrade_provider_cover_if_attempted(&mut origin, true, attempted.load(Ordering::Acquire));
        assert_eq!(origin, CoverOrigin::Provider);

        let remove_fails: Arc<dyn PlaylistCovers> =
            Arc::new(FakeCovers(Mutex::new(Some(Err(anyhow::anyhow!("failed"))))));
        let attempted = AtomicBool::new(false);
        assert!(
            run_playlist_cover_edit(Some(remove_fails), "mix", None, None, None, &attempted)
                .await
                .is_err()
        );
        assert!(!attempted.load(Ordering::Acquire));
        downgrade_provider_cover_if_attempted(
            &mut origin,
            false,
            attempted.load(Ordering::Acquire),
        );
        assert_eq!(origin, CoverOrigin::Provider);

        let replace_fails: Arc<dyn PlaylistCovers> =
            Arc::new(FakeCovers(Mutex::new(Some(Err(anyhow::anyhow!("failed"))))));
        let attempted = AtomicBool::new(false);
        assert!(
            run_playlist_cover_edit(
                Some(replace_fails),
                "mix",
                Some("Renamed"),
                Some(&file),
                None,
                &attempted,
            )
            .await
            .is_err()
        );
        assert!(attempted.load(Ordering::Acquire));
        downgrade_provider_cover_if_attempted(&mut origin, true, attempted.load(Ordering::Acquire));
        assert_eq!(origin, CoverOrigin::Unknown);
    }

    #[tokio::test]
    async fn only_local_additions_need_a_read_after_the_write() {
        let song = TrackId::outside("youtube", "video");
        let streaming = reconcile_addition(&ItemId::provider("mix"), vec![song.clone()], async {
            panic!("unexpected read")
        })
        .await;
        assert!(matches!(streaming, PlaylistAddition::Streaming(ids) if ids == [song]));
        let local = reconcile_addition(&ItemId::local("mix"), vec![], async {
            anyhow::bail!("read failed")
        })
        .await;
        assert!(matches!(local, PlaylistAddition::Refresh));
    }

    #[tokio::test]
    async fn local_addition_and_reorder_refresh_cover_origin_fallback() {
        let mut detail = PlaylistDetail {
            playlist: Playlist {
                id: ItemId::local("mix"),
                name: "Mix".to_owned(),
                cover: Some("file:///covers/mix.jpg".to_owned()),
                cover_origin: CoverOrigin::Own {
                    fallback: Some("file:///art/a.jpg".to_owned()),
                },
                track_count: 1,
                modified_at: Some(42),
                ..Playlist::default()
            },
            tracks: vec![],
            continuation: None,
        };
        let added =
            reconcile_addition(&ItemId::local("mix"), vec![], async { Ok(detail.clone()) }).await;
        assert!(matches!(
            added,
            PlaylistAddition::Local {
                cover: Some(ref cover),
                cover_origin: CoverOrigin::Own {
                    fallback: Some(ref fallback),
                },
                ..
            } if cover == "file:///covers/mix.jpg" && fallback == "file:///art/a.jpg"
        ));

        let streaming = read_local_cover(&ItemId::provider("mix"), async {
            panic!("unexpected read")
        })
        .await;
        assert!(matches!(streaming, LocalCoverUpdate::Unchanged));

        detail.playlist.cover_origin = CoverOrigin::Own {
            fallback: Some("file:///art/b.jpg".to_owned()),
        };
        let reordered = read_local_cover(&ItemId::local("mix"), async { Ok(detail) }).await;
        assert!(matches!(
            reordered,
            LocalCoverUpdate::Updated {
                cover: Some(ref cover),
                cover_origin: CoverOrigin::Own {
                    fallback: Some(ref fallback),
                },
                modified_at: Some(42),
            } if cover == "file:///covers/mix.jpg" && fallback == "file:///art/b.jpg"
        ));

        let failed = read_local_cover(&ItemId::local("mix"), async {
            anyhow::bail!("read failed")
        })
        .await;
        assert!(matches!(failed, LocalCoverUpdate::Refresh));
    }

    #[test]
    fn adjusted_track_count_avoids_double_subtraction_when_snapshot_excludes_track() {
        let a = TrackId::from("a");
        let b = TrackId::from("b");
        let c = TrackId::from("c");
        let withheld = [b.clone()].into_iter().collect();

        // summary refresh still includes the two withheld copies of `b`
        assert_eq!(adjusted_track_count(5, &withheld, 2, None), 3);

        // complete snapshot still containing both copies of `b` subtracts both
        let with_both = vec![bare(a.clone()), bare(b.clone()), bare(b), bare(c.clone())];
        assert_eq!(adjusted_track_count(4, &withheld, 2, Some(&with_both)), 2);

        // fresh snapshot that already excludes `b` is not subtracted a second time
        let already_gone = vec![bare(a), bare(c)];
        assert_eq!(
            adjusted_track_count(2, &withheld, 2, Some(&already_gone)),
            2
        );
    }

    #[tokio::test]
    async fn a_move_checks_an_unwritten_destination_before_removing_the_source() {
        let added = std::cell::Cell::new(false);
        let add = || async {
            added.set(true);
            Ok(())
        };
        assert!(
            super::ensure_destination(true, async { Ok(true) }, add())
                .await
                .unwrap()
        );
        assert!(!added.get());
        assert!(
            super::ensure_destination(true, async { anyhow::bail!("read failed") }, add())
                .await
                .is_err()
        );
        assert!(!added.get());
        assert!(
            !super::ensure_destination(true, async { Ok(false) }, add())
                .await
                .unwrap()
        );
        assert!(added.get());
        assert!(
            super::ensure_destination(true, async { Ok(false) }, async {
                anyhow::bail!("add failed")
            })
            .await
            .is_err()
        );
    }

    #[test]
    fn recovery_listing_replaces_playlists_only_on_success() {
        let mut state = super::LibraryState::Ready(super::Ready::default());
        for count in [2, 3] {
            let playlist = music::Playlist {
                id: ItemId::provider("mix"),
                track_count: count,
                ..Default::default()
            };
            super::extend(&mut state, super::Landed::Playlists(Ok(vec![playlist])));
        }
        super::extend(
            &mut state,
            super::Landed::Playlists(Err(anyhow::anyhow!("offline"))),
        );
        assert_eq!(state.playlists().len(), 1);
        assert_eq!(state.playlists()[0].track_count, 3);
        super::extend(&mut state, super::Landed::Playlists(Ok(Vec::new())));
        assert!(state.playlists().is_empty());
    }

    #[tokio::test]
    async fn lost_add_response_retires_only_overlapping_holds() {
        let id = ItemId::provider("target");
        let [a, b] = ["a", "b"].map(TrackId::from);
        let lost = || anyhow::anyhow!("interrupted").context(music::UnconfirmedPlaylistWrite);
        let mut songs = vec![bare(a.clone())];
        let back = super::Readds::resolve(
            &mut songs,
            &[a.clone(), b.clone()].into_iter().collect(),
            &super::Recordings::default(),
            async { Ok(Default::default()) },
        )
        .await
        .unwrap();
        let error = back.failed(lost(), &super::Recordings::default());
        let protected = &error.downcast_ref::<super::Readds>().unwrap().append;
        assert_eq!(protected, std::slice::from_ref(&a));
        let error = super::transfer_song(
            &id,
            std::slice::from_ref(&a),
            async { Err(lost()) },
            async { panic!("source must remain untouched") },
        )
        .await
        .unwrap_err();
        let moved = error.downcast_ref::<super::DestinationWrite>().unwrap();
        for rows in [protected.as_slice(), moved.tracks.as_slice()] {
            let mut queue = HeldQueue::default();
            queue.hold(id.clone(), None, 1, vec![a.clone(), b.clone()], |_| false);
            queue.take_back_tracks(&id, 1, rows, queue.next, |_| false);
            let writing = queue.start_next_waiting().unwrap();
            assert_eq!(queue.items[writing].rows, std::slice::from_ref(&b));
        }
    }

    #[tokio::test]
    async fn verification_failure_protects_existing_destination_when_rollback_fails() {
        let id = ItemId::provider("target");
        let a = TrackId::from("a");
        for restored in [true, false] {
            let error = super::verify_move(async { anyhow::bail!("read failed") }, async {
                anyhow::ensure!(restored, "cannot restore");
                Ok(())
            })
            .await
            .unwrap_err();
            // A destination that was present before the move needed no acknowledged add.
            let error =
                super::DestinationWrite::reconcile(error, &id, std::slice::from_ref(&a), false);
            assert_eq!(error.is::<super::DestinationWrite>(), !restored);
            assert_eq!(
                error
                    .downcast_ref::<super::MoveRecovery>()
                    .unwrap()
                    .restored,
                restored
            );
        }
    }

    #[tokio::test]
    async fn failed_source_removal_protects_new_writes_and_possible_last_copies() {
        let id = ItemId::provider("target");
        let [a, b] = ["a", "b"].map(TrackId::from);
        for (present, lost) in [(false, false), (true, false), (true, true)] {
            let mut queue = HeldQueue::default();
            queue.hold(id.clone(), None, 1, vec![a.clone(), b.clone()], |_| false);
            let before = queue.next;
            let error = super::transfer_song(
                &id,
                std::slice::from_ref(&a),
                super::ensure_destination(true, async { Ok(present) }, async { Ok(()) }),
                async {
                    if lost {
                        return Err(
                            anyhow::anyhow!("lost reply").context(music::UnconfirmedPlaylistWrite)
                        );
                    }
                    anyhow::bail!("source refused removal")
                },
            )
            .await
            .unwrap_err();
            if let Some(added) = error.downcast_ref::<super::DestinationWrite>() {
                queue.take_back_tracks(&added.playlist, 1, &added.tracks, before, |_| false);
            }
            let writing = queue.start_next_waiting().unwrap();
            let expected = if present && !lost {
                vec![a.clone(), b.clone()]
            } else {
                vec![b.clone()]
            };
            assert_eq!(queue.items[writing].rows, expected);
        }
    }

    #[tokio::test]
    async fn uncertain_source_delete_keeps_destination_unless_source_is_confirmed() {
        for result in [Ok(true), Ok(false), Err(anyhow::anyhow!("read failed"))] {
            let protected = !matches!(result, Ok(true));
            let error =
                super::check_source_removal(Err(anyhow::anyhow!("interrupted")), true, async {
                    result
                })
                .await
                .unwrap_err();
            assert_eq!(error.is::<music::UnconfirmedPlaylistWrite>(), protected);
        }
    }

    #[tokio::test]
    async fn a_skipped_rollback_is_not_reported_as_restored() {
        let song = TrackId::from("a");
        for present in [true, false] {
            let rollback = super::restore_playlist_song(&song, async { Ok(()) }, async {
                Ok(present.then(|| song.clone()).into_iter().collect())
            });
            let error =
                super::verify_move(async { anyhow::bail!("destination missing") }, rollback)
                    .await
                    .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<super::MoveRecovery>()
                    .unwrap()
                    .restored,
                present
            );
        }
    }

    #[tokio::test]
    async fn a_move_repairs_a_concurrent_deletion_or_restores_the_source() {
        let restored = std::cell::Cell::new(false);
        let rollback = || async {
            restored.set(true);
            Ok(())
        };
        let repair = super::ensure_destination(true, async { Ok(false) }, async { Ok(()) });
        assert!(!super::verify_move(repair, rollback()).await.unwrap());
        assert!(!restored.get());
        let failed = super::ensure_destination(true, async { Ok(false) }, async {
            anyhow::bail!("write failed")
        });
        let error = super::verify_move(failed, rollback()).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<super::MoveRecovery>()
                .unwrap()
                .restored
        );
        let error = super::verify_move(async { anyhow::bail!("destination missing") }, async {
            anyhow::bail!("source unavailable")
        })
        .await
        .unwrap_err();
        assert!(
            !error
                .downcast_ref::<super::MoveRecovery>()
                .unwrap()
                .restored
        );
        assert!(restored.get());
    }

    #[test]
    fn lost_reply_protects_the_attempted_song_but_not_unsent_songs() {
        let [a, b, c] = ["a", "b", "c"].map(TrackId::from);
        let back = super::Readds {
            restore: Vec::new(),
            append: vec![a.clone(), b.clone(), c],
        };
        let error = back.failed(
            anyhow::anyhow!("lost reply")
                .context(music::UnconfirmedPlaylistWrite)
                .context(music::UnconfirmedAddition(vec![b.clone()]))
                .context(music::PartialAddition(vec![a.clone()])),
            &super::Recordings::default(),
        );
        assert_eq!(error.downcast_ref::<super::Readds>().unwrap().append, [b]);
        assert_eq!(
            error.downcast_ref::<music::PartialAddition>().unwrap().0,
            [a]
        );
    }

    #[tokio::test]
    async fn partial_add_restores_existing_rows_and_cancels_only_confirmed_appends() {
        let mut queue = HeldQueue::default();
        let id = ItemId::provider("mix");
        let [a, b, c] = ["a", "b", "c"].map(TrackId::from);
        let rows = vec![a.clone(), b.clone(), c.clone()];
        let mut songs = rows.iter().cloned().map(bare).collect();
        queue.hold(id.clone(), None, 1, rows, |_| false);
        let before = queue.next;
        let back = super::Readds::resolve(
            &mut songs,
            &queue.withheld(&id, 1),
            &super::Recordings::default(),
            async { Ok([a.clone()].into_iter().collect()) },
        )
        .await
        .unwrap();
        assert_eq!(song_ids(&songs), [b.clone(), c.clone()]);
        let error = back.failed(
            anyhow::anyhow!("last song refused").context(music::PartialAddition(vec![b.clone()])),
            &super::Recordings::default(),
        );
        let present = error.downcast_ref::<super::Readds>().unwrap();
        let confirmed = error.downcast_ref::<music::PartialAddition>().unwrap();
        assert_eq!(
            queue
                .take_back_tracks(&id, 1, &present.restore, before, |_| false)
                .rows,
            [a]
        );
        assert_eq!(
            queue
                .take_back_tracks(&id, 1, &confirmed.0, before, |_| false)
                .rows,
            [b]
        );
        let writing = queue.start_next_waiting().unwrap();
        assert_eq!(queue.items[writing].rows, [c]);
    }

    #[test]
    fn partial_add_cannot_cancel_a_later_removal_in_the_same_toast() {
        let mut queue = HeldQueue::default();
        let id = ItemId::provider("mix");
        let [a, b] = ["a", "b"].map(TrackId::from);
        let at = queue.hold(id.clone(), None, 1, vec![a.clone()], |_| false);
        queue.items[at].stage = Stage::Shown(1);
        let before = queue.next;
        assert_eq!(
            queue.hold(id.clone(), None, 1, vec![b.clone()], |_| true),
            at
        );
        let confirmed = music::PartialAddition(vec![a.clone(), b.clone()]);
        let taken = queue.take_back_tracks(&id, 1, &confirmed.0, before, |_| true);
        assert_eq!(taken.rows, [a]);
        assert_eq!(queue.items[at].rows, [b]);
    }

    #[test]
    fn an_add_cannot_cancel_a_second_removal_after_undo() {
        let mut queue = HeldQueue::default();
        let id = ItemId::provider("mix");
        let track = TrackId::from("a");
        let at = queue.hold(id.clone(), None, 1, vec![track.clone()], |_| false);
        let before = queue.next;
        let hold = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(1);
        queue.take_back_hold(hold, [1, 1]).unwrap();
        let at = queue.hold(id.clone(), None, 1, vec![track.clone()], |_| false);
        queue.items[at].stage = Stage::Shown(2);
        let back = queue.take_back_tracks(&id, 1, std::slice::from_ref(&track), before, |_| true);
        assert!(back.rows.is_empty() && back.closed.is_empty());
        assert_eq!(queue.items[at].rows, [track]);
    }

    #[test]
    fn favorite_refresh_keeps_only_pending_edits() {
        let mut shelf = super::Held::empty(super::Shape::Saved);
        let a = TrackId::from("a");
        let b = TrackId::from("b");
        let c = TrackId::from("c");
        shelf.edits = vec![
            (a.clone(), None),
            (b.clone(), None),
            (c.clone(), Some(bare(c.clone()))),
        ];
        shelf.state = super::LibraryState::Ready(super::Ready {
            tracks: vec![bare(a.clone()), bare(b.clone())].into(),
            ..Default::default()
        });
        shelf.reapply_edits(|id| *id != b);
        assert_eq!(shelf.edits.len(), 2);
        // a second refresh that began before the like was answered still shows it
        shelf.state = super::LibraryState::Ready(super::Ready {
            tracks: vec![bare(a.clone())].into(),
            ..Default::default()
        });
        shelf.reapply_edits(|id| *id == c);
        let tracks = &shelf.ready().unwrap().tracks;
        assert!(tracks.iter().all(|track| track.id.as_ref() != Some(&a)));
        assert!(tracks.iter().any(|track| track.id.as_ref() == Some(&c)));
        assert_eq!(shelf.edits.len(), 1);
        shelf.reapply_edits(|_| false);
        assert!(shelf.edits.is_empty());
    }

    #[test]
    fn deleted_files_leave_only_surviving_rows_for_undo() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());
        let at = queue.hold(id, None, 1, vec![a.clone(), b.clone()], |_| false);
        let hold = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(10);
        assert!(queue.provisional(super::Shelf::Local));
        assert!(!queue.provisional(super::Shelf::Streaming));
        let changed = queue.prune_deleted(&[a].into_iter().collect());
        assert_eq!(changed.settled, [(hold, 10)]);
        assert_eq!(queue.items[at].rows, std::slice::from_ref(&b));
        let changed = queue.prune_deleted(&[b].into_iter().collect());
        assert_eq!(changed.closed, [10]);
        assert!(queue.take_back_hold(hold, [1, 1]).is_none());
        assert!(!queue.provisional(super::Shelf::Local));
    }

    struct FakeLocalMigrations {
        scan: u64,
        reconciled_scan: AtomicU64,
        fail_durable: AtomicBool,
        durable: Mutex<HashMap<(String, TrackId), TrackId>>,
        indexed: Mutex<HashSet<TrackId>>,
    }

    impl FakeLocalMigrations {
        fn new(
            durable: impl IntoIterator<Item = (&'static str, TrackId, TrackId)>,
            indexed: impl IntoIterator<Item = TrackId>,
        ) -> Arc<Self> {
            Self::for_scan(1, durable, indexed)
        }

        fn for_scan(
            scan: u64,
            durable: impl IntoIterator<Item = (&'static str, TrackId, TrackId)>,
            indexed: impl IntoIterator<Item = TrackId>,
        ) -> Arc<Self> {
            Arc::new(Self {
                scan,
                reconciled_scan: AtomicU64::new(scan),
                fail_durable: AtomicBool::new(false),
                durable: Mutex::new(
                    durable
                        .into_iter()
                        .map(|(playlist, from, to)| ((playlist.to_owned(), from), to))
                        .collect(),
                ),
                indexed: Mutex::new(indexed.into_iter().collect()),
            })
        }

        fn set_reconciled_scan(&self, scan: u64) {
            self.reconciled_scan.store(scan, Ordering::Relaxed);
        }

        fn set_fail_durable(&self, fail: bool) {
            self.fail_durable.store(fail, Ordering::Relaxed);
        }

        fn set_durable(&self, playlist: &str, original: TrackId, current: Option<TrackId>) {
            let mut durable = self.durable.lock().unwrap();
            match current {
                Some(target) => {
                    durable.insert((playlist.to_owned(), original), target);
                }
                None => {
                    durable.remove(&(playlist.to_owned(), original));
                }
            }
        }
    }

    impl PlaylistMigrations for FakeLocalMigrations {
        fn scan_id(&self) -> u64 {
            self.scan
        }

        fn reconciled_scan_id(&self) -> u64 {
            self.reconciled_scan.load(Ordering::Relaxed)
        }

        fn migrated_playlist_track(&self, playlist_id: &str, track: &TrackId) -> Option<TrackId> {
            let target = self
                .durable
                .lock()
                .unwrap()
                .get(&(playlist_id.to_owned(), track.clone()))?
                .clone();
            (target != *track).then_some(target)
        }

        fn durable_playlist_tracks(
            &self,
            playlist_id: &str,
            tracks: &mut dyn Iterator<Item = &TrackId>,
        ) -> anyhow::Result<DurablePlaylistTracks> {
            if self.fail_durable.load(Ordering::Relaxed) {
                anyhow::bail!("cannot read local playlist");
            }
            let stored = self.durable.lock().unwrap();
            let rows = tracks
                .filter_map(|track| {
                    stored
                        .get(&(playlist_id.to_owned(), track.clone()))
                        .map(|target| (track.clone(), target.clone()))
                })
                .collect();
            Ok(DurablePlaylistTracks {
                scan: self.reconciled_scan.load(Ordering::Relaxed),
                tracks: rows,
            })
        }

        fn indexes_track(&self, track: &TrackId) -> bool {
            self.indexed.lock().unwrap().contains(track)
        }
    }

    fn local_hold(scan: u64, migrations: Arc<FakeLocalMigrations>) -> Option<LocalHold> {
        Some(LocalHold {
            scan,
            client: None,
            migrations: Some(migrations),
            entries: Vec::new(),
        })
    }

    #[test]
    fn move_recovery_across_root_change_only_cancels_rows_held_at_start() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());
        let origin = FakeLocalMigrations::new([], [a.clone(), b.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(10);
        let before = queue.next;
        let targets = queue.targets(&id, 1);
        let joined = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![b.clone()],
            local_hold(1, origin),
            |_| true,
        );
        assert_eq!(at, joined);
        queue.release_stale_local(2);
        let taken =
            queue.take_back_targets(&id, None, &[a.clone(), b.clone()], &targets, before, |_| {
                false
            });
        assert_eq!(taken.rows, [a]);
        assert_eq!(queue.items[at].rows, [b]);
        assert_eq!(queue.items[at].stage, Stage::Waiting);
    }

    #[test]
    fn a_rescan_keeps_undo_and_writes_the_renamed_file() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let collided = ItemId::local("other");
        let old = TrackId::Local("a.flac".into());
        let new = TrackId::Local("b.flac".into());
        let origin = FakeLocalMigrations::new([("mix", old.clone(), new.clone())], [old.clone()]);
        let rescan = FakeLocalMigrations::new([], [new.clone()]);

        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![old.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(1);
        let collided_at = queue.hold_with(
            collided.clone(),
            None,
            1,
            vec![old.clone()],
            local_hold(1, origin),
            |_| false,
        );
        queue.items[collided_at].stage = Stage::Shown(2);

        let sync = queue.sync_local(1, rescan.as_ref());
        assert!(!sync.retry);
        assert_eq!(sync.changes.closed, [2]);
        assert_eq!(sync.dropped, [(collided.clone(), vec![old.clone()])]);
        assert!(!queue.has_pending(&collided));
        assert!(!queue.can_restore(&collided, 1, &new));
        assert!(
            queue
                .reconcile(&id, 1, &[bare(new.clone())], Some(1))
                .closed
                .is_empty()
        );
        assert!(queue.can_restore(&id, 1, &new));
        assert_eq!(queue.withheld(&id, 1), HashSet::from([new.clone()]));
        queue.release_all();
        let writing = queue.start_next_waiting().unwrap();
        // The hold keeps its original client and sends the original ID for per-client translation.
        assert_eq!(queue.items[writing].rows, [new]);
        assert_eq!(queue.requested.as_ref(), &[old]);
    }

    #[test]
    fn omitted_local_track_stays_queued_for_delete_without_inflating_counts_or_undo() {
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());

        // Single omitted track: detail omits A while SQLite still holds it. Reconcile closes the
        // Undo toast, excludes A from visible counts, and leaves A queued to delete on write.
        let mut queue = HeldQueue::default();
        let origin = FakeLocalMigrations::new([("mix", a.clone(), a.clone())], [a.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin),
            |_| false,
        );
        let hold_id = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(10);

        let changes = queue.reconcile(&id, 1, &[bare(b.clone())], Some(1));
        assert_eq!(changes.closed, [10]);
        assert_eq!(changes.rows, std::slice::from_ref(&a));
        assert!(queue.withheld(&id, 1).is_empty());
        assert_eq!(queue.withheld_count(&id, 1), 0);
        assert!(!queue.can_restore(&id, 1, &a));
        assert!(queue.take_back_hold(hold_id, [0, 1]).is_none());
        assert!(queue.has_pending(&id));
        assert!(queue.has_waiting());
        queue.release(hold_id);
        let writing = queue.start_next_waiting().unwrap();
        assert!(queue.items[writing].rows.is_empty());
        assert_eq!(queue.requested.as_ref(), std::slice::from_ref(&a));

        // Mixed hold [A, B]: A is omitted while B stays visible. Toast settles to 1, count
        // subtracts only B, and expiry still deletes both B and A from SQLite.
        let mut queue = HeldQueue::default();
        let origin = FakeLocalMigrations::new(
            [("mix", a.clone(), a.clone()), ("mix", b.clone(), b.clone())],
            [a.clone(), b.clone()],
        );
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone(), b.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        let hold_id = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(11);

        let changes = queue.reconcile(&id, 1, &[bare(b.clone())], Some(1));
        assert_eq!(changes.settled, [(hold_id, 11)]);
        assert_eq!(queue.withheld(&id, 1), HashSet::from([b.clone()]));
        assert_eq!(queue.withheld_count(&id, 1), 1);
        queue.release(hold_id);
        queue.start_next_waiting().unwrap();
        assert_eq!(queue.requested.as_ref(), &[a.clone(), b.clone()]);

        // Clicking Undo on a mixed hold restores only visible B and still writes omitted A.
        let mut queue = HeldQueue::default();
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone(), b.clone()],
            local_hold(1, origin),
            |_| false,
        );
        let hold_id = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(12);
        queue.reconcile(&id, 1, &[bare(b.clone())], Some(1));
        let restored = queue.take_back_hold(hold_id, [0, 1]).unwrap();
        assert_eq!(restored.rows, std::slice::from_ref(&b));
        assert!(queue.has_waiting());
        queue.start_next_waiting().unwrap();
        assert_eq!(queue.requested.as_ref(), std::slice::from_ref(&a));

        // Confirmed collision drops the hold completely so the surviving target row B is preserved.
        let mut queue = HeldQueue::default();
        let collided = FakeLocalMigrations::new([], [a.clone(), b.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a],
            local_hold(1, collided),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(13);
        let changes = queue.reconcile(&id, 1, &[bare(b)], Some(1));
        assert_eq!(changes.closed, [13]);
        assert!(!queue.has_pending(&id));
        assert!(queue.start_next_waiting().is_none());
    }

    #[test]
    fn in_flight_add_cancels_renamed_local_hold_without_cancelling_newer_removal() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());
        let x = TrackId::Local("x.flac".into());

        let origin = FakeLocalMigrations::new(
            [("mix", a.clone(), a.clone()), ("mix", x.clone(), x.clone())],
            [a.clone(), x.clone()],
        );
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone(), x.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        let hold_id = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(10);

        // In-flight Add starts before a same-root rescan renames A -> B and X -> A.
        let before = queue.next;
        let targets = queue.targets(&id, 1);

        origin.set_durable("mix", a.clone(), Some(b.clone()));
        origin.set_durable("mix", x, Some(a.clone()));
        let rescan = FakeLocalMigrations::new([], [a.clone(), b.clone()]);
        queue.sync_local(1, rescan.as_ref());
        assert_eq!(queue.items[at].rows, [b.clone(), a.clone()]);

        // Confirming A cancels only the original A row (now shown as B) and leaves X (now A) held.
        let taken = queue.take_back_targets(
            &id,
            Some(1),
            std::slice::from_ref(&a),
            &targets,
            before,
            |toast| toast == 10,
        );
        assert_eq!(taken.rows, std::slice::from_ref(&b));
        assert_eq!(taken.settled, [(hold_id, 10)]);
        assert_eq!(queue.items[at].rows, std::slice::from_ref(&a));

        // If the listener removes B again later, the earlier Add targets never cancel the new hold.
        let newer = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![b.clone()],
            local_hold(2, rescan),
            |_| true,
        );
        assert_ne!(newer, at);
        queue.items[newer].stage = Stage::Shown(11);
        let late = queue.take_back_targets(
            &id,
            Some(1),
            std::slice::from_ref(&a),
            &targets,
            before,
            |_| true,
        );
        assert!(late.rows.is_empty());
        assert!(late.closed.is_empty());
        assert_eq!(queue.items[newer].rows, [b]);
    }

    #[test]
    fn same_root_rescan_after_collision_keeps_original_client_and_drops_unresolved_hold() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());

        // Scan 1 holds A; Scan 2 collides A -> B so scan1 reports no durable row for A.
        let scan1 =
            FakeLocalMigrations::new([("mix", a.clone(), a.clone())], [a.clone(), b.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, scan1.clone()),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(20);

        // Collision drops the durable row from scan1; even if a later scan reuses path A for a
        // different file, sync_local drops the collided hold rather than rebinding to scan2.
        scan1.set_durable("mix", a.clone(), None);
        let scan2 =
            FakeLocalMigrations::new([("mix", a.clone(), a.clone())], [a.clone(), b.clone()]);
        let sync = queue.sync_local(1, scan2.as_ref());
        assert!(!sync.retry);
        assert_eq!(sync.changes.closed, [20]);
        assert_eq!(sync.dropped, [(id.clone(), vec![a.clone()])]);
        assert!(!queue.has_pending(&id));
        assert!(queue.start_next_waiting().is_none());

        // A surviving hold from scan 1 retains scan 1's context across scan 2 and does not
        // coalesce with a new removal taken under scan 2.
        scan1.set_durable("mix", b.clone(), Some(b.clone()));
        let first = queue.hold_with(id.clone(), None, 1, vec![b], local_hold(1, scan1), |_| {
            false
        });
        queue.items[first].stage = Stage::Shown(21);
        queue.sync_local(1, scan2.as_ref());
        assert_eq!(queue.items[first].local.as_ref().unwrap().scan, 1);

        let second = queue.hold_with(id, None, 1, vec![a], local_hold(2, scan2), |toast| {
            toast == 21
        });
        assert_ne!(second, first);
    }

    #[test]
    fn store_read_failure_preserves_local_hold_and_retries_until_confirmed() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());

        let origin = FakeLocalMigrations::for_scan(1, [("mix", a.clone(), a.clone())], [a.clone()]);
        let rescan = FakeLocalMigrations::for_scan(1, [], [a.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(30);

        // A transient SQLite read error keeps the hold and Undo offer intact and requests retry.
        origin.set_fail_durable(true);
        let sync = queue.sync_local(1, rescan.as_ref());
        assert!(sync.retry);
        assert!(sync.changes.closed.is_empty());
        assert!(sync.dropped.is_empty());
        assert_eq!(queue.withheld(&id, 1), HashSet::from([a.clone()]));
        assert!(queue.can_restore(&id, 1, &a));

        let reconciled = queue.reconcile(&id, 1, &[], Some(1));
        assert!(reconciled.retry);
        assert!(reconciled.closed.is_empty());
        assert!(queue.can_restore(&id, 1, &a));

        // Once reads recover with a confirmed empty result, retry drops the hold and closes Undo.
        origin.set_durable("mix", a.clone(), None);
        origin.set_fail_durable(false);
        let sync = queue.sync_local(1, rescan.as_ref());
        assert!(!sync.retry);
        assert_eq!(sync.changes.closed, [30]);
        assert_eq!(sync.dropped, [(id.clone(), vec![a])]);
        assert!(!queue.has_pending(&id));
        assert!(queue.start_next_waiting().is_none());
    }

    #[test]
    fn stale_scan_reconcile_preserves_local_hold_and_undo_across_rename() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());

        let origin = FakeLocalMigrations::for_scan(1, [("mix", a.clone(), a.clone())], [a.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(40);

        // Scan 2 reconciles A -> B in SQLite before scan 1's playlist read finishes.
        origin.set_durable("mix", a.clone(), Some(b.clone()));
        origin.set_reconciled_scan(2);

        // Stale reads from scan 1 (either pre-migration [A] or torn empty []) must not release the
        // hold or close the Undo toast.
        let stale_old = queue.reconcile(&id, 1, &[bare(a.clone())], Some(1));
        assert!(stale_old.retry);
        assert!(stale_old.closed.is_empty());
        assert!(queue.can_restore(&id, 1, &a));
        assert_eq!(queue.items[at].stage, Stage::Shown(40));

        let stale_empty = queue.reconcile(&id, 1, &[], Some(1));
        assert!(stale_empty.retry);
        assert!(stale_empty.closed.is_empty());
        assert!(queue.can_restore(&id, 1, &a));

        let untagged = queue.reconcile(&id, 1, &[], None);
        assert!(untagged.retry);
        assert!(untagged.closed.is_empty());

        // Once scan 2 installs, sync_local and a scan-2 playlist read match and keep Undo for B.
        let rescan = FakeLocalMigrations::for_scan(2, [], [b.clone()]);
        let sync = queue.sync_local(1, rescan.as_ref());
        assert!(!sync.retry);
        assert!(sync.changes.closed.is_empty());
        assert_eq!(sync.held, [(id.clone(), vec![b.clone()])]);
        assert_eq!(queue.withheld(&id, 1), HashSet::from([b.clone()]));
        assert!(queue.can_restore(&id, 1, &b));

        let fresh = queue.reconcile(&id, 1, &[bare(b.clone())], Some(2));
        assert!(!fresh.retry);
        assert!(fresh.closed.is_empty());
        assert!(queue.can_restore(&id, 1, &b));
    }

    #[test]
    fn deleting_a_reused_original_path_keeps_the_pending_removal_for_the_renamed_file() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());

        // Remove A, rename A -> B, and rescan so the hold shows B while keeping original = A.
        let origin = FakeLocalMigrations::for_scan(1, [("mix", a.clone(), b.clone())], [a.clone()]);
        let rescan = FakeLocalMigrations::for_scan(1, [], [a.clone(), b.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(50);
        let sync = queue.sync_local(1, rescan.as_ref());
        assert!(!sync.retry);
        assert_eq!(queue.withheld(&id, 1), HashSet::from([b.clone()]));

        // Deleting a different file now at A must keep the pending removal for B.
        let pruned = queue.prune_deleted(&HashSet::from([a.clone()]));
        assert!(pruned.closed.is_empty());
        assert_eq!(queue.withheld(&id, 1), HashSet::from([b.clone()]));
        assert!(queue.can_restore(&id, 1, &b));

        // Even when B is omitted from the active scan (not visible), deleting A keeps the hold
        // while deleting B retires it.
        let omitted = FakeLocalMigrations::for_scan(1, [], [a.clone()]);
        let sync = queue.sync_local(1, omitted.as_ref());
        assert!(!sync.retry);
        assert_eq!(sync.changes.closed, [50]);
        assert!(queue.has_pending(&id));
        let pruned = queue.prune_deleted(&HashSet::from([a.clone()]));
        assert!(pruned.closed.is_empty());
        assert!(queue.has_pending(&id));

        let pruned = queue.prune_deleted(&HashSet::from([b.clone()]));
        assert!(pruned.closed.is_empty());
        assert!(!queue.has_pending(&id));

        // Deleting B directly while visible also retires its hold and closes Undo.
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(51);
        queue.sync_local(1, rescan.as_ref());
        let pruned = queue.prune_deleted(&HashSet::from([b]));
        assert_eq!(pruned.closed, [51]);
        assert!(!queue.has_pending(&id));

        // An omitted row that never migrated still retires when its own path is deleted.
        let unchanged =
            FakeLocalMigrations::for_scan(1, [("mix", a.clone(), a.clone())], [a.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, unchanged),
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(52);
        let empty = FakeLocalMigrations::for_scan(1, [], []);
        queue.sync_local(1, empty.as_ref());
        assert!(queue.has_pending(&id));
        queue.prune_deleted(&HashSet::from([a]));
        assert!(!queue.has_pending(&id));
    }

    #[test]
    fn late_durable_lookup_does_not_override_undo_or_a_newer_removal() {
        let mut queue = HeldQueue::default();
        let id = ItemId::local("mix");
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());

        let origin = FakeLocalMigrations::for_scan(1, [("mix", a.clone(), a.clone())], [a.clone()]);
        let at = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        let old_hold = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(60);

        // Start an off-thread lookup that observes A as absent in SQLite.
        let queries = queue.durable_queries(1, Some(&id));
        origin.set_durable("mix", a.clone(), None);
        let late_answers = super::run_durable_queries(queries);

        // Before the late answer lands, the listener undoes and then removes A again (new hold id)
        // and also removes B into that new hold.
        let restored = queue.take_back_hold(old_hold, [0, 1]).unwrap();
        assert_eq!(restored.rows, std::slice::from_ref(&a));
        let newer = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![a.clone()],
            local_hold(1, origin.clone()),
            |_| false,
        );
        queue.items[newer].stage = Stage::Shown(61);
        let joined = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![b.clone()],
            local_hold(1, origin.clone()),
            |toast| toast == 61,
        );
        assert_eq!(joined, newer);

        let expected = [a, b];
        let changes = queue.apply_reconcile(&id, 1, &expected, Some(1), &late_answers);
        assert!(changes.closed.is_empty());
        assert!(changes.rows.is_empty());
        assert_eq!(queue.withheld(&id, 1), HashSet::from(expected));

        // A late answer for the same hold must also keep a row coalesced after the query began.
        let queries = queue.durable_queries(1, Some(&id));
        let c = TrackId::Local("c.flac".into());
        let coalesced = queue.hold_with(
            id.clone(),
            None,
            1,
            vec![c.clone()],
            local_hold(1, origin),
            |toast| toast == 61,
        );
        assert_eq!(coalesced, newer);
        let answers = super::run_durable_queries(queries);
        let changes = queue.apply_reconcile(&id, 1, std::slice::from_ref(&c), Some(1), &answers);
        assert_eq!(changes.settled, [(queue.items[newer].id, 61)]);
        assert_eq!(queue.withheld(&id, 1), HashSet::from([c]));
    }

    #[test]
    fn summaries_overlapping_a_write_keep_the_already_adjusted_count() {
        let mut queue = HeldQueue::default();
        let id = ItemId::provider("mix");
        let before = queue.generation;
        let at = queue.hold(id.clone(), None, 1, vec![TrackId::from("a")], |_| false);
        assert!(!queue.overlaps_write(&id, before));
        let hold = queue.items[at].id;
        queue.start_next_waiting();
        let during = queue.generation;
        assert!(queue.overlaps_write(&id, during));
        assert!(!queue.overlaps_write(&ItemId::provider("other"), during));
        queue.finish(hold).unwrap();
        assert!(queue.overlaps_write(&id, before));
        assert!(queue.overlaps_write(&id, during));
        assert!(!queue.overlaps_write(&id, queue.generation));
        assert!(queue.last_removal[&id] > during);
        assert_eq!(queue.summary_count(&id, before, || None, || 2), None);
        assert!(!queue.writing_playlist(&id));
        assert_eq!(queue.summary_count(&id, before, || Some(1), || 2), Some(1));
        assert_eq!(
            queue.summary_count(&id, queue.generation, || None, || 1),
            Some(1)
        );
    }

    #[test]
    fn failed_sequential_removal_only_restores_unconfirmed_rows() {
        let mut queue = HeldQueue::default();
        let id = ItemId::provider("mix");
        let [a, b] = ["a", "b"].map(TrackId::from);
        queue.hold(
            id.clone(),
            None,
            1,
            vec![a.clone(), b.clone(), a.clone()],
            |_| false,
        );
        let at = queue.start_next_waiting().unwrap();
        // A refresh observes A gone before B fails. The prefix still names A.
        queue.reconcile(&id, 1, &[bare(b.clone())], None);
        assert_eq!(queue.confirm_prefix(1), Some((id, vec![a])));
        assert_eq!(queue.items[at].rows, vec![b]);
    }

    #[tokio::test]
    async fn readding_a_remotely_deleted_song_keeps_it_in_the_write() {
        let [a, b] = ["a", "b"].map(TrackId::from);
        let pending = [a.clone(), b.clone()].into_iter().collect();
        for mut songs in [
            vec![bare(a.clone())],
            vec![bare(a.clone()), bare(b.clone())],
        ] {
            let before = songs.len();
            let back = super::Readds::resolve(
                &mut songs,
                &pending,
                &super::Recordings::default(),
                async { Ok([b.clone()].into_iter().collect()) },
            )
            .await
            .unwrap();
            assert_eq!(back.append, std::slice::from_ref(&a));
            assert_eq!(back.restore.len(), before - 1);
            assert_eq!(song_ids(&songs), std::slice::from_ref(&a));
        }
        let mut songs = vec![bare(a)];
        assert!(
            super::Readds::resolve(&mut songs, &pending, &super::Recordings::default(), async {
                anyhow::bail!("offline")
            })
            .await
            .is_err()
        );
        assert_eq!(songs.len(), 1);
    }

    /// A song added back under another of its ids, as a Musicat playlist takes an outside YouTube
    /// song for the catalogue's own, cancels the removal held for it instead of letting it run.
    #[tokio::test]
    async fn readding_under_another_id_of_the_recording_cancels_its_removal() {
        struct Catalogue;
        impl music::features::SongIdentity for Catalogue {
            fn recording(&self, song: &TrackId) -> TrackId {
                song.inside().unwrap_or_else(|| song.clone())
            }
        }
        let recordings = super::Recordings(Some(Arc::new(Catalogue)));
        let mut queue = HeldQueue::default();
        let id = ItemId::provider("mix");
        let held = TrackId::from("aaaaaaaaaaa");
        let again = TrackId::outside("youtube", "aaaaaaaaaaa");
        queue.hold(id.clone(), None, 1, vec![held.clone()], |_| false);
        assert!(!queue.can_restore(&id, 1, &again));
        assert_eq!(
            queue.restorable(&id, 1, &again, &recordings),
            std::slice::from_ref(&held)
        );
        let mut songs = vec![bare(again)];
        let back =
            super::Readds::resolve(&mut songs, &queue.withheld(&id, 1), &recordings, async {
                Ok([held.clone()].into_iter().collect())
            })
            .await
            .unwrap();
        assert!(songs.is_empty());
        assert_eq!(back.restore, std::slice::from_ref(&held));
        let taken = queue.take_back_tracks(&id, 1, &back.restore, queue.next, |_| false);
        assert_eq!(taken.rows, [held]);
        assert!(queue.items.is_empty());
    }

    #[tokio::test]
    async fn an_album_cancels_only_overlapping_removals_before_adding_new_songs() {
        let mut queue = HeldQueue::default();
        let id = ItemId::provider("mix");
        let [a, b, c] = ["a", "b", "c"].map(TrackId::from);
        let at = queue.hold(id.clone(), None, 1, vec![a.clone(), c.clone()], |_| false);
        queue.items[at].stage = Stage::Shown(12);
        let mut songs = vec![bare(a.clone()), bare(b.clone())];
        let back = super::Readds::resolve(
            &mut songs,
            &queue.withheld(&id, 1),
            &super::Recordings::default(),
            async { Ok([a.clone()].into_iter().collect()) },
        )
        .await
        .unwrap()
        .restore;
        assert_eq!(super::song_ids(&songs), vec![b]);
        assert_eq!(
            queue
                .take_back_tracks(&id, 1, &back, queue.next, |_| true)
                .rows,
            vec![a]
        );
        assert_eq!(queue.release_all(), vec![12]);
        assert!(queue.release_all().is_empty());
        let writing = queue.start_next_waiting().unwrap();
        assert_eq!(queue.items[writing].rows, vec![c]);
        assert!(queue.start_next_waiting().is_none());
    }

    #[test]
    fn complete_snapshot_limits_undo_and_expired_partial_restore_releases_the_rest() {
        let playlist = ItemId::provider("mix");
        let a = TrackId::from("a");
        let b = TrackId::from("b");
        let c = TrackId::from("c");
        let mut queue = HeldQueue::default();
        let at = queue.hold(
            playlist.clone(),
            None,
            1,
            vec![a.clone(), a.clone(), b.clone(), c.clone()],
            |_| false,
        );
        queue.items[at].stage = Stage::Shown(10);
        let tracks = [a.clone(), b.clone()].map(|id| Track {
            id: Some(id),
            ..Track::default()
        });
        let changes = queue.reconcile(&playlist, 1, &tracks, None);
        assert_eq!(changes.rows, vec![c]);
        assert!(queue.overlaps_write(&playlist, 0));
        let confirmed = queue.generation;
        assert_eq!(queue.withheld_count(&playlist, 1), 2);
        assert!(queue.can_restore(&playlist, 1, &a));
        assert!(!queue.can_restore(&playlist, 2, &a));
        let taken =
            queue.take_back_tracks(&playlist, 1, std::slice::from_ref(&a), queue.next, |_| {
                false
            });
        assert_eq!(taken.rows, vec![a]);
        assert_eq!(queue.generation, confirmed);
        assert!(queue.can_restore(&playlist, 1, &b));
        assert_eq!(queue.start_next_waiting(), Some(at));
        assert!(!queue.can_restore(&playlist, 1, &b));
    }

    #[test]
    fn held_queue_coalesces_removals_and_readd_cancels_by_ids_or_songs() {
        let playlist = ItemId::provider("mix");
        let a = TrackId::from("a");
        let b = TrackId::outside("youtube", VIDEO);
        let c = TrackId::from("c");
        let mut queue = HeldQueue::default();

        let first = queue.hold(
            playlist.clone(),
            Some("Mix".into()),
            1,
            vec![a.clone(), b.clone(), b.clone()],
            |_| false,
        );
        queue.items[first].stage = Stage::Shown(10);

        // second removal while toast 10 is still up joins it
        let second = queue.hold(
            playlist.clone(),
            Some("Mix".into()),
            1,
            vec![c.clone()],
            |toast| toast == 10,
        );
        assert_eq!(second, first);
        assert_eq!(queue.withheld_count(&playlist, 1), 4);
        assert_eq!(
            distinct(&queue.items[first].rows),
            vec![a.clone(), b.clone(), c.clone()]
        );

        // re-adding via whole songs cancels both copies of `b` and settles toast 10
        let song_add = Addition::Songs(vec![Track {
            id: Some(b.clone()),
            name: "Outside Cut".into(),
            ..Track::default()
        }]);
        let taken = queue.take_back_tracks(&playlist, 1, &song_add.ids(), queue.next, |toast| {
            toast == 10
        });
        assert_eq!(taken.rows, vec![b.clone(), b]);
        assert!(taken.closed.is_empty());
        assert_eq!(taken.settled, vec![(queue.items[first].id, 10)]);
        assert_eq!(queue.withheld_count(&playlist, 1), 2);

        // re-adding the rest via ids closes toast 10 and clears the entry
        let id_add = Addition::Tracks(vec![a.clone(), c.clone()]);
        let taken =
            queue.take_back_tracks(&playlist, 1, &id_add.ids(), queue.next, |toast| toast == 10);
        assert_eq!(taken.rows, vec![a, c]);
        assert_eq!(taken.closed, vec![10]);
        assert!(taken.settled.is_empty());
        assert!(!queue.has_pending(&playlist));
    }

    #[test]
    fn held_queue_releases_for_reorder_and_expiry_and_settles_on_finish() {
        let playlist = ItemId::provider("mix");
        let a = TrackId::from("a");
        let mut queue = HeldQueue::default();

        let at = queue.hold(
            playlist.clone(),
            Some("Mix".into()),
            1,
            vec![a.clone()],
            |_| false,
        );
        let hold_id = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(20);

        // reorder closes the toast and releases the removal to Waiting
        assert_eq!(queue.release_playlist(&playlist), vec![20]);
        assert!(queue.has_waiting());
        assert!(queue.has_pending(&playlist));

        // starting the write moves it to Writing; finishing removes it
        let writing = queue.start_next_waiting().expect("waiting removal");
        assert_eq!(queue.items[writing].stage, Stage::Writing);
        assert!(queue.is_writing());

        // a re-add cannot cancel a removal already in flight
        let taken =
            queue.take_back_tracks(&playlist, 1, std::slice::from_ref(&a), queue.next, |_| true);
        assert!(taken.rows.is_empty());

        let finished = queue.finish(hold_id).expect("finished removal");
        assert_eq!(finished.rows, vec![a]);
        assert!(!queue.has_pending(&playlist));
    }

    #[test]
    fn held_queue_drops_streaming_on_account_switch_and_preserves_local_on_root_change() {
        let streaming = ItemId::provider("stream-mix");
        let local = ItemId::local("local-mix");
        let a = TrackId::from("a");
        let b = TrackId::Local("C:/music/b.flac".into());
        let c = TrackId::Local("C:/music/c.flac".into());
        let mut queue = HeldQueue::default();

        let s = queue.hold(streaming.clone(), None, 1, vec![a], |_| false);
        queue.items[s].stage = Stage::Shown(30);
        let l = queue.hold(local.clone(), None, 2, vec![b.clone()], |_| false);
        queue.items[l].stage = Stage::Writing;

        // account switch drops streaming (closing toast 30) and re-queues local Writing -> Waiting
        let closed = queue.forget_streaming(false, false);
        assert_eq!(closed, vec![30]);
        assert!(!queue.has_pending(&streaming));
        assert!(queue.has_waiting());

        // a second streaming hold from an earlier account is dropped when stale waiting drains
        let stale_stream = queue.hold(streaming.clone(), None, 1, vec![TrackId::from("x")], |_| {
            false
        });
        assert_eq!(queue.items[stale_stream].stage, Stage::Waiting);

        // changing local roots closes stale local Undo toasts, preserves the edit for the shared
        // store, and keeps stale selections out of the new scan's epoch
        let shown = queue.hold(local.clone(), None, 2, vec![c.clone()], |_| false);
        let shown_id = queue.items[shown].id;
        queue.items[shown].stage = Stage::Shown(40);
        assert!(queue.release_stale_local(2).is_empty());
        assert_eq!(queue.items[shown].stage, Stage::Shown(40));

        let closed = queue.release_stale_local(3);
        assert_eq!(closed, vec![40]);
        assert_eq!(queue.items[shown].stage, Stage::Waiting);
        assert!(queue.take_back_hold(shown_id, [2, 3]).is_none());

        // stale waiting streaming holds drop, while stale-epoch local holds stay queued to write
        queue.drop_stale_waiting([2, 3]);
        assert!(!queue.has_pending(&streaming));
        assert!(queue.has_pending(&local));
        assert!(queue.provisional(super::Shelf::Local));

        // under the new local epoch, stale holds do not affect counts, restore, reconcile, or remap
        assert!(queue.withheld(&local, 3).is_empty());
        assert_eq!(queue.withheld_count(&local, 3), 0);
        assert!(!queue.can_restore(&local, 3, &b));
        assert!(!queue.can_restore(&local, 3, &c));
        let reconciled = queue.reconcile(&local, 3, &[], None);
        assert!(reconciled.rows.is_empty());
        let moved = FakeLocalMigrations::new([], [TrackId::Local("C:/music/moved.flac".into())]);
        let sync = queue.sync_local(3, moved.as_ref());
        assert!(sync.changes.closed.is_empty() && sync.dropped.is_empty());

        let first = queue.start_next_waiting().expect("first local removal");
        let first_id = queue.items[first].id;
        assert_eq!(queue.requested.as_ref(), &[b]);
        queue.finish(first_id).expect("first finished");

        let second = queue.start_next_waiting().expect("second local removal");
        let second_id = queue.items[second].id;
        assert_eq!(queue.requested.as_ref(), &[c]);
        queue.finish(second_id).expect("second finished");
        assert!(!queue.has_pending(&local));
        assert!(!queue.provisional(super::Shelf::Local));
    }

    #[test]
    fn account_change_leaves_a_running_local_write_to_settle_itself() {
        let local = ItemId::local("local-mix");
        let b = TrackId::Local("C:/music/b.flac".into());
        let mut queue = HeldQueue::default();
        queue.hold(local.clone(), None, 2, vec![b.clone()], |_| false);
        let writing = queue.start_next_waiting().expect("local removal");
        let hold = queue.items[writing].id;

        assert!(queue.forget_streaming(true, true).is_empty());
        assert_eq!(queue.items[writing].stage, Stage::Writing);
        assert_eq!(queue.requested.as_ref(), &[b]);
        assert!(queue.finish(hold).is_some());
        assert!(!queue.has_pending(&local));
    }

    #[test]
    fn stale_local_undo_refuses_restore_and_queues_write() {
        let local = ItemId::local("local-mix");
        let b = TrackId::Local("C:/music/b.flac".into());
        let mut queue = HeldQueue::default();

        let at = queue.hold(local.clone(), None, 1, vec![b.clone()], |_| false);
        let hold_id = queue.items[at].id;
        queue.items[at].stage = Stage::Shown(50);

        assert!(queue.take_back_hold(hold_id, [0, 2]).is_none());
        assert_eq!(queue.items[at].stage, Stage::Waiting);
        assert!(queue.has_pending(&local));
        let writing = queue.start_next_waiting().expect("queued for write");
        assert_eq!(queue.items[writing].rows, vec![b]);
    }

    #[test]
    fn menu_removal_counts_both_saved_spellings_during_undo() {
        let numeric = TrackId::outside(music::SOUNDCLOUD, "42");
        let legacy = TrackId::outside(music::SOUNDCLOUD, "soundcloud:tracks:42");
        let playlist = ItemId::provider("mix");
        for copies in [
            vec![legacy.clone(), numeric.clone()],
            vec![numeric.clone(), legacy.clone()],
        ] {
            let mut membership = Membership::new(copies.clone(), None);
            let rows = membership.selected_rows(std::slice::from_ref(&numeric));
            assert_eq!(rows, copies);
            let mut queue = HeldQueue::default();
            let at = queue.hold(playlist.clone(), None, 1, rows, |_| false);
            queue.items[at].stage = Stage::Shown(10);
            assert_eq!(queue.withheld_count(&playlist, 1), 2);
            membership.remove(&numeric);
            let restored = queue.take_back_tracks(
                &playlist,
                1,
                std::slice::from_ref(&legacy),
                queue.next,
                |_| true,
            );
            membership.extend(restored.rows);
            assert_eq!(membership.selected_rows(&copies), copies);
            assert_eq!(queue.withheld_count(&playlist, 1), 0);
        }
    }

    #[test]
    fn soundcloud_holds_reconcile_dual_spellings_and_request_authoritative_refresh() {
        let legacy = TrackId::outside(music::SOUNDCLOUD, "soundcloud:tracks:42");
        let numeric = TrackId::outside(music::SOUNDCLOUD, "42");
        let native = TrackId::from(VIDEO);
        let streaming = ItemId::provider("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11");
        let local = ItemId::local("mix");

        assert!(needs_removal_count_refresh(
            &streaming,
            std::slice::from_ref(&numeric)
        ));
        assert!(!needs_removal_count_refresh(
            &local,
            std::slice::from_ref(&numeric)
        ));
        assert!(!needs_removal_count_refresh(
            &streaming,
            std::slice::from_ref(&native)
        ));

        // Reconciling a numeric hold against a playlist containing both legacy URN and numeric
        // copies expands the hold to both stored rows without double-counting either spelling.
        let mut queue = HeldQueue::default();
        let at = queue.hold(streaming.clone(), None, 1, vec![numeric.clone()], |_| false);
        queue.items[at].stage = Stage::Shown(70);
        let saved = [bare(legacy.clone()), bare(numeric.clone()), bare(native)];
        let changes = queue.reconcile(&streaming, 1, &saved, None);
        assert!(changes.rows.is_empty());
        assert_eq!(queue.items[at].rows, [legacy.clone(), numeric.clone()]);
        assert_eq!(queue.withheld_count(&streaming, 1), 2);
        assert!(queue.can_restore(&streaming, 1, &legacy));
        assert!(queue.can_restore(&streaming, 1, &numeric));

        let withheld = HashSet::from([numeric.clone()]);
        assert_eq!(adjusted_track_count(3, &withheld, 2, Some(&saved)), 1);

        // Re-adding by numeric id cancels both stored spellings of the same recording.
        let taken = queue.take_back_tracks(
            &streaming,
            1,
            std::slice::from_ref(&numeric),
            queue.next,
            |toast| toast == 70,
        );
        assert_eq!(taken.rows, [legacy, numeric]);
        assert_eq!(taken.closed, [70]);
        assert!(!queue.has_pending(&streaming));
    }

    #[tokio::test]
    async fn only_failures_after_the_destination_write_are_partial_moves() {
        let playlist = ItemId::provider("target");
        let track = TrackId::outside(music::SOUNDCLOUD, "42");

        // Destination add failure does not run the source removal or trigger partial reconciliation.
        let mut removed_called = false;
        let err = super::transfer_song(
            &playlist,
            std::slice::from_ref(&track),
            async { anyhow::bail!("add refused") },
            async {
                removed_called = true;
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(!removed_called);
        assert!(!err.is::<PartialPlaylistMove>());

        // A missing source must never be mistaken for a deleted destination.
        let err = super::transfer_song(
            &playlist,
            std::slice::from_ref(&track),
            async { Ok(false) },
            async { Err(anyhow::Error::new(music::Gone)) },
        )
        .await
        .unwrap_err();
        assert!(err.is::<PartialPlaylistMove>());
        assert!(err.is::<super::DestinationWrite>());
        assert!(music::Gone::of(&err));

        // Normal success preserves whether the destination already held the song for Undo.
        assert!(
            !super::transfer_song(
                &playlist,
                std::slice::from_ref(&track),
                async { Ok(false) },
                async { Ok(()) }
            )
            .await
            .unwrap()
        );
        assert!(
            super::transfer_song(
                &playlist,
                std::slice::from_ref(&track),
                async { Ok(true) },
                async { Ok(()) }
            )
            .await
            .unwrap()
        );
    }

    #[test]
    fn streaming_shelf_ownership_matches_only_its_recorded_scope() {
        let mut held = super::Held::empty(Shape::Saved);
        assert!(!held.owns(super::Shelf::Streaming, None));
        assert!(!held.owns(super::Shelf::Streaming, Some("musicat/a")));
        assert!(held.owns(super::Shelf::Local, None));
        assert!(held.owns(super::Shelf::Local, Some("musicat/a")));

        held.owner = Some("musicat/a".to_owned());
        assert!(held.owns(super::Shelf::Streaming, Some("musicat/a")));
        assert!(!held.owns(super::Shelf::Streaming, Some("musicat/b")));
        assert!(!held.owns(super::Shelf::Streaming, None));

        held.clear(Shape::Saved);
        assert!(!held.owns(super::Shelf::Streaming, Some("musicat/a")));
    }

    #[test]
    fn switching_streaming_owner_drops_stale_rows_while_same_owner_keeps_them() {
        let mut held = super::Held::empty(Shape::Saved);
        held.owner = Some("musicat/a".to_owned());
        held.stale.insert(LibraryPart::Tracks);
        held.state = LibraryState::Ready(super::Ready::default());

        assert!(!held.adopt_owner(
            super::Shelf::Streaming,
            Shape::Saved,
            Some("musicat/a".to_owned()),
        ));
        assert!(held.stale.contains(&LibraryPart::Tracks));
        assert!(matches!(held.state, LibraryState::Ready(_)));

        assert!(held.adopt_owner(
            super::Shelf::Streaming,
            Shape::Saved,
            Some("musicat/b".to_owned()),
        ));
        assert!(held.stale.is_empty());
        assert!(matches!(held.state, LibraryState::Empty));
        assert!(held.owns(super::Shelf::Streaming, Some("musicat/b")));
    }
}
