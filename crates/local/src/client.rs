use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use music::cover::{self, CoverLimits};
use music::features::{
    DurablePlaylistTracks, FileDeletion, PartialAlbumDate, PlaylistCovers, PlaylistFiles,
    PlaylistMigrations, PlaylistOrder, TagEditing,
};
use music::order;
use music::{
    Album, AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, CoverOrigin, Genre,
    GenreDetail, GenreItem, GenreSection, HomeFeed, ImportedPlaylist, ItemId, LOCAL_GENRE_PREFIX,
    MediaKind, MusicApi, Playlist, PlaylistDetail, SavedArtist, ScanReport, Track, TrackId,
    TrackTags, UserProfile, distinct_covers,
};
use storage::Database;
use tokio::sync::watch;

use super::index::Index;
use super::scan::{self, Scanned};
use super::store::{Starred, Store, Stored, TrackMigration};
use super::{m3u, tags, wire};

const COVERS: usize = 4;
const NOT_SUPPORTED: &str = "local playlists are not shared";
/// A local cover is kept no larger than a big screen shows it.
const COVER_LIMITS: CoverLimits = CoverLimits {
    side: 1200,
    bytes: 2 * 1024 * 1024,
};
/// How long a single-item save/unsave waits for others to join its batch.
const COALESCE: Duration = Duration::from_millis(10);
/// Monotonic identifier assigned to each local scan client.
static NEXT_SCAN: AtomicU64 = AtomicU64::new(1);

/// Where a new cover for `playlist_id` goes, in Musicat's data folder rather than the cache,
/// since the listener's picture cannot be fetched again.
fn cover_path(playlist_id: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis())
        .unwrap_or_default();
    let name: String = playlist_id
        .chars()
        .map(|letter| match letter.is_ascii_alphanumeric() {
            true => letter,
            false => '_',
        })
        .collect();
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(instance::Instance::current().folder())
        .join("playlist-covers")
        .join(format!("{name}-{stamp}.jpg"))
}

/// Deletes a cover file no playlist points at any more. A file that is already gone is fine.
fn discard(cover: Option<PathBuf>) {
    if let Some(path) = cover
        && let Err(error) = std::fs::remove_file(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("local: cannot delete {}: {error}", path.display());
    }
}

/// What one batch of favorite changes came to, shared by every call that joined it.
type Outcome = watch::Sender<Option<Result<(), String>>>;

/// Favorite changes of one kind waiting a moment for others to join them, so a burst of single
/// saves reaches the database in one write. Every call that joined a batch answers with its
/// result.
#[derive(Default)]
struct PendingSaves(Mutex<Batch>);

/// The latest wanted saved state per id, and where the batch's result goes.
#[derive(Default)]
struct Batch {
    wanted: HashMap<String, bool>,
    outcome: Option<Outcome>,
}

impl PendingSaves {
    /// Asks for `id` to end up saved or not, writing it with whatever else arrives within
    /// `COALESCE` through `write`, which takes the ids and whether they are saved. A later call
    /// for the same id within the window replaces this one.
    async fn settle(
        &self,
        id: &str,
        saved: bool,
        write: impl Fn(&[String], bool) -> Result<()>,
    ) -> Result<()> {
        let mut done = {
            let mut batch = self.0.lock().unwrap();
            batch.wanted.insert(id.to_owned(), saved);
            batch
                .outcome
                .get_or_insert_with(|| watch::channel(None).0)
                .subscribe()
        };
        tokio::time::sleep(COALESCE).await;
        let taken = {
            let mut batch = self.0.lock().unwrap();
            batch
                .outcome
                .take()
                .map(|outcome| (outcome, std::mem::take(&mut batch.wanted)))
        };
        // the first call to wake writes the batch, the others wait for its result
        if let Some((outcome, wanted)) = taken {
            let (star, unstar): (Vec<_>, Vec<_>) =
                wanted.into_iter().partition(|(_, saved)| *saved);
            let ids = |part: Vec<(String, bool)>| -> Vec<String> {
                part.into_iter().map(|(id, _)| id).collect()
            };
            let result = write(&ids(star), true).and_then(|()| write(&ids(unstar), false));
            outcome.send_replace(Some(result.map_err(|error| format!("{error:#}"))));
        }
        let result = done
            .wait_for(Option::is_some)
            .await
            .context("cannot update local favorites")?
            .clone()
            .context("cannot update local favorites")?;
        result.map_err(|error| anyhow!(error))
    }
}

/// The library a scan found, which never changes for the life of the client, with where each
/// track, album and artist sits in it by id.
pub struct LocalClient {
    scan_id: u64,
    scanned: Scanned,
    lookup: Lookup,
    store: Store,
    /// Committed per-playlist track migrations, serialized with playlist removals.
    migrations: Mutex<MigrationState>,
    /// Non-blocking snapshot of committed playlist migrations and the latest reconciled scan id,
    /// updated only after SQLite writes commit so UI-thread queries never wait on store I/O.
    published: Mutex<PublishedMigrations>,
    index: Index,
    pending_tracks: PendingSaves,
    pending_albums: PendingSaves,
    pending_artists: PendingSaves,
    /// How many playlist and favorite songs point to files this scan did not find, counted once
    /// the scan's moves are applied and told in the scan report.
    missing: AtomicUsize,
}

/// Non-blocking view of committed playlist migrations for UI-thread metadata reads.
#[derive(Default)]
struct PublishedMigrations {
    playlists: HashMap<String, HashMap<String, String>>,
    reconciled_scan: u64,
}

/// Per-playlist track migrations visible to one client, serialized with playlist removals.
#[derive(Default)]
struct MigrationState {
    /// `playlist_id -> source track_id -> current migrated track_id`.
    playlists: HashMap<String, HashMap<String, String>>,
    /// Direct track ids of this client that moved away in a later scan.
    moved_away: HashSet<String>,
    /// Direct track ids of this client whose old path later held a new file, so a subsequent
    /// move of that path never retargets this client's original track.
    reused: HashSet<String>,
    /// The scan id of the latest scan that reconciled this client's store.
    reconciled_scan: u64,
}

/// Positions in a scan's lists by id, built once so a lookup by id costs a hash rather than a
/// walk over the whole library. The first of two entries sharing an id wins, as a walk finds it.
#[derive(Default)]
struct Lookup {
    tracks: HashMap<TrackId, usize>,
    albums: HashMap<String, usize>,
    artists: HashMap<String, usize>,
    /// Each album's tracks in scan order.
    album_tracks: HashMap<Arc<str>, Vec<usize>>,
    /// The first place each old track id moved to.
    moved: HashMap<String, String>,
    /// The first place each old album id moved to.
    moved_albums: HashMap<String, String>,
}

impl Lookup {
    fn new(scanned: &Scanned) -> Self {
        let mut lookup = Self::default();
        for (at, track) in scanned.tracks.iter().enumerate() {
            if let Some(id) = &track.id {
                lookup.tracks.entry(id.clone()).or_insert(at);
            }
            if let Some(album) = &track.album_id {
                lookup
                    .album_tracks
                    .entry(album.text())
                    .or_default()
                    .push(at);
            }
        }
        for (at, album) in scanned.albums.iter().enumerate() {
            lookup.albums.entry(album.id.to_string()).or_insert(at);
        }
        for (at, artist) in scanned.artists.iter().enumerate() {
            lookup.artists.entry(artist.id.to_string()).or_insert(at);
        }
        for (moves, into) in [
            (&scanned.report.moved, &mut lookup.moved),
            (&scanned.report.moved_albums, &mut lookup.moved_albums),
        ] {
            for (from, to) in moves {
                into.entry(from.clone()).or_insert_with(|| to.clone());
            }
        }
        lookup
    }
}

impl LocalClient {
    pub fn new(scanned: Scanned, database: Database, index: Index) -> Self {
        let scan_id = NEXT_SCAN.fetch_add(1, Ordering::Relaxed);
        Self {
            scan_id,
            lookup: Lookup::new(&scanned),
            scanned,
            store: Store::new(database),
            migrations: Mutex::new(MigrationState {
                reconciled_scan: scan_id,
                ..Default::default()
            }),
            published: Mutex::new(PublishedMigrations {
                reconciled_scan: scan_id,
                ..Default::default()
            }),
            index,
            pending_tracks: PendingSaves::default(),
            pending_albums: PendingSaves::default(),
            pending_artists: PendingSaves::default(),
            missing: AtomicUsize::new(0),
        }
    }

    /// Serializes exact ID migrations with deletes from clients still serving older scans.
    /// Tracks only per-playlist rows that SQLite actually updated, so a playlist that kept a
    /// pre-existing target row on collision never retargets an older removal to it.
    pub(super) fn reconcile(&self, previous: &[Arc<Self>]) -> Result<()> {
        let mut own = self.migrations.lock().unwrap_or_else(|e| e.into_inner());
        let mut pending: Vec<_> = previous
            .iter()
            .map(|old| old.migrations.lock().unwrap_or_else(|e| e.into_inner()))
            .collect();
        let migrations = self
            .store
            .reconcile(&self.scanned.report, &self.scanned.tracks)?;
        for (old, guard) in previous.iter().zip(&mut pending) {
            let state = &mut **guard;
            for id in &state.moved_away {
                if self.track_by_id(id).is_some() {
                    state.reused.insert(id.clone());
                }
            }
            for (from, _) in &old.scanned.report.moved {
                if old.track_by_id(from).is_none() && self.track_by_id(from).is_some() {
                    state.reused.insert(from.clone());
                }
            }
        }
        for (old, guard) in previous.iter().zip(&mut pending) {
            let state = &mut **guard;
            for migration in &migrations {
                let source = match old.track_by_id(&migration.from).is_some() {
                    true => (!state.reused.contains(&migration.from))
                        .then_some((migration.from.as_str(), true)),
                    false => old
                        .alias_owner(&migration.from, state)
                        .filter(|owner| *owner != migration.to.as_str())
                        .map(|owner| (owner, false)),
                };
                apply_migration(state, migration, source);
            }
            state.reconciled_scan = self.scan_id;
            old.publish(state);
        }
        own.reconciled_scan = self.scan_id;
        // Carry forward still-live chained migrations from older clients in case an intermediate
        // scan reconciled SQLite before `Session` installed it.
        for state in &pending {
            for (playlist_id, entries) in &state.playlists {
                for (from, to) in entries {
                    if self.track_by_id(from).is_none() && self.track_by_id(to).is_some() {
                        own.playlists
                            .entry(playlist_id.clone())
                            .or_default()
                            .insert(from.clone(), to.clone());
                    }
                }
            }
        }
        for migration in &migrations {
            for playlist_id in &migration.playlists {
                own.playlists
                    .entry(playlist_id.clone())
                    .or_default()
                    .insert(migration.from.clone(), migration.to.clone());
            }
        }
        self.publish(&own);
        Ok(())
    }

    /// Publishes committed playlist migrations and the latest reconciled scan id after store I/O.
    fn publish(&self, state: &MigrationState) {
        let mut published = self.published.lock().unwrap_or_else(|e| e.into_inner());
        published.playlists.clone_from(&state.playlists);
        published.reconciled_scan = state.reconciled_scan;
    }

    /// Counts broken references only after applying the scan's exact moves, for the scan
    /// report. The rows stay listed as they were.
    pub(super) fn check_missing(&self, roots: &[PathBuf]) {
        match self.store.missing_tracks(&self.scanned.tracks, roots) {
            Ok(missing) => self.missing.store(missing, Ordering::Relaxed),
            Err(error) => log::warn!("local: cannot check missing music references: {error:#}"),
        }
    }

    /// The track the library holds under `id` itself, ignoring moves.
    fn track_by_id(&self, id: &str) -> Option<&Track> {
        let at = self.lookup.tracks.get(&TrackId::from(id))?;
        self.scanned.tracks.get(*at)
    }

    /// The album the library holds under `id` itself, ignoring moves.
    fn album_by_id(&self, id: &str) -> Option<&Album> {
        let at = self.lookup.albums.get(id)?;
        self.scanned.albums.get(*at)
    }

    fn artist_by_id(&self, id: &str) -> Option<&SavedArtist> {
        let at = self.lookup.artists.get(id)?;
        self.scanned.artists.get(*at)
    }

    /// Resolves direct IDs before historical aliases so a reused path remains a separate song.
    fn local_track(&self, id: &str) -> Option<&Track> {
        self.track_by_id(id)
            .or_else(|| self.track_by_id(self.lookup.moved.get(id)?))
    }

    /// Resolves an album through the active scan's scoped aliases, without overriding a live
    /// album.
    fn local_album(&self, id: &str) -> Option<&Album> {
        self.album_by_id(id)
            .or_else(|| self.album_by_id(self.lookup.moved_albums.get(id)?))
    }

    /// One album's tracks in scan order.
    fn tracks_of(&self, album_id: &str) -> impl Iterator<Item = &Track> {
        self.lookup
            .album_tracks
            .get(album_id)
            .into_iter()
            .flatten()
            .map(|&at| &self.scanned.tracks[at])
    }

    /// Resolves a known move only while the old path has no current indexed track.
    fn current_id(&self, id: &str) -> String {
        self.local_track(id)
            .and_then(|track| track.id.as_ref().map(TrackId::to_string))
            .unwrap_or_else(|| id.to_owned())
    }

    /// The id a playlist row for `id` is stored under. Once a later scan has migrated the store
    /// away from this client's path, or given that path to another file, a row written there
    /// would name another recording, so the write is refused unless the migration says where
    /// the song went in this playlist. The caller holds `state` across the write.
    fn stored_id(&self, playlist_id: &str, id: &str, state: &MigrationState) -> Result<String> {
        let id = self.current_id(id);
        if let Some(target) = state
            .playlists
            .get(playlist_id)
            .and_then(|playlist| playlist.get(&id))
        {
            return Ok(target.clone());
        }
        if state.moved_away.contains(&id) || state.reused.contains(&id) {
            return Err(anyhow!("cannot add a song a newer scan has moved"));
        }
        Ok(id)
    }

    /// Keeps old album links usable after an entire folder-based album moves.
    fn current_album_id(&self, id: &str) -> String {
        self.local_album(id)
            .map_or_else(|| id.to_owned(), |album| album.id.to_string())
    }

    /// Saves or unsaves the tracks `track_ids` in one write. Unsaving also clears the old ids a
    /// move left behind.
    fn write_tracks_saved(&self, track_ids: &[String], saved: bool) -> Result<()> {
        let ids: Vec<String> = track_ids
            .iter()
            .map(|id| self.current_id(id))
            .flat_map(|id| match saved {
                true => vec![id],
                false => self.aliases(&id, false),
            })
            .collect();
        self.store.set_starred(Starred::Tracks, &ids, saved)
    }

    /// Saves or unsaves the albums `album_ids` in one write. Unsaving also clears the old ids a
    /// moved folder left behind.
    fn write_albums_saved(&self, album_ids: &[String], saved: bool) -> Result<()> {
        let ids: Vec<String> = album_ids
            .iter()
            .map(|id| self.current_album_id(id))
            .flat_map(|id| match saved {
                true => vec![id],
                false => self.aliases(&id, true),
            })
            .collect();
        self.store.set_starred(Starred::Albums, &ids, saved)
    }

    /// Old IDs written by a scan's previous client belong to the same removal, unless reused.
    fn aliases(&self, id: &str, album: bool) -> Vec<String> {
        let moves = match album {
            true => &self.scanned.report.moved_albums,
            false => &self.scanned.report.moved,
        };
        let mut ids = vec![id.to_owned()];
        ids.extend(
            moves
                .iter()
                .filter(|(from, to)| {
                    to == id
                        && match album {
                            true => self.album_by_id(from).is_none(),
                            false => self.track_by_id(from).is_none(),
                        }
                })
                .map(|(from, _)| from.clone()),
        );
        ids
    }

    /// The indexed track id in this client that `from` is an eligible alias of, when `from` is not
    /// directly indexed here and has not been reused by a newer file.
    fn alias_owner(&self, from: &str, state: &MigrationState) -> Option<&str> {
        if self.track_by_id(from).is_some()
            || state.reused.contains(from)
            || state.moved_away.contains(from)
        {
            return None;
        }
        let owner = self.lookup.moved.get(from)?;
        (owner != from && self.track_by_id(owner).is_some()).then_some(owner.as_str())
    }

    /// Unindexed, non-reused aliases of `owner` from this scan's move report.
    fn eligible_aliases(&self, owner: &str, state: &MigrationState) -> Vec<String> {
        if self.track_by_id(owner).is_none() {
            return Vec::new();
        }
        self.scanned
            .report
            .moved
            .iter()
            .filter(|(from, to)| {
                to == owner
                    && from != owner
                    && self.track_by_id(from).is_none()
                    && !state.reused.contains(from)
                    && !state.moved_away.contains(from)
            })
            .map(|(from, _)| from.clone())
            .collect()
    }

    /// Whether any non-reused, unindexed alias of `owner` from this scan's move report still sits
    /// in `stored`.
    fn has_stored_alias(
        &self,
        owner: &str,
        state: &MigrationState,
        stored: &HashSet<String>,
    ) -> bool {
        self.scanned.report.moved.iter().any(|(from, to)| {
            to == owner
                && from != owner
                && self.track_by_id(from).is_none()
                && !state.reused.contains(from)
                && !state.moved_away.contains(from)
                && stored.contains(from)
        })
    }

    /// The library tracks `ids` name, each once and in order, without copying them.
    fn resolved(&self, ids: &[String]) -> Vec<&Track> {
        let mut seen = HashSet::new();
        ids.iter()
            .filter_map(|id| self.local_track(id))
            .filter(|track| seen.insert(track.id.as_ref()))
            .collect()
    }

    fn listed(&self, ids: &[String]) -> Vec<Track> {
        self.resolved(ids).into_iter().cloned().collect()
    }

    /// The index of each of `ids` the library holds, which are the ones `listed` keeps.
    fn held(&self, ids: &[String]) -> Vec<usize> {
        ids.iter()
            .enumerate()
            .filter(|(_, id)| self.track_by_id(id).is_some())
            .map(|(index, _)| index)
            .collect()
    }

    fn assemble(&self, id: &str) -> Result<PlaylistDetail> {
        let stored = self.store.one(id)?;
        let tracks = self.listed(&self.store.tracks(id)?);
        Ok(PlaylistDetail {
            playlist: playlist_from(stored, &tracks),
            tracks,
            continuation: None,
        })
    }

    fn album_track_paths(&self, track_id: &str) -> Vec<PathBuf> {
        let Some(album_id) = self
            .track_by_id(track_id)
            .and_then(|track| track.album_id.as_ref().map(ItemId::as_str))
        else {
            return Vec::new();
        };

        self.tracks_of(album_id)
            .filter_map(|track| track.id.as_ref()?.local())
            .map(Path::to_path_buf)
            .collect()
    }

    /// The library tracks `paths` name, each once and in order, and how many paths named a file
    /// the library does not hold. A path is matched as written first, then by where it really
    /// leads, so a `..` or a folder reached through a link still finds its file.
    fn find_files(&self, paths: &[PathBuf]) -> (Vec<String>, usize) {
        let known: HashSet<&Path> = self
            .scanned
            .tracks
            .iter()
            .filter_map(|track| track.id.as_ref()?.local())
            .collect();
        // Resolving every library path costs a disk lookup each, so it waits for an entry that
        // the cheaper matches miss.
        let mut resolved: Option<HashMap<PathBuf, &Path>> = None;
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut skipped = 0;
        for path in paths {
            let id = known.get(path.as_path()).copied().or_else(|| {
                let real = std::fs::canonicalize(path).ok()?;
                known.get(real.as_path()).copied().or_else(|| {
                    resolved
                        .get_or_insert_with(|| resolve(&known))
                        .get(&real)
                        .copied()
                })
            });
            match id {
                Some(file) if seen.insert(file) => {
                    found.push(TrackId::Local(file.to_path_buf()).to_string())
                }
                Some(_) => {}
                None => skipped += 1,
            }
        }
        (found, skipped)
    }

    /// One album's tracks in playing order. The scan keeps every track in the order the
    /// folders were walked, which is not the order an album is meant to be heard in.
    fn album_songs(&self, album_id: &str) -> Vec<Track> {
        let mut tracks: Vec<Track> = self.tracks_of(album_id).cloned().collect();
        tracks.sort_by(|a, b| {
            (a.disc_number, a.track_number)
                .cmp(&(b.disc_number, b.track_number))
                .then_with(|| a.name.cmp(&b.name))
        });
        tracks
    }
}

/// A stored playlist as the app shows it. Its cover is the picture the listener gave it, or
/// else the cover of its first song that has one.
fn playlist_from(stored: Stored, tracks: &[impl Borrow<Track>]) -> Playlist {
    let fallback = tracks
        .iter()
        .find_map(|track| track.borrow().cover.as_deref().map(str::to_owned));
    let (cover, cover_origin) = match stored.cover {
        Some(path) => (
            Some(format!("file://{}", path.display())),
            CoverOrigin::Own { fallback },
        ),
        None => (fallback, CoverOrigin::Provider),
    };
    Playlist {
        revision: None,
        id: ItemId::local(stored.id),
        name: stored.name,
        description: None,
        owner: String::new(),
        owner_id: String::new(),
        owned: true,
        collaborative: false,
        blend: false,
        public: false,
        cover,
        cover_origin,
        track_count: tracks.len() as u32,
        modified_at: Some(stored.modified_at / 1_000),
        read_only: false,
        left_out: 0,
        incomplete: false,
    }
}

#[async_trait]
impl MusicApi for LocalClient {
    fn scan_report(&self) -> ScanReport {
        let mut report = self.scanned.report.clone();
        report.missing = self.missing.load(Ordering::Relaxed);
        report
    }

    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        match kind {
            MediaKind::Track => {
                let path = wire::path_from_track_id(id)?;
                Some(format!("file://{}", path.display()))
            }
            MediaKind::Album => {
                let track = self.tracks_of(id).next()?;
                let dir = track.id.as_ref()?.local()?.parent()?;
                Some(format!("file://{}", dir.display()))
            }
            MediaKind::Artist | MediaKind::Playlist => None,
        }
    }

    async fn profile(&self) -> Result<UserProfile> {
        Ok(UserProfile {
            id: "local".to_owned(),
            display_name: "Local Files".to_owned(),
            avatar: None,
        })
    }

    /// The artist's songs and their own albums, newest album first.
    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        let scanned = &self.scanned;
        let artist = self
            .artist_by_id(artist_id)
            .cloned()
            .ok_or_else(|| anyhow!("cannot find local artist {artist_id}"))?;
        let mut albums: Vec<Album> = scanned
            .albums
            .iter()
            .filter(|album| {
                album
                    .artist_refs
                    .iter()
                    .any(|artist_ref| artist_ref.id.as_ref().map(ItemId::as_str) == Some(artist_id))
            })
            .cloned()
            .collect();
        albums.sort_by_key(|album| std::cmp::Reverse(album.release_date));
        Ok(Artist {
            upcoming_release: None,
            name: artist.name,
            cover_large: artist.cover,
            banner: scanned.banners.get(artist_id).cloned(),
            biography: None,
            biography_credit: None,
            monthly_listeners: None,
            followers: None,
            top_tracks: scanned
                .tracks
                .iter()
                .filter(|track| {
                    track.artist_refs.iter().any(|artist_ref| {
                        artist_ref.id.as_ref().map(ItemId::as_str) == Some(artist_id)
                    })
                })
                .cloned()
                .collect(),
            albums,
        })
    }

    /// The albums the artist only appears on: a track of theirs sits on it, but the album is
    /// credited to someone else. Newest first.
    async fn artist_catalogue(&self, artist_id: &str, _known: &[Track]) -> Result<ArtistCatalogue> {
        let scanned = &self.scanned;
        let credits = |refs: &[music::ArtistRef]| {
            refs.iter()
                .any(|artist_ref| artist_ref.id.as_ref().map(ItemId::as_str) == Some(artist_id))
        };
        let guested: HashSet<&str> = scanned
            .tracks
            .iter()
            .filter(|track| credits(&track.artist_refs))
            .filter_map(|track| track.album_id.as_ref().map(ItemId::as_str))
            .collect();
        let mut appears_on: Vec<Album> = scanned
            .albums
            .iter()
            .filter(|album| guested.contains(album.id.as_str()) && !credits(&album.artist_refs))
            .cloned()
            .collect();
        appears_on.sort_by_key(|album| std::cmp::Reverse(album.release_date));
        Ok(ArtistCatalogue {
            appears_on,
            ..ArtistCatalogue::default()
        })
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        let artist = self
            .artist_by_id(artist_id)
            .cloned()
            .ok_or_else(|| anyhow!("cannot find local artist {artist_id}"))?;
        Ok(ArtistProfile {
            name: artist.name,
            cover_large: artist.cover,
            biography: None,
        })
    }

    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        Ok(ids
            .into_iter()
            .filter_map(|id| {
                let portrait = self.scanned.portraits.get(&id)?;
                Some((id.clone(), portrait.clone()))
            })
            .collect())
    }

    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        let starred = self.store.starred(Starred::Tracks)?;
        let mut seen = HashSet::new();
        Ok(starred
            .into_iter()
            .filter_map(|(id, added_at)| {
                let mut track = self.local_track(&id)?.clone();
                if !seen.insert(track.id.clone()) {
                    return None;
                }
                track.added_at = Some(added_at);
                Some(track)
            })
            .collect())
    }

    async fn all_tracks(&self) -> Result<Vec<Track>> {
        Ok(self.scanned.tracks.clone())
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        self.pending_tracks
            .settle(&self.current_id(track_id), saved, |ids, saved| {
                self.write_tracks_saved(ids, saved)
            })
            .await
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        let track_id = self.current_id(track_id);
        self.track_by_id(&track_id)
            .cloned()
            .ok_or_else(|| anyhow!("cannot find local track {track_id}"))
    }

    /// Everyone the file's tags credit, read from the file on a blocking thread, since a share
    /// can take a while to answer.
    async fn credits(&self, track_id: &str) -> Result<Vec<music::Credit>> {
        let track_id = self.current_id(track_id);
        let path = crate::wire::path_from_track_id(&track_id)
            .with_context(|| format!("{track_id} is no local file"))?
            .to_path_buf();
        Ok(tokio::task::spawn_blocking(move || crate::wire::credits(&path)).await?)
    }

    /// Every playlist with its count and cover, from one read of all their tracks.
    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let listed = self.store.list()?;
        let mut tracks = self.store.every_track().unwrap_or_else(|error| {
            log::warn!("local: cannot read the songs of the playlists: {error:#}");
            HashMap::new()
        });
        Ok(listed
            .into_iter()
            .map(|stored| {
                let ids = tracks.remove(&stored.id).unwrap_or_default();
                playlist_from(stored, &self.resolved(&ids))
            })
            .collect())
    }

    async fn create_playlist(&self, name: &str) -> Result<String> {
        self.store.create(name)
    }

    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        self.store.rename(playlist_id, name)
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        let cover = self.store.set_cover(playlist_id, None)?;
        self.store.delete(playlist_id)?;
        {
            let mut state = self.migrations.lock().unwrap_or_else(|e| e.into_inner());
            if state.playlists.remove(playlist_id).is_some() {
                self.publish(&state);
            }
        }
        discard(cover);
        Ok(())
    }

    async fn remove_playlist_from_library(&self, _playlist_id: &str) -> Result<()> {
        Err(anyhow!(NOT_SUPPORTED))
    }

    async fn add_playlist_to_library(&self, _playlist_id: &str) -> Result<()> {
        Err(anyhow!(NOT_SUPPORTED))
    }

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        let state = self.migrations.lock().unwrap_or_else(|e| e.into_inner());
        self.store
            .add(playlist_id, &self.stored_id(playlist_id, track_id, &state)?)
    }

    fn playlist_repeats(&self) -> bool {
        false
    }

    async fn add_tracks_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> Result<()> {
        // Held across the write, so a rescan's migration lands either before or after it.
        let state = self.migrations.lock().unwrap_or_else(|e| e.into_inner());
        let ids = track_ids
            .iter()
            .map(|id| self.stored_id(playlist_id, id, &state))
            .collect::<Result<Vec<_>>>()?;
        self.store.extend(playlist_id, &ids).map(|_| ())
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.remove_tracks_from_playlist(playlist_id, &[track_id.to_owned()])
            .await
    }

    async fn remove_tracks_from_playlist(
        &self,
        playlist_id: &str,
        track_ids: &[String],
    ) -> Result<()> {
        let mut state = self.migrations.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for id in track_ids {
            let direct = self.track_by_id(id).is_some();
            // A later scan may now have a different file at a reused path, so skip reused raw IDs
            // and aliases while still keeping a destination SQLite confirmed this row migrated to.
            let mut push = |candidate: String, allow_reused: bool| {
                if (allow_reused || !state.reused.contains(&candidate))
                    && seen.insert(candidate.clone())
                {
                    ids.push(candidate);
                }
            };
            match direct {
                true => {
                    for alias in self.aliases(id, false) {
                        push(alias, false);
                    }
                }
                false => push(id.clone(), false),
            }
            if let Some(target) = state
                .playlists
                .get(playlist_id)
                .and_then(|playlist| playlist.get(id))
                .cloned()
            {
                match !direct && self.track_by_id(&target).is_some() {
                    true => {
                        for alias in self.aliases(&target, false) {
                            let confirmed = alias == target;
                            push(alias, confirmed);
                        }
                    }
                    false => push(target, true),
                }
            }
        }
        if !ids.is_empty() {
            self.store.remove(playlist_id, &ids)?;
        }
        let empty = state
            .playlists
            .get_mut(playlist_id)
            .is_some_and(|playlist| {
                playlist.retain(|source, target| !seen.contains(source) && !seen.contains(target));
                playlist.is_empty()
            });
        if empty {
            state.playlists.remove(playlist_id);
        }
        self.publish(&state);
        Ok(())
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        let starred = self.store.starred(Starred::Albums)?;
        let mut seen = HashSet::new();
        Ok(starred
            .into_iter()
            .filter_map(|(id, added_at)| {
                let mut album = self.local_album(&id)?.clone();
                if !seen.insert(album.id.clone()) {
                    return None;
                }
                album.added_at = Some(added_at);
                Some(album)
            })
            .collect())
    }

    async fn all_albums(&self) -> Result<Vec<Album>> {
        Ok(self.scanned.albums.clone())
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        self.pending_albums
            .settle(&self.current_album_id(album_id), saved, |ids, saved| {
                self.write_albums_saved(ids, saved)
            })
            .await
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        let starred = self.store.starred(Starred::Artists)?;
        Ok(starred
            .into_iter()
            .filter_map(|(id, added_at)| {
                let mut artist = self.artist_by_id(&id).cloned()?;
                artist.added_at = Some(added_at);
                Some(artist)
            })
            .collect())
    }

    async fn all_artists(&self) -> Result<Vec<SavedArtist>> {
        Ok(self.scanned.artists.clone())
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        self.pending_artists
            .settle(artist_id, saved, |ids, saved| {
                self.store.set_starred(Starred::Artists, ids, saved)
            })
            .await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        let album_id = self.current_album_id(album_id);
        let album = self
            .album_by_id(&album_id)
            .cloned()
            .ok_or_else(|| anyhow!("cannot find local album {album_id}"))?;
        Ok(AlbumDetail {
            album,
            tracks: self.album_songs(&album_id),
            release_at: None,
        })
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        Ok(self.album_songs(&self.current_album_id(album_id)))
    }

    /// Every other album by any of the page's artists, one artist after another in the
    /// order the album credits them, and each artist's albums newest first. Nothing here knows
    /// one artist from another beyond the tags, so similarity stays out.
    async fn album_catalogue(
        &self,
        album_id: &str,
        _artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        let album_id = self.current_album_id(album_id);
        let scanned = &self.scanned;
        let Some(page) = self.album_by_id(&album_id) else {
            return Ok(AlbumCatalogue::default());
        };
        let mut seen = HashSet::from([album_id.as_str()]);
        let mut also_like = Vec::new();
        for artist in page
            .artist_refs
            .iter()
            .filter_map(|artist| artist.id.as_ref().map(ItemId::as_str))
        {
            let from = also_like.len();
            for album in &scanned.albums {
                let theirs = album
                    .artist_refs
                    .iter()
                    .any(|credit| credit.id.as_ref().map(ItemId::as_str) == Some(artist));
                if theirs && seen.insert(album.id.as_str()) {
                    also_like.push(album.clone());
                }
            }
            also_like[from..].sort_by_key(|album| std::cmp::Reverse(album.release_date));
        }
        Ok(AlbumCatalogue {
            also_like,
            similar: Vec::new(),
        })
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        self.assemble(playlist_id)
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        Ok(self.listed(&self.store.tracks(playlist_id)?))
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        let tracks = self.listed(&self.store.tracks(playlist_id)?);
        Ok(distinct_covers(&tracks, wanted.max(COVERS)))
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        let query = query.to_lowercase();
        let mut folded = String::new();
        Ok(self
            .scanned
            .tracks
            .iter()
            .filter(|track| {
                [&*track.name, &*track.artists, &*track.album]
                    .into_iter()
                    .any(|text| holds(text, &query, &mut folded))
            })
            .cloned()
            .collect())
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        let query = query.to_lowercase();
        let mut folded = String::new();
        Ok(self
            .scanned
            .albums
            .iter()
            .filter(|album| {
                [&album.name, &album.artists]
                    .into_iter()
                    .any(|text| holds(text, &query, &mut folded))
            })
            .cloned()
            .collect())
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        let query = query.to_lowercase();
        Ok(self
            .playlists()
            .await?
            .into_iter()
            .filter(|playlist| playlist.name.to_lowercase().contains(&query))
            .collect())
    }

    async fn genres(&self) -> Result<Vec<Genre>> {
        let scanned = &self.scanned;
        let mut genres = HashMap::new();
        for track in &scanned.tracks {
            for tag in &track.meta.tags {
                let genre = genres.entry(tag.to_lowercase()).or_insert_with(|| Genre {
                    id: ItemId::local(format!("{LOCAL_GENRE_PREFIX}{}", tag.to_lowercase())),
                    name: tag.clone(),
                    cover: None,
                });
                if genre.cover.is_none() {
                    genre.cover = track.cover.as_deref().map(str::to_owned);
                }
            }
        }
        let mut genres: Vec<Genre> = genres.into_values().collect();
        genres.sort_by_cached_key(|genre| genre.name.to_lowercase());
        Ok(genres)
    }

    async fn genre(&self, genre_id: &str) -> Result<GenreDetail> {
        let tag = genre_id
            .strip_prefix(LOCAL_GENRE_PREFIX)
            .ok_or_else(|| anyhow!("{genre_id} is not a local genre id"))?;
        let scanned = &self.scanned;
        let tracks: Vec<&Track> = scanned
            .tracks
            .iter()
            .filter(|track| {
                track
                    .meta
                    .tags
                    .iter()
                    .any(|name| name.to_lowercase() == tag)
            })
            .collect();
        let name = tracks
            .iter()
            .flat_map(|track| &track.meta.tags)
            .find(|name| name.to_lowercase() == tag)
            .cloned()
            .unwrap_or_else(|| tag.to_owned());
        let albums: HashSet<&str> = tracks
            .iter()
            .filter_map(|track| track.album_id.as_ref().map(ItemId::as_str))
            .collect();
        let mut sections = Vec::new();
        let items: Vec<GenreItem> = scanned
            .albums
            .iter()
            .filter(|album| albums.contains(album.id.as_str()))
            .cloned()
            .map(GenreItem::Album)
            .collect();
        if !items.is_empty() {
            sections.push(GenreSection {
                title: "nav-albums".to_owned(),
                items,
                more: None,
            });
        }
        if !tracks.is_empty() {
            sections.push(GenreSection {
                title: "search-songs".to_owned(),
                items: tracks.into_iter().cloned().map(GenreItem::Track).collect(),
                more: None,
            });
        }
        Ok(GenreDetail {
            name,
            featured: Vec::new(),
            sections,
        })
    }

    /// Each shelf is sampled from the library by reference, so only the rows it shows are
    /// copied, however large the library is.
    async fn home(&self) -> Result<HomeFeed> {
        let albums = &self.scanned.albums;
        if self.scanned.tracks.is_empty() && albums.is_empty() {
            return Ok(HomeFeed::default());
        }

        let is_playable = |track: &Track| track.playable && track.id.is_some();
        let playable: Vec<&Track> = self
            .scanned
            .tracks
            .iter()
            .filter(|track| is_playable(track))
            .collect();

        const PICKS_TARGET: usize = 30;
        let total = PICKS_TARGET.min(playable.len());
        let familiar_target = total / 2;

        let starred_ids = self.store.starred(Starred::Tracks).unwrap_or_default();
        let most_played_ids = self.store.most_played(PICKS_TARGET).unwrap_or_default();

        let mut familiar_candidates = Vec::new();
        let mut seen_ids = HashSet::new();

        for (id, _) in &starred_ids {
            if seen_ids.insert(id.clone()) {
                familiar_candidates.push(id.clone());
            }
        }
        for id in &most_played_ids {
            if seen_ids.insert(id.clone()) {
                familiar_candidates.push(id.clone());
            }
        }

        let mut familiar_tracks: Vec<Track> = familiar_candidates
            .into_iter()
            .filter_map(|id| self.track_by_id(&id).filter(|track| is_playable(track)))
            .cloned()
            .collect();

        if familiar_tracks.len() > familiar_target {
            fastrand::shuffle(&mut familiar_tracks);
            familiar_tracks.truncate(familiar_target);
        }

        let familiar_set: HashSet<&TrackId> = familiar_tracks
            .iter()
            .filter_map(|t| t.id.as_ref())
            .collect();

        let random_count = total.saturating_sub(familiar_tracks.len());
        let random_tracks = fastrand::choose_multiple(
            playable
                .iter()
                .filter(|t| t.id.as_ref().is_none_or(|id| !familiar_set.contains(id))),
            random_count,
        );

        let mut quick_tracks = familiar_tracks;
        quick_tracks.extend(random_tracks.into_iter().map(|track| (*track).clone()));
        fastrand::shuffle(&mut quick_tracks);

        let mut sections = Vec::new();

        let mut newest: Vec<(music::ReleaseDate, &Album)> = albums
            .iter()
            .filter_map(|album| Some((album.release_date?, album)))
            .collect();
        newest.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
        if !newest.is_empty() {
            sections.push(GenreSection {
                title: "home-newest-releases".to_owned(),
                items: newest
                    .into_iter()
                    .take(15)
                    .map(|(_, album)| GenreItem::Album(album.clone()))
                    .collect(),
                more: None,
            });
        }

        let mut recent_albums: Vec<&Album> = albums.iter().collect();
        recent_albums.sort_by_key(|album| std::cmp::Reverse(album.added_at.unwrap_or(i64::MIN)));
        let recent_items: Vec<GenreItem> = recent_albums
            .into_iter()
            .take(15)
            .cloned()
            .map(GenreItem::Album)
            .collect();
        if !recent_items.is_empty() {
            sections.push(GenreSection {
                title: "home-recently-added".to_owned(),
                items: recent_items,
                more: None,
            });
        }

        let playlists = self.playlists().await.unwrap_or_default();
        if !playlists.is_empty() {
            sections.push(GenreSection {
                title: "nav-playlists".to_owned(),
                items: playlists
                    .into_iter()
                    .take(15)
                    .map(GenreItem::Playlist)
                    .collect(),
                more: None,
            });
        }

        let starred_albums = self.saved_albums().await.unwrap_or_default();
        if !starred_albums.is_empty() {
            sections.push(GenreSection {
                title: "home-favorite-albums".to_owned(),
                items: starred_albums
                    .into_iter()
                    .take(15)
                    .map(GenreItem::Album)
                    .collect(),
                more: None,
            });
        }

        let mut artists = fastrand::choose_multiple(&self.scanned.artists, 15);
        if !artists.is_empty() {
            fastrand::shuffle(&mut artists);
            sections.push(GenreSection {
                title: "home-artists".to_owned(),
                items: artists
                    .into_iter()
                    .cloned()
                    .map(GenreItem::Artist)
                    .collect(),
                more: None,
            });
        }

        if albums.len() > 15 {
            let mut explore_albums = fastrand::choose_multiple(albums, 15);
            fastrand::shuffle(&mut explore_albums);
            sections.push(GenreSection {
                title: "home-collection-albums".to_owned(),
                items: explore_albums
                    .into_iter()
                    .cloned()
                    .map(GenreItem::Album)
                    .collect(),
                more: None,
            });
        }

        let listen_again = quick_tracks
            .iter()
            .take(10)
            .cloned()
            .map(GenreItem::Track)
            .collect();

        Ok(HomeFeed {
            listen_again,
            quick_picks: Some(quick_tracks),
            sections,
        })
    }
}

#[cfg(test)]
impl LocalClient {
    fn durable_playlist_track(&self, playlist_id: &str, track: &TrackId) -> Option<TrackId> {
        self.durable_playlist_tracks(playlist_id, &mut std::iter::once(track))
            .unwrap()
            .tracks
            .remove(track)
    }
}

/// A file a rescan moved is still the song its old id names, while no file sits at that path.
impl music::features::SongIdentity for LocalClient {
    fn recording(&self, song: &TrackId) -> TrackId {
        match song.is_local() {
            true => TrackId::from(self.current_id(&song.to_string())),
            false => song.clone(),
        }
    }
}

#[async_trait]
impl music::features::PlaylistInsert for LocalClient {
    async fn insert_track(&self, playlist_id: &str, track: &TrackId) -> Result<bool> {
        let id = self.current_id(&track.to_string());
        let state = self.migrations.lock().unwrap_or_else(|e| e.into_inner());
        let mut aliases = self.eligible_aliases(&id, &state);
        if let Some(target) = state
            .playlists
            .get(playlist_id)
            .and_then(|playlist| playlist.get(&id))
        {
            if !state.reused.contains(&id) && &id != target {
                aliases.push(id);
            }
            return self.store.insert_if_absent(playlist_id, target, &aliases);
        }
        if state.moved_away.contains(&id) || state.reused.contains(&id) {
            return Err(anyhow!("cannot add a song a newer scan has moved"));
        }
        self.store.insert_if_absent(playlist_id, &id, &aliases)
    }
}

impl PlaylistMigrations for LocalClient {
    fn scan_id(&self) -> u64 {
        self.scan_id
    }

    fn reconciled_scan_id(&self) -> u64 {
        self.published
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reconciled_scan
    }

    fn migrated_playlist_track(&self, playlist_id: &str, track: &TrackId) -> Option<TrackId> {
        let id = track.to_string();
        let published = self.published.lock().unwrap_or_else(|e| e.into_inner());
        let target = published.playlists.get(playlist_id)?.get(&id)?;
        // A confirmed round trip supersedes the intermediate path still shown by a hold.
        Some(TrackId::from(target.as_str()))
    }

    fn durable_playlist_tracks(
        &self,
        playlist_id: &str,
        tracks: &mut dyn Iterator<Item = &TrackId>,
    ) -> Result<DurablePlaylistTracks> {
        let state = self.migrations.lock().unwrap_or_else(|e| e.into_inner());
        let stored: HashSet<String> = self.store.tracks(playlist_id)?.into_iter().collect();
        if stored.is_empty() {
            return Ok(DurablePlaylistTracks {
                scan: state.reconciled_scan,
                tracks: HashMap::new(),
            });
        }
        let rows = tracks
            .filter_map(|track| {
                let id = track.to_string();
                let (candidate, migrated) = if let Some(target) = state
                    .playlists
                    .get(playlist_id)
                    .and_then(|playlist| playlist.get(&id))
                {
                    (target.as_str(), true)
                } else if state.moved_away.contains(&id) || state.reused.contains(&id) {
                    return None;
                } else {
                    (id.as_str(), false)
                };
                let alias_owner = if !migrated {
                    self.track_by_id(candidate).is_some().then_some(candidate)
                } else if self.track_by_id(&id).is_none() && self.track_by_id(candidate).is_some() {
                    Some(candidate)
                } else {
                    None
                };
                let survives = stored.contains(candidate)
                    || alias_owner
                        .is_some_and(|owner| self.has_stored_alias(owner, &state, &stored));
                survives.then(|| (track.clone(), TrackId::from(candidate)))
            })
            .collect();
        Ok(DurablePlaylistTracks {
            scan: state.reconciled_scan,
            tracks: rows,
        })
    }

    fn indexes_track(&self, track: &TrackId) -> bool {
        self.lookup.tracks.contains_key(track)
    }
}

#[async_trait]
impl PlaylistCovers for LocalClient {
    /// Keeps the cover as a JPEG in Musicat's data folder, named afresh on every change so an
    /// image cache keyed by the path never shows the old one.
    async fn edit_playlist_appearance(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        image: Option<&[u8]>,
    ) -> Result<Option<String>> {
        self.store.one(playlist_id)?;
        let written = match image {
            Some(image) => {
                let jpeg = cover::square_jpeg(image, COVER_LIMITS)?;
                let path = cover_path(playlist_id);
                let folder = path.parent().context("cannot place a playlist cover")?;
                std::fs::create_dir_all(folder).context("cannot create the covers folder")?;
                std::fs::write(&path, jpeg).context("cannot write the playlist cover")?;
                Some(path)
            }
            None => None,
        };
        match self.store.set_cover(playlist_id, written.as_deref()) {
            Ok(previous) => discard(previous),
            Err(error) => {
                discard(written);
                return Err(error);
            }
        }
        if let Some(name) = name {
            self.rename_playlist(playlist_id, name).await?;
        }
        Ok(music::features::current_cover(self, playlist_id).await)
    }
}

#[async_trait]
impl PlaylistOrder for LocalClient {
    /// Counts the moves in the tracks the library still holds, so a stored track whose file has
    /// gone keeps its place among the others.
    async fn reorder_playlist(
        &self,
        playlist_id: &str,
        seen: &[String],
        wanted: &[String],
    ) -> Result<()> {
        let mut stored = self.store.tracks(playlist_id)?;
        let held = self.held(&stored);
        let listed: Vec<Option<&str>> = held
            .iter()
            .map(|&index| Some(stored[index].as_str()))
            .collect();
        order::confirm(&listed, seen)?;
        let steps = order::moves(seen, wanted)?;
        for placement in order::placements(stored.len(), &held, &steps)? {
            order::move_item(&mut stored, placement.from, placement.to());
        }
        self.store.reorder(playlist_id, &stored)
    }
}

#[async_trait]
impl TagEditing for LocalClient {
    async fn track_tags(&self, track_id: &str) -> Result<TrackTags> {
        let track_id = self.current_id(track_id);
        let path = wire::path_from_track_id(&track_id)
            .ok_or_else(|| anyhow!("{track_id} is not a local track id"))?;
        // an editor opened while a save of this album runs reads what that save wrote
        let _saving = tags::saving().await;
        tags::read(path)
    }

    async fn set_track_tags(
        &self,
        track_id: &str,
        updated: TrackTags,
        keep_dates: bool,
    ) -> Result<()> {
        let track_id = self.current_id(track_id);
        let path = wire::path_from_track_id(&track_id)
            .ok_or_else(|| anyhow!("{track_id} is not a local track id"))?
            .to_path_buf();
        // A link to this file reads the same tags, so it sits in the same album and is found
        // there whatever the edit changed.
        let album_tracks = self.album_track_paths(&track_id);
        let index = self.index.clone();
        // A save waits for the one before it here, holding no thread, and only then takes a
        // blocking thread to copy whole files, so a queue of saves and deletes leaves the
        // shared pool to disk and network work.
        let saving = tags::saving().await;
        tokio::task::spawn_blocking(move || {
            let _saving = saving;
            save_tags(&path, album_tracks, &updated, keep_dates, &index)
        })
        .await?
    }
}

#[async_trait]
impl FileDeletion for LocalClient {
    async fn delete_track_file(&self, track_id: &str) -> Result<()> {
        let track_id = self.current_id(track_id);
        let path = wire::path_from_track_id(&track_id)
            .ok_or_else(|| anyhow!("{track_id} is not a local track id"))?
            .to_path_buf();

        let aliases = self.aliases(&track_id, false);
        let store = self.store.clone();
        // a tag save under way would move its copy back over the deleted file, so the delete
        // waits for it first, holding no thread while it does. The references go in the same
        // job, so they leave with the file even if the caller stops waiting once it started.
        let saving = tags::saving().await;
        tokio::task::spawn_blocking(move || {
            let _saving = saving;
            // a file that cannot be found may sit on an unplugged drive, so its references stay
            crate::watch::own_write(&path);
            std::fs::remove_file(&path)
                .with_context(|| format!("cannot delete {}", path.display()))?;
            store.forget_track(&aliases)
        })
        .await?
    }
}

#[async_trait]
impl PlaylistFiles for LocalClient {
    /// Reads a playlist file, or gathers a whole folder of music. Either way only tracks the
    /// library already holds go in, so a file the scan never took is counted rather than stored.
    async fn import_playlist(&self, path: &Path) -> Result<ImportedPlaylist> {
        let folder = path.is_dir();
        let (found, skipped) = match folder {
            true => self.find_files(&audio_files(path)),
            false => {
                let bytes = std::fs::read(path)
                    .with_context(|| format!("cannot read {}", path.display()))?;
                let beside = path.parent().unwrap_or_else(|| Path::new(""));
                self.find_files(&m3u::read(&bytes, beside))
            }
        };
        // A folder is named by itself, while a playlist file drops its extension.
        let named = match folder {
            true => path.file_name(),
            false => path.file_stem(),
        };
        let name = named
            .map(|name| name.to_string_lossy().trim().to_owned())
            .unwrap_or_default();
        if found.is_empty() {
            return Ok(ImportedPlaylist {
                playlist: None,
                name,
                skipped,
            });
        }
        let id = self.store.create(&name)?;
        self.store.extend(&id, &found)?;
        Ok(ImportedPlaylist {
            playlist: Some(self.assemble(&id)?.playlist),
            name,
            skipped,
        })
    }

    async fn export_playlist(&self, playlist_id: &str, path: &Path) -> Result<()> {
        let tracks = self.listed(&self.store.tracks(playlist_id)?);
        let folder = path.parent().unwrap_or_else(|| Path::new(""));
        std::fs::write(path, m3u::write(&tracks, folder))
            .with_context(|| format!("cannot write {}", path.display()))
    }
}

/// Advances or drops one older client's tracked playlist migrations after a scan commits
/// `migration`. A tracked target equal to `migration.from` moves to `migration.to` only in
/// playlists where SQLite actually updated that row; in playlists where the row collided with a
/// pre-existing target or was already gone, the tracked migration is dropped. `source` is the
/// client-owned track id (either directly indexed or the owner of an eligible alias) paired with
/// whether `migration.from` was directly indexed by that client.
fn apply_migration(
    state: &mut MigrationState,
    migration: &TrackMigration,
    source: Option<(&str, bool)>,
) {
    for (playlist_id, entries) in state.playlists.iter_mut() {
        let migrated_here = migration.playlists.contains(playlist_id);
        entries.retain(|_, target| {
            match (target.as_str() == migration.from.as_str(), migrated_here) {
                (true, true) => {
                    target.clone_from(&migration.to);
                    true
                }
                (true, false) => false,
                (false, _) => true,
            }
        });
    }
    state.playlists.retain(|_, entries| !entries.is_empty());

    if let Some((source, direct)) = source {
        if direct {
            state.moved_away.insert(source.to_owned());
        }
        for playlist_id in &migration.playlists {
            state
                .playlists
                .entry(playlist_id.clone())
                .or_default()
                .entry(source.to_owned())
                .or_insert_with(|| migration.to.clone());
        }
    }
}

/// Every music file under `folder`, those in folders inside it included, in path order. That
/// order plays a folder of albums the way its files are laid out, and it uses the scan's own
/// notion of a music file, so a file turned up here that the library does not hold is one the
/// scan left out rather than one this walk invented.
fn audio_files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    gather(folder, &mut found);
    found
}

/// Adds the music files of `folder`, and of every folder inside it, to `found`. A folder that
/// cannot be read contributes nothing and is logged: a playlist of what was reachable is worth
/// more than no playlist at all.
fn gather(folder: &Path, found: &mut Vec<PathBuf>) {
    let listing = match std::fs::read_dir(folder) {
        Ok(listing) => listing,
        Err(error) => {
            log::warn!("local: cannot read folder {}: {error}", folder.display());
            return;
        }
    };
    let mut here: Vec<(PathBuf, bool)> = listing
        .flatten()
        .map(|entry| {
            let path = entry.path();
            let folder = scan::is_folder(&entry, &path);
            (path, folder)
        })
        .collect();
    here.sort();
    for (path, folder) in here {
        match folder {
            true => gather(&path, found),
            false if scan::is_audio_file(&path) => found.push(path),
            false => {}
        }
    }
}

/// The library's tracks by where each file really is, for matching a path that reaches a file
/// another way. A file that cannot be resolved is left out.
fn resolve<'a>(known: &HashSet<&'a Path>) -> HashMap<PathBuf, &'a Path> {
    known
        .iter()
        .filter_map(|&file| Some((std::fs::canonicalize(file).ok()?, file)))
        .collect()
}

/// Saves `updated` to the file at `path` and, when its date changed, the date to the other files
/// of its album in `album_tracks`. It blocks on the disk, so it runs on a blocking thread, and
/// the caller holds [`tags::saving`] across it.
fn save_tags(
    path: &Path,
    album_tracks: Vec<PathBuf>,
    updated: &TrackTags,
    keep_dates: bool,
    index: &Index,
) -> Result<()> {
    let plan = tags::Plan::of(path, updated, keep_dates)?;
    // The album's other files take the date before this one is saved, so a save that fails
    // part way leaves this file's date as it was, and trying the same save again still sees
    // the date change and carries it to every file.
    // A sibling that is this file through a symbolic or a hard link would save it early, so
    // it is left to the save of the file itself, and counts as written once that succeeds.
    // Some network shares and file systems give unrelated files one identity, so a match only
    // counts when both paths lead to one place or the file has other hard links.
    let target = tags::identity(path).ok();
    let real = std::fs::canonicalize(path).ok();
    let is_alias = |sibling: &Path| {
        let Some(target) = &target else {
            return false;
        };
        tags::identity(sibling).is_ok_and(|other| {
            other.file == target.file
                && (target.links > 1 && other.links > 1
                    || real.is_some() && std::fs::canonicalize(sibling).ok() == real)
        })
    };
    let (aliases, siblings): (Vec<_>, Vec<_>) = album_tracks
        .into_iter()
        .filter(|sibling| sibling != path)
        .partition(|sibling| is_alias(sibling));
    // a value that is no date leaves every file's date as it was, so no sibling is rewritten
    let siblings = match plan.date_changed && tags::takes_date(&updated.date) {
        true => siblings,
        false => Vec::new(),
    };
    if !siblings.is_empty() {
        tags::check_writable(path)?;
    }
    // A save that edited a file where it is, as one with other hard links is, may have changed
    // it before it failed, so the next scan looks at that file again. Its last tags stay known,
    // so a file that no longer reads stays in the library as unplayable.
    let mut written = Vec::new();
    let mut reread = Vec::new();
    let mut saved = Ok(());
    for sibling in siblings {
        if let Err(error) = tags::write_date(&sibling, &updated.date, keep_dates) {
            if tags::InPlace::caused(&error) {
                reread.push(sibling);
            }
            saved = Err(error);
            break;
        }
        written.push(sibling);
    }
    let dated = written.len();
    if saved.is_ok() {
        saved = tags::write_planned(path, updated, plan);
        let touched = match &saved {
            Ok(()) => Some(&mut written),
            Err(error) => tags::InPlace::caused(error).then_some(&mut reread),
        };
        if let Some(touched) = touched {
            touched.push(path.to_path_buf());
            // the file a link names may sit in the index under another album
            touched.extend(real.filter(|real| real != path));
            touched.extend(aliases);
        }
    }
    // the person's other files changed, so the error says so rather than look like nothing did
    if dated > 0 {
        saved = saved.context(PartialAlbumDate { dated });
    }
    // A file whose tags changed may keep its own time with `keep_dates`, so the next scan
    // would trust the old tags. Dropping the rows of every file written, even when a later
    // one failed, is what makes it read them again.
    index.forget(&written);
    index.reread(&reread);
    saved
}

/// Whether `text` holds `query`, which is already lowercase, as `text.to_lowercase()` would.
/// ASCII text, which is most of a library, is lowercased into `folded`, a buffer one search
/// reuses for every title, artist and album, so a keystroke allocates nothing for it.
fn holds(text: &str, query: &str, folded: &mut String) -> bool {
    match text.is_ascii() {
        true => {
            folded.clear();
            folded.push_str(text);
            folded.make_ascii_lowercase();
            folded.contains(query)
        }
        false => text.to_lowercase().contains(query),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::ArtistRef;

    use super::*;

    fn test_track(id: &str, name: &str, artists: &str, album: &str) -> Track {
        Track {
            id: Some(TrackId::from(id)),
            name: name.to_owned(),
            playable: true,
            artists: artists.into(),
            artist_refs: [ArtistRef {
                name: artists.to_owned(),
                id: None,
                channel: false,
            }]
            .into(),
            album: album.into(),
            album_id: None,
            cover: None,
            duration: Duration::from_secs(180),
            added_at: None,
            popularity: 50,
            explicit: false,
            track_number: 1,
            disc_number: 1,
            ..Track::default()
        }
    }

    /// The editor offers to take a cover off only when it is the listener's own, and shows the
    /// first song's cover as what the playlist goes back to.
    #[test]
    fn playlist_cover_is_own_only_with_a_stored_picture() {
        let bare = test_track("/music/a.mp3", "A", "X", "Album");
        let mut covered = test_track("/music/b.mp3", "B", "X", "Album");
        covered.cover = Some("file:///art/b.jpg".into());
        let tracks = [bare, covered];
        let stored = |cover: Option<&str>| Stored {
            id: "lab".to_owned(),
            name: "Lab".to_owned(),
            modified_at: 0,
            cover: cover.map(PathBuf::from),
        };

        let plain = playlist_from(stored(None), &tracks);
        assert_eq!(plain.cover.as_deref(), Some("file:///art/b.jpg"));
        assert_eq!(plain.cover_origin, CoverOrigin::Provider);

        let own = playlist_from(stored(Some("/covers/lab.jpg")), &tracks);
        assert_eq!(own.cover.as_deref(), Some("file:///covers/lab.jpg"));
        assert_eq!(
            own.cover_origin,
            CoverOrigin::Own {
                fallback: Some("file:///art/b.jpg".to_owned())
            }
        );
    }

    #[tokio::test]
    async fn an_old_client_removes_a_song_after_its_playlist_row_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));
        let scan = |id: &str, moved| {
            Arc::new(LocalClient::new(
                Scanned {
                    tracks: vec![test_track(id, "Song", "Artist", "Album")],
                    albums: vec![],
                    portraits: HashMap::new(),
                    banners: HashMap::new(),
                    artists: vec![],
                    report: ScanReport {
                        moved,
                        ..Default::default()
                    },
                },
                db.clone(),
                index.clone(),
            ))
        };
        let old = scan("local:a", vec![]);
        let id = old.create_playlist("Mix").await.unwrap();
        old.add_tracks_to_playlist(&id, &["local:a".into()])
            .await
            .unwrap();
        let new = scan("local:b", vec![("local:a".into(), "local:b".into())]);
        new.reconcile(std::slice::from_ref(&old)).unwrap();
        assert_eq!(new.playlist(&id).await.unwrap().tracks.len(), 1);
        // The old client can still add the previous ID until the scan is installed.
        old.add_tracks_to_playlist(&id, &["local:a".into()])
            .await
            .unwrap();
        old.remove_tracks_from_playlist(&id, &["local:a".into()])
            .await
            .unwrap();
        assert!(old.playlist(&id).await.unwrap().tracks.is_empty());
        assert!(new.playlist(&id).await.unwrap().tracks.is_empty());
    }

    fn scan_tracks(
        db: &Database,
        index: &Index,
        ids: &[&str],
        moved: Vec<(String, String)>,
    ) -> Arc<LocalClient> {
        Arc::new(LocalClient::new(
            Scanned {
                tracks: ids
                    .iter()
                    .map(|id| test_track(id, id, "Artist", "Album"))
                    .collect(),
                albums: vec![],
                portraits: HashMap::new(),
                banners: HashMap::new(),
                artists: vec![],
                report: ScanReport {
                    moved,
                    ..Default::default()
                },
            },
            db.clone(),
            index.clone(),
        ))
    }

    async fn playlist_track_ids(client: &LocalClient, id: &str) -> Vec<String> {
        client
            .playlist(id)
            .await
            .unwrap()
            .tracks
            .into_iter()
            .filter_map(|track| track.id.map(|id| id.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn an_old_client_removal_keeps_a_preexisting_row_after_a_collision() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let old = scan_tracks(&db, &index, &["local:a", "local:b"], vec![]);
        let collided = old.create_playlist("Collided").await.unwrap();
        let migrated = old.create_playlist("Migrated").await.unwrap();
        let target_only = old.create_playlist("Target Only").await.unwrap();
        old.add_tracks_to_playlist(&collided, &["local:a".into(), "local:b".into()])
            .await
            .unwrap();
        old.add_tracks_to_playlist(&migrated, &["local:a".into()])
            .await
            .unwrap();
        old.add_tracks_to_playlist(&target_only, &["local:b".into()])
            .await
            .unwrap();

        let new = scan_tracks(
            &db,
            &index,
            &["local:b"],
            vec![("local:a".into(), "local:b".into())],
        );
        new.reconcile(std::slice::from_ref(&old)).unwrap();

        assert_eq!(
            new.migrated_playlist_track(&migrated, &TrackId::from("local:a")),
            Some(TrackId::from("local:b"))
        );
        assert_eq!(
            new.migrated_playlist_track(&collided, &TrackId::from("local:a")),
            None
        );
        assert_eq!(
            new.migrated_playlist_track(&target_only, &TrackId::from("local:a")),
            None
        );

        old.remove_tracks_from_playlist(&collided, &["local:a".into()])
            .await
            .unwrap();
        old.remove_tracks_from_playlist(&target_only, &["local:a".into()])
            .await
            .unwrap();
        new.remove_tracks_from_playlist(&collided, &["local:a".into()])
            .await
            .unwrap();
        assert_eq!(playlist_track_ids(&new, &collided).await, ["local:b"]);
        assert_eq!(playlist_track_ids(&new, &target_only).await, ["local:b"]);

        old.remove_tracks_from_playlist(&migrated, &["local:a".into()])
            .await
            .unwrap();
        assert!(playlist_track_ids(&new, &migrated).await.is_empty());
    }

    #[tokio::test]
    async fn chained_migrations_track_only_rows_that_migrated_at_every_hop() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let first = scan_tracks(&db, &index, &["local:a", "local:b", "local:c"], vec![]);
        let clean = first.create_playlist("Clean").await.unwrap();
        let hop1_collision = first.create_playlist("Hop 1 Collision").await.unwrap();
        let hop2_collision = first.create_playlist("Hop 2 Collision").await.unwrap();
        first
            .add_tracks_to_playlist(&clean, &["local:a".into()])
            .await
            .unwrap();
        first
            .add_tracks_to_playlist(&hop1_collision, &["local:a".into(), "local:b".into()])
            .await
            .unwrap();
        first
            .add_tracks_to_playlist(&hop2_collision, &["local:a".into(), "local:c".into()])
            .await
            .unwrap();

        let second = scan_tracks(
            &db,
            &index,
            &["local:b", "local:c"],
            vec![("local:a".into(), "local:b".into())],
        );
        second.reconcile(std::slice::from_ref(&first)).unwrap();

        let third = scan_tracks(
            &db,
            &index,
            &["local:c"],
            vec![
                ("local:a".into(), "local:c".into()),
                ("local:b".into(), "local:c".into()),
            ],
        );
        third.reconcile(&[first.clone(), second.clone()]).unwrap();

        assert_eq!(
            third.migrated_playlist_track(&clean, &TrackId::from("local:a")),
            Some(TrackId::from("local:c"))
        );
        assert_eq!(
            third.migrated_playlist_track(&clean, &TrackId::from("local:b")),
            Some(TrackId::from("local:c"))
        );
        assert_eq!(
            third.migrated_playlist_track(&hop1_collision, &TrackId::from("local:a")),
            None
        );
        assert_eq!(
            third.migrated_playlist_track(&hop1_collision, &TrackId::from("local:b")),
            Some(TrackId::from("local:c"))
        );
        assert_eq!(
            third.migrated_playlist_track(&hop2_collision, &TrackId::from("local:a")),
            None
        );
        assert_eq!(
            third.migrated_playlist_track(&hop2_collision, &TrackId::from("local:b")),
            None
        );

        first
            .remove_tracks_from_playlist(&hop1_collision, &["local:a".into()])
            .await
            .unwrap();
        first
            .remove_tracks_from_playlist(&hop2_collision, &["local:a".into()])
            .await
            .unwrap();
        second
            .remove_tracks_from_playlist(&hop2_collision, &["local:b".into()])
            .await
            .unwrap();
        first
            .remove_tracks_from_playlist(&clean, &["local:a".into()])
            .await
            .unwrap();

        assert!(playlist_track_ids(&third, &clean).await.is_empty());
        assert_eq!(
            playlist_track_ids(&third, &hop1_collision).await,
            ["local:c"]
        );
        assert_eq!(
            playlist_track_ids(&third, &hop2_collision).await,
            ["local:c"]
        );

        second
            .remove_tracks_from_playlist(&hop1_collision, &["local:b".into()])
            .await
            .unwrap();
        assert!(playlist_track_ids(&third, &hop1_collision).await.is_empty());
    }

    #[tokio::test]
    async fn a_reused_path_moved_later_does_not_retarget_an_older_client_removal() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let first = scan_tracks(&db, &index, &["local:a", "local:b"], vec![]);
        let mix = first.create_playlist("Mix").await.unwrap();
        first
            .add_tracks_to_playlist(&mix, &["local:a".into(), "local:b".into()])
            .await
            .unwrap();

        let second = scan_tracks(
            &db,
            &index,
            &["local:b"],
            vec![("local:a".into(), "local:b".into())],
        );
        second.reconcile(std::slice::from_ref(&first)).unwrap();

        let third = scan_tracks(&db, &index, &["local:a", "local:b"], vec![]);
        third.reconcile(&[first.clone(), second.clone()]).unwrap();
        third
            .add_tracks_to_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();

        first
            .remove_tracks_from_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();
        assert_eq!(
            playlist_track_ids(&third, &mix).await,
            ["local:b", "local:a"]
        );

        let fourth = scan_tracks(
            &db,
            &index,
            &["local:b", "local:d"],
            vec![("local:a".into(), "local:d".into())],
        );
        fourth
            .reconcile(&[first.clone(), second.clone(), third.clone()])
            .unwrap();

        first
            .remove_tracks_from_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();
        assert_eq!(
            playlist_track_ids(&fourth, &mix).await,
            ["local:b", "local:d"]
        );

        third
            .remove_tracks_from_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();
        assert_eq!(playlist_track_ids(&fourth, &mix).await, ["local:b"]);

        // Moving the same file back A -> B -> A must still let the original client delete the
        // confirmed round-tripped row, without deleting a collided playlist's row that moved back.
        let round_base = scan_tracks(&db, &index, &["local:r1", "local:r2"], vec![]);
        let round_trip = round_base.create_playlist("Round Trip").await.unwrap();
        let round_collided = round_base.create_playlist("Round Collided").await.unwrap();
        round_base
            .add_tracks_to_playlist(&round_trip, &["local:r1".into()])
            .await
            .unwrap();
        round_base
            .add_tracks_to_playlist(&round_collided, &["local:r1".into(), "local:r2".into()])
            .await
            .unwrap();

        let moved_out = scan_tracks(
            &db,
            &index,
            &["local:r2"],
            vec![("local:r1".into(), "local:r2".into())],
        );
        moved_out
            .reconcile(std::slice::from_ref(&round_base))
            .unwrap();

        let moved_back = scan_tracks(
            &db,
            &index,
            &["local:r1"],
            vec![("local:r2".into(), "local:r1".into())],
        );
        moved_back
            .reconcile(&[round_base.clone(), moved_out.clone()])
            .unwrap();

        assert_eq!(
            round_base.migrated_playlist_track(&round_trip, &TrackId::from("local:r1")),
            Some(TrackId::from("local:r1"))
        );
        assert_eq!(
            round_base.durable_playlist_track(&round_trip, &TrackId::from("local:r1")),
            Some(TrackId::from("local:r1"))
        );
        assert_eq!(
            round_base.durable_playlist_track(&round_collided, &TrackId::from("local:r1")),
            None
        );

        round_base
            .remove_tracks_from_playlist(&round_collided, &["local:r1".into()])
            .await
            .unwrap();
        assert_eq!(
            playlist_track_ids(&moved_back, &round_collided).await,
            ["local:r1"]
        );

        round_base
            .remove_tracks_from_playlist(&round_trip, &["local:r1".into()])
            .await
            .unwrap();
        assert!(
            playlist_track_ids(&moved_back, &round_trip)
                .await
                .is_empty()
        );

        // The collided playlist's original `local:r2` row still migrated to `local:r1` and stays
        // removable through its own original track ID.
        round_base
            .remove_tracks_from_playlist(&round_collided, &["local:r2".into()])
            .await
            .unwrap();
        assert!(
            playlist_track_ids(&moved_back, &round_collided)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn durable_playlist_track_distinguishes_omitted_files_from_collisions_and_reused_paths() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let first = scan_tracks(&db, &index, &["local:a", "local:b", "local:c"], vec![]);
        let omitted = first.create_playlist("Omitted").await.unwrap();
        let collided = first.create_playlist("Collided").await.unwrap();
        first
            .add_tracks_to_playlist(&omitted, &["local:a".into(), "local:b".into()])
            .await
            .unwrap();
        first
            .add_tracks_to_playlist(
                &collided,
                &["local:a".into(), "local:b".into(), "local:c".into()],
            )
            .await
            .unwrap();

        // Rescan omits `local:a` without moving it: SQLite still holds the row.
        let without_a = scan_tracks(&db, &index, &["local:b", "local:c"], vec![]);
        without_a.reconcile(std::slice::from_ref(&first)).unwrap();
        assert!(!without_a.indexes_track(&TrackId::from("local:a")));
        assert!(without_a.indexes_track(&TrackId::from("local:b")));
        assert_eq!(
            first.durable_playlist_track(&omitted, &TrackId::from("local:a")),
            Some(TrackId::from("local:a"))
        );

        // Removing `local:a` through `first` deletes the durable row even while `without_a` omits it.
        first
            .remove_tracks_from_playlist(&omitted, &["local:a".into()])
            .await
            .unwrap();
        assert_eq!(
            first.durable_playlist_track(&omitted, &TrackId::from("local:a")),
            None
        );
        let returned = scan_tracks(&db, &index, &["local:a", "local:b", "local:c"], vec![]);
        returned
            .reconcile(&[first.clone(), without_a.clone()])
            .unwrap();
        assert_eq!(playlist_track_ids(&returned, &omitted).await, ["local:b"]);

        // Now collide `local:a -> local:b` in `collided`, then move `local:c` into `local:a`.
        // The original client must treat `local:a` as gone and never target `local:c`'s new row.
        let after_collision = scan_tracks(
            &db,
            &index,
            &["local:b", "local:c"],
            vec![("local:a".into(), "local:b".into())],
        );
        after_collision
            .reconcile(&[first.clone(), without_a.clone(), returned.clone()])
            .unwrap();
        assert_eq!(
            returned.durable_playlist_track(&collided, &TrackId::from("local:a")),
            None
        );

        let after_reuse = scan_tracks(
            &db,
            &index,
            &["local:a", "local:b"],
            vec![("local:c".into(), "local:a".into())],
        );
        after_reuse
            .reconcile(&[
                first.clone(),
                without_a.clone(),
                returned.clone(),
                after_collision.clone(),
            ])
            .unwrap();
        assert_eq!(
            returned.durable_playlist_track(&collided, &TrackId::from("local:a")),
            None
        );
        returned
            .remove_tracks_from_playlist(&collided, &["local:a".into()])
            .await
            .unwrap();
        assert_eq!(
            playlist_track_ids(&after_reuse, &collided).await,
            ["local:b", "local:a"]
        );
    }

    /// Adding tracks to or reordering a local playlist with a custom cover updates the fallback
    /// shown if the custom picture is later removed.
    #[tokio::test]
    async fn custom_cover_fallback_updates_after_add_reorder_and_removal() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let db = Database::at(dir.join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));
        let mut a = test_track("local:a", "A", "Artist", "Album");
        a.cover = Some("file:///art/a.jpg".into());
        let mut b = test_track("local:b", "B", "Artist", "Album");
        b.cover = Some("file:///art/b.jpg".into());
        let scanned = Scanned {
            tracks: vec![a, b],
            albums: vec![],
            portraits: HashMap::new(),
            banners: HashMap::new(),
            artists: vec![],
            report: Default::default(),
        };
        let client = LocalClient::new(scanned, db, index);
        let id = client.create_playlist("Mix").await.unwrap();
        let custom = dir.join("custom.jpg");
        let expected_cover = format!("file://{}", custom.display());
        client.store.set_cover(&id, Some(custom.as_path())).unwrap();

        let empty = client.playlist(&id).await.unwrap().playlist;
        assert_eq!(empty.cover.as_deref(), Some(expected_cover.as_str()));
        assert_eq!(empty.cover_origin, CoverOrigin::Own { fallback: None });

        let initial = ["local:a".to_owned(), "local:b".to_owned()];
        client.add_tracks_to_playlist(&id, &initial).await.unwrap();
        let after_add = client.playlist(&id).await.unwrap().playlist;
        assert_eq!(after_add.cover.as_deref(), Some(expected_cover.as_str()));
        assert_eq!(
            after_add.cover_origin,
            CoverOrigin::Own {
                fallback: Some("file:///art/a.jpg".to_owned()),
            }
        );

        let reordered = ["local:b".to_owned(), "local:a".to_owned()];
        client
            .reorder_playlist(&id, &initial, &reordered)
            .await
            .unwrap();
        let after_reorder = client.playlist(&id).await.unwrap().playlist;
        assert_eq!(
            after_reorder.cover.as_deref(),
            Some(expected_cover.as_str())
        );
        assert_eq!(
            after_reorder.cover_origin,
            CoverOrigin::Own {
                fallback: Some("file:///art/b.jpg".to_owned()),
            }
        );
        client
            .remove_tracks_from_playlist(&id, &reordered[..1])
            .await
            .unwrap();
        let after_removal = client.playlist(&id).await.unwrap().playlist;
        assert_eq!(after_removal.cover, Some(expected_cover));
        assert_eq!(after_removal.cover_origin, after_add.cover_origin);
    }

    #[tokio::test]
    async fn home_feed_quick_picks_mixes_starred_played_and_random() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let db = Database::at(dir.join("state.sqlite"));
        let cache = storage::Cache::at(dir.join("cache.sqlite"));
        let index = Index::new(cache);

        let mut tracks = Vec::new();
        for i in 0..20 {
            tracks.push(test_track(
                &format!("local:{i}"),
                &format!("Track {i}"),
                &format!("Artist {}", i % 5),
                "Album",
            ));
        }

        let scanned = Scanned {
            tracks,
            albums: vec![],
            portraits: HashMap::new(),
            banners: HashMap::new(),
            artists: vec![],
            report: ScanReport::default(),
        };

        let client = LocalClient::new(scanned, db.clone(), index);

        // Star track 0 and 1
        client.set_track_saved("local:0", true).await.unwrap();
        client.set_track_saved("local:1", true).await.unwrap();

        // Record a play for track 2 in plays table
        {
            let conn = db.open().unwrap();
            conn.execute(
                "INSERT INTO plays (scope, provider, track_id, played_at, name, playable, artists, artist_refs, album, album_id, cover, duration_ms, explicit)
                 VALUES ('youtube:youtube-guest', 'local', 'local:2', 1000, 'Track 2', 1, 'Artist 2', '[]', 'Album', NULL, NULL, 180000, 0)",
                [],
            ).unwrap();
        }

        let feed = client.home().await.unwrap();
        let quick = feed.quick_picks.expect("quick picks present");
        assert_eq!(quick.len(), 20);

        // Starred tracks (0, 1) and most played track (2) should be present
        for id in ["local:0", "local:1", "local:2"] {
            assert!(quick.iter().any(|track| track.has_id(id)));
        }
    }

    #[tokio::test]
    async fn home_feed_leads_with_newest_dated_albums() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let db = Database::at(dir.join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));

        let album = |id: &str, date: Option<&str>| Album {
            id: ItemId::local(format!("local:album:{id}")),
            name: id.to_owned(),
            release_date: date.and_then(music::ReleaseDate::parse),
            ..Album::default()
        };
        let scanned = Scanned {
            tracks: vec![],
            albums: vec![
                album("undated", None),
                album("old", Some("2020-01-01")),
                album("mid", Some("2024")),
                album("new", Some("2025-06-15")),
            ],
            portraits: HashMap::new(),
            banners: HashMap::new(),
            artists: vec![],
            report: ScanReport::default(),
        };

        let client = LocalClient::new(scanned, db, index);
        let feed = client.home().await.unwrap();
        assert_eq!(feed.sections[0].title, "home-newest-releases");
        let names: Vec<&str> = feed.sections[0]
            .items
            .iter()
            .map(|item| match item {
                GenreItem::Album(album) => album.name.as_str(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(names, ["new", "mid", "old"]);
    }

    #[tokio::test]
    async fn moves_a_playlist_track_down_and_up_and_keeps_the_order() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let db = Database::at(dir.join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));
        let tracks = (0..4)
            .map(|i| {
                test_track(
                    &format!("local:{i}"),
                    &format!("Track {i}"),
                    "Artist",
                    "Album",
                )
            })
            .collect();
        let scanned = Scanned {
            tracks,
            albums: vec![],
            portraits: HashMap::new(),
            banners: HashMap::new(),
            artists: vec![],
            report: Default::default(),
        };
        let client = LocalClient::new(scanned, db.clone(), index);
        let id = client.create_playlist("Mix").await.unwrap();
        // local:gone names a file the library no longer holds, so the listing leaves it out
        let stored: Vec<String> = ["local:0", "local:gone", "local:1", "local:2", "local:3"]
            .map(str::to_owned)
            .to_vec();
        client.store.extend(&id, &stored).unwrap();
        let listed = async |client: &LocalClient| -> Vec<String> {
            let detail = client.playlist(&id).await.unwrap();
            detail
                .tracks
                .into_iter()
                .filter_map(|track| track.id.map(|id| id.to_string()))
                .collect()
        };

        let moved = |shown: &[String], from: usize, to: usize| {
            let mut wanted = shown.to_vec();
            order::move_item(&mut wanted, from, to);
            wanted
        };
        let shown = listed(&client).await;
        client
            .reorder_playlist(&id, &shown, &moved(&shown, 0, 2))
            .await
            .unwrap();
        assert_eq!(
            listed(&client).await,
            ["local:1", "local:2", "local:0", "local:3"]
        );

        let shown = listed(&client).await;
        client
            .reorder_playlist(&id, &shown, &moved(&shown, 3, 0))
            .await
            .unwrap();
        assert_eq!(
            listed(&client).await,
            ["local:3", "local:1", "local:2", "local:0"]
        );
        // the missing file stays put, and the moved track goes in front of the next listed row
        assert_eq!(
            client.store.tracks(&id).unwrap(),
            ["local:gone", "local:3", "local:1", "local:2", "local:0"]
        );

        // a listing that changed since the listener saw it moves nothing
        let stale = ["local:1", "local:2", "local:0", "local:3"].map(str::to_owned);
        assert!(
            client
                .reorder_playlist(&id, &stale, &moved(&stale, 1, 0))
                .await
                .is_err()
        );
        assert_eq!(
            listed(&client).await,
            ["local:3", "local:1", "local:2", "local:0"]
        );

        // a new client over the same database reads the kept order, as after a restart
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));
        let scanned = Scanned {
            tracks: (0..4)
                .map(|i| {
                    test_track(
                        &format!("local:{i}"),
                        &format!("Track {i}"),
                        "Artist",
                        "Album",
                    )
                })
                .collect(),
            albums: vec![],
            portraits: HashMap::new(),
            banners: HashMap::new(),
            artists: vec![],
            report: Default::default(),
        };
        let reopened = LocalClient::new(scanned, db, index);
        assert_eq!(
            listed(&reopened).await,
            ["local:3", "local:1", "local:2", "local:0"]
        );
    }

    #[tokio::test]
    async fn lists_an_artists_albums_newest_first() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let db = Database::at(dir.join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));
        let artist = ArtistRef {
            name: "Artist".to_owned(),
            id: Some(ItemId::local("artist")),
            channel: false,
        };
        let album = |id: &str, name: &str, date: &str| Album {
            id: ItemId::local(id),
            name: name.to_owned(),
            artist_refs: vec![artist.clone()],
            release_date: music::ReleaseDate::parse(date),
            ..Album::default()
        };
        // the scan lists albums by name
        let scanned = Scanned {
            tracks: vec![],
            albums: vec![
                album("a", "Alpha", "2001"),
                album("b", "Beta", "2019-03-01"),
                album("c", "Gamma", ""),
                album("d", "Delta", "2010"),
                album("e", "Epsilon", "2019-11-02"),
                album("f", "Zeta", "2010"),
            ],
            portraits: HashMap::new(),
            banners: HashMap::from([(
                "artist".to_owned(),
                "file:///music/Artist/banner.jpg".to_owned(),
            )]),
            artists: vec![SavedArtist {
                id: ItemId::local("artist"),
                name: "Artist".to_owned(),
                cover: None,
                added_at: None,
            }],
            report: Default::default(),
        };
        let client = LocalClient::new(scanned, db, index);
        let names = |albums: &[Album]| -> Vec<String> {
            albums.iter().map(|album| album.name.clone()).collect()
        };

        let page = client.artist("artist").await.unwrap();
        assert_eq!(
            page.banner.as_deref(),
            Some("file:///music/Artist/banner.jpg")
        );
        // a full date orders releases of one year, the same date keeps name order, and an album
        // without a date goes last
        assert_eq!(
            names(&page.albums),
            ["Epsilon", "Beta", "Delta", "Zeta", "Alpha", "Gamma"]
        );

        let more_by = client.album_catalogue("d", None).await.unwrap();
        assert_eq!(
            names(&more_by.also_like),
            ["Epsilon", "Beta", "Zeta", "Alpha", "Gamma"]
        );
    }

    #[tokio::test]
    async fn adding_duplicate_and_mixed_tracks_preserves_order_and_count() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let db = Database::at(dir.join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));
        let tracks = (0..3)
            .map(|i| {
                test_track(
                    &format!("local:{i}"),
                    &format!("Track {i}"),
                    "Artist",
                    "Album",
                )
            })
            .collect();
        let scanned = Scanned {
            tracks,
            albums: vec![],
            portraits: HashMap::new(),
            banners: HashMap::new(),
            artists: vec![],
            report: ScanReport::default(),
        };
        let client = LocalClient::new(scanned, db, index);
        assert!(!client.playlist_repeats());

        let id = client.create_playlist("Mix").await.unwrap();
        use music::features::PlaylistInsert as _;
        let first = TrackId::from("local:0");
        assert!(client.insert_track(&id, &first).await.unwrap());
        assert!(!client.insert_track(&id, &first).await.unwrap());
        // Adding the same song again leaves count and order unchanged.
        client
            .add_tracks_to_playlist(&id, &["local:0".to_owned()])
            .await
            .unwrap();
        let detail = client.playlist(&id).await.unwrap();
        assert_eq!(detail.playlist.track_count, 1);
        assert_eq!(client.playlists().await.unwrap()[0].track_count, 1);

        // A batch with existing and new songs (plus a repeat) appends only new songs in order.
        let batch = ["local:1", "local:0", "local:2", "local:1"]
            .map(str::to_owned)
            .to_vec();
        client.add_tracks_to_playlist(&id, &batch).await.unwrap();
        let detail = client.playlist(&id).await.unwrap();
        assert_eq!(detail.playlist.track_count, 3);
        assert_eq!(client.playlists().await.unwrap()[0].track_count, 3);
        assert_eq!(
            detail
                .tracks
                .iter()
                .filter_map(|track| track.id.as_ref().map(TrackId::to_string))
                .collect::<Vec<_>>(),
            ["local:0", "local:1", "local:2"]
        );
    }

    #[tokio::test]
    async fn durable_playlist_tracks_distinguishes_store_errors_from_empty_results() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let client = scan_tracks(&db, &index, &["local:a"], vec![]);
        let mix = client.create_playlist("Mix").await.unwrap();
        let a = TrackId::from("local:a");
        client
            .add_tracks_to_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();

        let present = client
            .durable_playlist_tracks(&mix, &mut std::iter::once(&a))
            .unwrap();
        assert_eq!(present.scan, client.scan_id());
        assert_eq!(present.tracks.get(&a), Some(&a));

        // A successful empty lookup reports no surviving rows rather than failing.
        client
            .remove_tracks_from_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();
        let empty = client
            .durable_playlist_tracks(&mix, &mut std::iter::once(&a))
            .unwrap();
        assert_eq!(empty.scan, client.scan_id());
        assert!(empty.tracks.is_empty());

        // A SQLite read error surfaces as Err so callers keep the hold instead of confirming presence.
        db.open()
            .unwrap()
            .execute("DROP TABLE playlist_tracks", [])
            .unwrap();
        assert!(
            client
                .durable_playlist_tracks(&mix, &mut std::iter::once(&a))
                .is_err()
        );
    }

    #[tokio::test]
    async fn durable_playlist_tracks_keeps_eligible_aliases_and_excludes_reused_paths() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let first = scan_tracks(&db, &index, &["local:a"], vec![]);
        let mix = first.create_playlist("Mix").await.unwrap();
        first
            .add_tracks_to_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();

        let second = scan_tracks(
            &db,
            &index,
            &["local:b"],
            vec![("local:a".into(), "local:b".into())],
        );
        second.reconcile(std::slice::from_ref(&first)).unwrap();
        assert_eq!(first.reconciled_scan_id(), second.scan_id());
        assert_eq!(second.reconciled_scan_id(), second.scan_id());

        // Simulate a row still stored under its old path while `second` displays it as `local:b`.
        second
            .remove_tracks_from_playlist(&mix, &["local:b".into()])
            .await
            .unwrap();
        first.store.add(&mix, "local:a").unwrap();
        assert_eq!(second.store.tracks(&mix).unwrap(), ["local:a"]);
        assert_eq!(playlist_track_ids(&second, &mix).await, ["local:b"]);

        let b = TrackId::from("local:b");
        let found = second
            .durable_playlist_tracks(&mix, &mut std::iter::once(&b))
            .unwrap();
        assert_eq!(found.scan, second.scan_id());
        assert_eq!(found.tracks.get(&b), Some(&b));

        // Removing through the displayed identity deletes the alias stored under the old path.
        second
            .remove_tracks_from_playlist(&mix, &["local:b".into()])
            .await
            .unwrap();
        assert!(second.store.tracks(&mix).unwrap().is_empty());

        // Once a later scan reuses `local:a` for a new file, `second` must neither treat it as a
        // surviving alias for `local:b` nor delete it.
        let third = scan_tracks(&db, &index, &["local:a", "local:b"], vec![]);
        third.reconcile(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(second.reconciled_scan_id(), third.scan_id());
        third
            .add_tracks_to_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();
        let after_reuse = second
            .durable_playlist_tracks(&mix, &mut std::iter::once(&b))
            .unwrap();
        assert_eq!(after_reuse.scan, third.scan_id());
        assert!(after_reuse.tracks.is_empty());
        second
            .remove_tracks_from_playlist(&mix, &["local:b".into()])
            .await
            .unwrap();
        assert_eq!(playlist_track_ids(&third, &mix).await, ["local:a"]);
    }

    #[tokio::test]
    async fn late_alias_survives_a_second_rename_without_claiming_a_collided_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let first = scan_tracks(&db, &index, &["local:a", "local:c"], vec![]);
        let mix = first.create_playlist("Mix").await.unwrap();
        let collided = first.create_playlist("Collided").await.unwrap();
        first
            .add_tracks_to_playlist(&mix, &["local:a".into()])
            .await
            .unwrap();
        first
            .add_tracks_to_playlist(&collided, &["local:a".into(), "local:c".into()])
            .await
            .unwrap();

        let second = scan_tracks(
            &db,
            &index,
            &["local:b", "local:c"],
            vec![("local:a".into(), "local:b".into())],
        );
        second.reconcile(std::slice::from_ref(&first)).unwrap();

        // Simulate late writes from `first` leaving only `local:a` (and `local:c` in `collided`)
        // while `second` displays `local:a` as `local:b`.
        second
            .remove_tracks_from_playlist(&mix, &["local:b".into()])
            .await
            .unwrap();
        second
            .remove_tracks_from_playlist(&collided, &["local:b".into()])
            .await
            .unwrap();
        first.store.add(&mix, "local:a").unwrap();
        first.store.add(&collided, "local:a").unwrap();
        assert_eq!(second.store.tracks(&mix).unwrap(), ["local:a"]);
        assert_eq!(
            second.store.tracks(&collided).unwrap(),
            ["local:c", "local:a"]
        );

        // A second rename moves B -> C; SQLite migrates the late A row to C in `mix`, while
        // `collided` keeps its pre-existing C row and drops A.
        let third = scan_tracks(
            &db,
            &index,
            &["local:c"],
            vec![
                ("local:a".into(), "local:c".into()),
                ("local:b".into(), "local:c".into()),
            ],
        );
        third.reconcile(&[first, second.clone()]).unwrap();

        let b = TrackId::from("local:b");
        let c = TrackId::from("local:c");
        let kept = second
            .durable_playlist_tracks(&mix, &mut std::iter::once(&b))
            .unwrap();
        assert_eq!(kept.scan, third.scan_id());
        assert_eq!(kept.tracks.get(&b), Some(&c));
        assert_eq!(second.migrated_playlist_track(&mix, &b), Some(c));

        let blocked = second
            .durable_playlist_tracks(&collided, &mut std::iter::once(&b))
            .unwrap();
        assert_eq!(blocked.scan, third.scan_id());
        assert!(blocked.tracks.is_empty());
        assert_eq!(second.migrated_playlist_track(&collided, &b), None);

        second
            .remove_tracks_from_playlist(&collided, &["local:b".into()])
            .await
            .unwrap();
        assert_eq!(playlist_track_ids(&third, &collided).await, ["local:c"]);

        second
            .remove_tracks_from_playlist(&mix, &["local:b".into()])
            .await
            .unwrap();
        assert!(playlist_track_ids(&third, &mix).await.is_empty());
    }

    #[tokio::test]
    async fn old_client_repairs_a_missing_playlist_row_at_its_migrated_path() {
        use music::features::PlaylistInsert as _;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));
        let first = scan_tracks(&db, &index, &["local:a"], vec![]);
        let mix = first.create_playlist("Mix").await.unwrap();
        let a = TrackId::from("local:a");
        assert!(first.insert_track(&mix, &a).await.unwrap());
        let second = scan_tracks(
            &db,
            &index,
            &["local:b"],
            vec![("local:a".into(), "local:b".into())],
        );
        second.reconcile(std::slice::from_ref(&first)).unwrap();
        assert!(!first.insert_track(&mix, &a).await.unwrap());
        second.store.remove(&mix, &["local:b".into()]).unwrap();
        assert!(first.insert_track(&mix, &a).await.unwrap());
        assert_eq!(second.store.tracks(&mix).unwrap(), ["local:b"]);
    }

    #[tokio::test]
    async fn insert_track_treats_eligible_alias_as_existing_but_inserts_when_reused() {
        use music::features::PlaylistInsert as _;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let index = Index::new(storage::Cache::at(dir.path().join("cache.sqlite")));

        let first = scan_tracks(&db, &index, &["local:a"], vec![]);
        let mix = first.create_playlist("Mix").await.unwrap();
        let second = scan_tracks(
            &db,
            &index,
            &["local:b"],
            vec![("local:a".into(), "local:b".into())],
        );
        second.reconcile(std::slice::from_ref(&first)).unwrap();

        // A late write from `first` would store `local:a` while `second` already shows it as
        // `local:b`, a path a later scan may give to another file, so it is refused.
        assert!(
            first
                .add_tracks_to_playlist(&mix, &["local:a".into()])
                .await
                .is_err()
        );
        assert!(
            first
                .insert_track(&mix, &TrackId::from("local:a"))
                .await
                .is_err()
        );
        // A row the migration missed still stands for `local:b` until the path is reused.
        first.store.add(&mix, "local:a").unwrap();
        let b = TrackId::from("local:b");
        assert!(!second.insert_track(&mix, &b).await.unwrap());
        assert_eq!(second.store.tracks(&mix).unwrap(), ["local:a"]);

        // Once a later scan reuses `local:a` for a different file, inserting `local:b` must
        // append a new row rather than treating the unrelated file at `local:a` as `local:b`.
        let third = scan_tracks(&db, &index, &["local:a", "local:b"], vec![]);
        third.reconcile(&[first, second.clone()]).unwrap();
        assert!(second.insert_track(&mix, &b).await.unwrap());
        assert_eq!(second.store.tracks(&mix).unwrap(), ["local:a", "local:b"]);
        assert!(!third.insert_track(&mix, &b).await.unwrap());
    }

    #[test]
    fn a_date_save_that_fails_part_way_names_the_files_already_dated() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let edited = dir.join("a.flac");
        let sibling = dir.join("b.flac");
        tags::tests::flac(&edited, &["TITLE=A", "DATE=2000"]);
        tags::tests::flac(&sibling, &["TITLE=B", "DATE=2000"]);
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));
        let mut updated = tags::read(&edited).unwrap();
        updated.title = "Renamed".to_owned();
        updated.date = "2001".to_owned();

        // the album's last file went missing after the scan, so the save stops there
        let album = vec![edited.clone(), sibling.clone(), dir.join("gone.flac")];
        let error = save_tags(&edited, album, &updated, false, &index).unwrap_err();

        assert_eq!(
            error.downcast_ref::<PartialAlbumDate>(),
            Some(&PartialAlbumDate { dated: 1 })
        );
        assert_eq!(tags::read(&sibling).unwrap().date, "2001");
        let kept = tags::read(&edited).unwrap();
        assert_eq!((kept.title.as_str(), kept.date.as_str()), ("A", "2000"));
    }

    #[test]
    fn a_value_that_is_no_date_is_not_carried_to_the_album() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let edited = dir.join("a.flac");
        let sibling = dir.join("b.flac");
        tags::tests::flac(&edited, &["TITLE=A", "DATE=2000"]);
        tags::tests::flac(&sibling, &["TITLE=B", "DATE=2000"]);
        let index = Index::new(storage::Cache::at(dir.join("cache.sqlite")));
        let mut updated = tags::read(&edited).unwrap();
        updated.date = "2001-13-01".to_owned();

        // no sibling is written, so the missing file is never reached and nothing is counted
        let album = vec![sibling.clone(), dir.join("gone.flac")];
        save_tags(&edited, album, &updated, false, &index).unwrap();

        assert_eq!(tags::read(&sibling).unwrap().date, "2000");
        assert_eq!(tags::read(&edited).unwrap().date, "2000");
    }
}
