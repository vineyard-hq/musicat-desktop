use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use gpui::{App, Context, Entity, EventEmitter, SharedString, Task};
use music::features::{DownloadGap, PlainDownloads};
use music::vault::Vault;
use music::{Album, AlbumDetail, Fraction, ItemId, Playlist, PlaylistDetail, Track};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use storage::Database;

use crate::catalog::CatalogSource;
use crate::session::StorageScope;
use crate::{
    Collection, Io, Library, LibraryEvent, Network, Outcome, Playback, Reconnected, Session,
    SessionEvent, SessionState, Shelf, Target, Toast, Toasts, join,
};

/// How many tracks download at once. Two keep the line busy without starving a track that is
/// playing.
const AT_ONCE: usize = 2;
/// How long the queue first rests after a provider refuses a download for asking too much. Each
/// refusal in a row doubles it, up to `LONGEST_REST`.
const FIRST_REST: Duration = Duration::from_secs(15);
const LONGEST_REST: Duration = Duration::from_secs(60);
/// Downloads in a row that work before a gap a refusal widened narrows again, never below the
/// provider's own.
const SPEED_UP_AFTER: u8 = 8;
/// How many finished downloads the pace is read from.
const PACE_WINDOW: usize = 12;
/// How long after its last download the pace still counts, since a rest in between would
/// otherwise promise a speed that is gone.
const PACE_FRESH: Duration = Duration::from_secs(5 * 60);
const TICK: Duration = Duration::from_millis(250);
/// How often every downloaded playlist is listed again, so tracks added elsewhere download too.
const SYNC_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long a change made in Musicat waits before its playlists are listed again, so a run of
/// likes or adds costs one listing.
const SYNC_SETTLE: Duration = Duration::from_secs(5);
/// Back off persistent storage failures without occupying a blocking worker between attempts.
const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(30);
/// The largest encoded lyrics copy one downloaded song keeps or reads back, in bytes.
const LYRICS_LIMIT: usize = 16 * 1024 * 1024;
/// How long a lyrics read waits behind the queued downloads list edits before giving up.
const LYRICS_WAIT: Duration = Duration::from_millis(350);

/// A recovery scan must not see a new marker before its stamp has advanced. No SQLite work or
/// foreground account lookup takes this lock.
static PUBLICATION: Mutex<()> = Mutex::new(());
/// Startup and the list worker must never hand off the same marker concurrently.
/// Publishers do not take this lock, even during recursive folder removal.
static RECOVERY: Mutex<()> = Mutex::new(());
/// Only blocking workers acquire this lock. A write already in progress always finishes before
/// the purge that supersedes it, even when sign-out advances the stamp during the write.
static DOWNLOAD_IO: Mutex<()> = Mutex::new(());
/// Account transitions only need the stamps and pending requests, never the SQLite lock.
static FENCES: LazyLock<Mutex<HashMap<PathBuf, Fences>>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Fences {
    /// Detect publication while a worker is processing a snapshot outside PUBLICATION.
    publications: u64,
    global_epoch: u64,
    provider_epochs: HashMap<String, u64>,
    /// Every marker has a known scope. Individual audio handoffs may still need a retry.
    recovered: bool,
    blocked_audio: Vec<PurgeScope>,
    retrying: bool,
    pending: HashMap<PathBuf, PurgeScope>,
}

/// The purge counts for one provider list when a session adopted it, checked under [`FENCES`]
/// before any write lands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stamp {
    global: u64,
    provider: u64,
}

impl Fences {
    /// A worker without a provider must keep retrying until every handoff succeeds.
    fn audio_ready(&self, provider: Option<&str>) -> bool {
        self.recovered
            && self
                .blocked_audio
                .iter()
                .all(|scope| provider.is_some_and(|owner| !scope.covers(owner)))
    }

    fn stamp(&self, provider: &str) -> Stamp {
        Stamp {
            global: self.global_epoch,
            provider: self.provider_epochs.get(provider).copied().unwrap_or(0),
        }
    }
}

/// A tagged record keeps a missing or damaged account field from becoming a whole-store clear.
#[derive(Clone, Serialize, Deserialize)]
enum PurgeScope {
    Provider(String),
    Providers(Vec<String>),
    /// Only new, explicitly scoped requests carry enough information to remove sealed audio.
    Musicat {
        accounts: Vec<String>,
        sign_out: bool,
    },
    All,
}

impl PurgeScope {
    fn covers(&self, provider: &str) -> bool {
        matches!(self, Self::All) || self.providers().iter().any(|own| own == provider)
    }

    fn providers(&self) -> Vec<String> {
        match self {
            Self::All => Vec::new(),
            Self::Provider(provider) => vec![provider.clone()],
            Self::Providers(providers) => providers.clone(),
            Self::Musicat { accounts, .. } => accounts
                .iter()
                .map(|account| format!("{}/{account}", music::MUSICAT_ACCOUNT))
                .collect(),
        }
    }

    /// Complete the audio phase before a list-only retry can run. A locked vault persists
    /// the obligation itself before acknowledging it. Never infer owners from old list keys.
    fn hand_off_audio(&self, vault: &Arc<Vault>) -> Result<()> {
        match self {
            Self::Musicat { accounts, .. } => {
                for account in accounts {
                    let shelf = vault
                        .shelf(music::MUSICAT_ACCOUNT)
                        .for_account(account)
                        .context("missing account for a download clear")?;
                    shelf.try_forget_downloads()?;
                }
                Ok(())
            }
            Self::All => vault.try_forget_downloads(),
            Self::Provider(_) | Self::Providers(_) => anyhow::bail!("missing audio clear scope"),
        }
    }

    fn run(&self, database: &Database) -> bool {
        let cleared = (|| -> Result<()> {
            let mut connection = database.open().context("cannot open the downloads list")?;
            // The journal can only be retired after the WAL commit survives power loss.
            connection.pragma_update(None, "synchronous", "FULL")?;
            let transaction = connection.transaction()?;
            match self {
                Self::Providers(_) | Self::Provider(_) | Self::Musicat { .. } => {
                    for provider in self.providers() {
                        transaction.execute(
                            "DELETE FROM downloads WHERE provider = ?",
                            params![provider],
                        )?;
                        transaction.execute(
                            "DELETE FROM pending_download_releases WHERE provider = ?",
                            params![provider],
                        )?;
                        transaction.execute(
                            "DELETE FROM downloaded_sets WHERE provider = ?",
                            params![provider],
                        )?;
                    }
                }
                Self::All => {
                    transaction.execute("DELETE FROM downloads", [])?;
                    transaction.execute("DELETE FROM pending_download_releases", [])?;
                    transaction.execute("DELETE FROM downloaded_sets", [])?;
                }
            }
            transaction.commit()?;
            Ok(())
        })();
        if let Err(error) = &cleared {
            log::warn!(
                "downloads: cannot purge the downloads list: {}",
                music::trouble::log_category(error)
            );
        }
        cleared.is_ok()
    }
}

/// Where one track stands on its way to being downloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Asked for and waiting its turn, or waiting for the network.
    Waiting,
    Running,
    Done,
    /// The last try did not work. The next sign-in tries again.
    Failed,
}

/// What a download in the list of running ones is of, with the album or playlist it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    Album(ItemId),
    Playlist(ItemId),
    Song,
}

impl Subject {
    pub fn is_song(&self) -> bool {
        matches!(self, Self::Song)
    }
}

/// An album, playlist or song that is downloading, as the list of running downloads shows it.
#[derive(Clone, Debug)]
pub struct Active {
    pub subject: Subject,
    pub id: String,
    pub cover: Option<String>,
    pub name: SharedString,
    /// Its tracks still to come, the running ones first and the rest in the order it lists them.
    pub left: Vec<Pending>,
}

/// A track still on its way, as the list of running downloads shows it.
#[derive(Clone, Debug)]
pub struct Pending {
    pub id: String,
    pub name: SharedString,
    pub artists: SharedString,
    pub running: bool,
    /// How much of a running track has arrived, from 0 to 1, when the provider can tell.
    pub fraction: Option<f32>,
}

/// Everything still downloading, taken together.
#[derive(Clone, Copy, Debug)]
pub struct Remaining {
    /// How many tracks are still to come, each counted once however many downloads hold it.
    pub songs: usize,
    /// How much of all the running downloads is in, from 0 to 1.
    pub share: f32,
    /// How long the rest should take at the pace of the latest downloads.
    pub eta: Option<Duration>,
    /// How long the queue still waits because the provider asked it to slow down, while it does.
    pub paused: Option<Duration>,
}

/// Raised when what a Downloaded filter shows may have changed, which is when a track finished
/// or went, or an album or playlist was added or removed. Progress alone never raises it, so a
/// filtered list rebuilds on this rather than on every redraw of a running download.
pub struct DownloadsChanged;

/// An album or playlist that was downloaded whole, kept with its tracks so its page opens with
/// no network.
#[derive(Clone, Serialize, Deserialize)]
enum Head {
    Album(Album),
    Playlist(Playlist),
}

#[derive(Clone, Serialize, Deserialize)]
struct Set {
    head: Head,
    tracks: Vec<Track>,
}

impl Set {
    /// The ids of the tracks in the set that can be downloaded, which are the only ones its
    /// progress counts. The others are kept so the page still lists them.
    fn ids(&self) -> impl Iterator<Item = &str> + Clone {
        self.tracks
            .iter()
            .filter(|track| downloadable(track))
            .filter_map(|track| track.provider_id())
    }
}

/// A snapshot of the download progress the views draw, so the ticker can tell whether a redraw
/// would change anything.
#[derive(PartialEq)]
struct Shown {
    /// Each running download by serial, with how much of it is in, in tenths of a percent.
    running: Vec<(u64, Option<u16>)>,
    /// The remaining song count, share in tenths of a percent, seconds of rest and minutes to go.
    remaining: Option<(usize, u16, Option<u64>, Option<u64>)>,
}

/// A downloaded track, or one on its way.
struct Entry {
    /// Whether the listener asked for this track on its own rather than as part of a set, which
    /// keeps it when the set goes.
    single: bool,
    /// An explicit unpin during restore takes precedence over a stale standalone pin.
    unpinned: bool,
    done: bool,
    /// When this download was enlisted (Unix seconds), for stable ordering of completed tracks.
    added_at: i64,
    /// Monotonic sequence breaking ties within the same second.
    order: u64,
    /// Persisted track metadata, so a Musicat download stays accessible offline and under the
    /// Downloaded filter after a restart, and any download can find its lyrics offline.
    track: Option<Track>,
    /// Whether `track` is shown under [`Downloads::completed_tracks`], which only a session that
    /// keeps track metadata for its listener does.
    listed: bool,
    /// Ends with this entry, so a lyrics owner of a removed download never matches a later one.
    membership: Membership,
}

impl Entry {
    /// A released track may already be complete even if removing its last set deleted the row.
    fn row(&self, id: String, track: Option<Track>) -> DownloadRow {
        DownloadRow {
            id,
            single: self.single,
            done: self.done,
            added_at: self.added_at,
            track,
        }
    }

    /// Takes the details of `track` asked for again, as `persist` writes them, so a corrected
    /// title survives completion. An unlisted copy keeps no library fields.
    fn refresh(&mut self, track: &Track, keep_meta: bool) {
        self.listed |= keep_meta;
        self.track = Some(kept_track(track, self.listed));
    }

    /// A listed song needs a playable library entry. Unlisted songs only
    /// need the small set of fields used for a later lyrics lookup.
    fn learn_listing(&mut self, track: &Track) -> Option<Track> {
        if self.track.is_some() || (self.listed && !downloadable(track)) {
            return None;
        }
        let kept = kept_track(track, self.listed);
        self.track = Some(kept.clone());
        Some(kept)
    }

    /// A playlist may have enlisted the track while the stored list was unavailable.
    fn merge_restored(&mut self, single: bool, done: bool, track: Option<Track>) {
        self.done |= done;
        self.single |= single && !self.unpinned;
        if self.track.is_none() {
            self.track = track;
        }
    }
}

/// What a download toast names.
#[derive(Clone)]
enum About {
    /// An album or a playlist, by name and the page it opens.
    Set { name: SharedString, target: Target },
    /// One song picked on its own.
    Song { name: SharedString, target: Target },
    /// Several songs picked one by one.
    Songs(usize),
}

impl About {
    fn of(head: &Head) -> Self {
        match head {
            Head::Album(album) => Self::Set {
                name: album.name.clone().into(),
                target: Target::Album(album.id.text().into()),
            },
            Head::Playlist(playlist) => Self::Set {
                name: playlist.name.clone().into(),
                target: Target::Playlist(playlist.id.text().into()),
            },
        }
    }

    /// The toast that says the download started.
    fn started(&self) -> Toast {
        self.toast("toast-download-started", "toast-downloads-started")
    }

    /// The toast that says the download was cancelled.
    fn cancelled(&self) -> Toast {
        self.toast("toast-download-cancelled", "toast-downloads-cancelled")
    }

    /// A one-line toast that names the album, playlist or song with `named`, or counts the songs
    /// with `counted`.
    fn toast(&self, named: &'static str, counted: &'static str) -> Toast {
        match self {
            Self::Set { name, target } | Self::Song { name, target } => {
                Toast::new(Outcome::Plain, named)
                    .single_line()
                    .name(name.clone())
                    .target(Some(target.clone()))
            }
            Self::Songs(count) => Toast::new(Outcome::Plain, counted)
                .single_line()
                .count(*count),
        }
    }
}

/// One download under way.
struct Running {
    /// Tells this run apart from an earlier one of the same track that was removed while it ran.
    serial: u64,
    progress: Fraction,
    task: Task<()>,
}

/// The tracks, albums and playlists the listener downloaded from the active provider, and the
/// line of tracks still to fetch.
///
/// What is downloaded is listed in `state.sqlite`, while the audio itself lives in the vault
/// that [`Playback`] shares with its engines. A download goes through the same engine a play
/// would, so it needs the provider signed in, and plays back with no network once it is done.
pub struct Downloads {
    session: Entity<Session>,
    playback: Entity<Playback>,
    store: Store,
    io: Io,
    /// Whose lists below these are: the provider's, and the account's within it for a
    /// provider that keeps downloads per account, as [`Session::downloads_list`] names them.
    provider: Option<Arc<str>>,
    /// The purge stamp of `provider` when it was adopted or last cleared, checked before every
    /// SQLite write so a late write from before a purge never lands after it.
    stamp: Stamp,
    tracks: HashMap<String, Entry>,
    /// Completed tracks with listed metadata in enlistment order, borrowed by views without
    /// cloning. Kept in sync with `tracks`.
    completed: Ordered,
    /// The other sessions keep only enough metadata to look up a downloaded song.
    unlisted: Ordered,
    /// Monotonic counter assigning deterministic order to restored and enlisted entries.
    next_order: u64,
    sets: HashMap<(Collection, ItemId), Set>,
    /// The songs picked one by one this run while they are still to download, so the list of
    /// running downloads can name them. A song leaves once it is in or taken off.
    songs: HashMap<String, Track>,
    queue: VecDeque<String>,
    /// The downloads under way, each with how far it has got.
    running: HashMap<String, Running>,
    /// Downloads removed while they ran, by serial. An engine cannot stop a fetch it started, so
    /// each runs to its end and whatever it kept is removed then.
    abandoned: HashMap<u64, (String, Task<()>)>,
    /// The serial the next download gets.
    serial: u64,
    /// Redraws whoever shows downloads while any is under way, so their progress moves.
    ticker: Option<Task<()>>,
    /// When the next download may start, after a provider refused the last ones or asks for
    /// room between them.
    resting: Option<Instant>,
    /// How many downloads in a row the provider refused for asking too much, which sets how
    /// long the queue rests.
    refusals: u32,
    /// The current interval and successes since the last pacing change.
    pace: Option<Duration>,
    successes: u8,
    /// When the latest downloads finished, for the pace the list of running ones reports.
    finished_at: VecDeque<Instant>,
    /// Starts the queue again once it has rested.
    wake: Option<Task<()>>,
    failed: HashSet<String>,
    /// Downloads that stopped because the connection went. They count as waiting and go back in
    /// line when the network returns.
    stalled: HashSet<String>,
    /// Fetches the tracks of an album or playlist asked for from a menu, which has none to hand.
    fetching: HashMap<ItemId, Task<()>>,
    restore: Option<Task<()>>,
    /// Membership writes and their release decisions arrive in commit order.
    notices: tokio::sync::mpsc::UnboundedSender<WriteNotice>,
    _notices: Task<()>,
    awaiting_release: HashMap<String, Arc<()>>,
    pending_releases: HashSet<String>,
    releasing: Option<Releasing>,
    removed_during_restore: Option<RemovedDuringRestore>,
    clearing: Option<Task<()>>,
    measure_after_clear: Option<Task<()>>,
    /// The pass rewriting downloads made before their provider kept plain files.
    unsealing: Option<Task<()>>,
    /// Whether that pass is owed after a sign-in, once there is an engine to run it through.
    unsealed: bool,
    /// Downloaded playlists waiting to be listed again, in the order they were asked for.
    owed: VecDeque<ItemId>,
    /// Lists the owed playlists one after another and catches each download up with it.
    syncing: Option<Task<()>>,
    /// Asks the account which downloaded songs it still serves, for a provider whose answers
    /// are whole.
    checking: Option<Task<()>>,
    /// Holds back a sync that a change in Musicat asked for until the changes stop coming.
    settling: Option<Task<()>>,
    /// When every downloaded playlist was last listed again.
    synced_at: Option<Instant>,
    /// Lists every downloaded playlist again once `SYNC_EVERY` has passed.
    _hourly: Task<()>,
}

impl EventEmitter<DownloadsChanged> for Downloads {}

impl Downloads {
    pub fn new(
        session: Entity<Session>,
        playback: Entity<Playback>,
        library: &Entity<Library>,
        network: &Entity<Network>,
        database: Database,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        // Resume even when the owner never signs back in.
        schedule_purges(&io, database.clone());
        // The queue stops while the network is gone, and picks up again once it is back.
        cx.subscribe(network, |this, _, _: &Reconnected, cx| {
            this.resume(cx);
            this.sync_due(cx);
        })
        .detach();
        cx.subscribe(&session, |this, session, event, cx| match event {
            SessionEvent::SignedIn | SessionEvent::Reconnected => {
                let provider = session.read(cx).downloads_list();
                this.adopt(provider, cx);
                this.failed.clear();
                this.requeue();
                this.pump(cx);
                this.sync_due(cx);
            }
            SessionEvent::SignedOut => this.clear(cx),
            SessionEvent::WentOffline => this.halt(cx),
            SessionEvent::LocalChanged => {}
        })
        .detach();
        // A run that starts offline never signs in, but its downloads are still listed.
        cx.observe(&session, |this, session, cx| {
            let session = session.read(cx);
            if this.provider.is_none() && matches!(session.state(), SessionState::Offline(_)) {
                let provider = session.downloads_list();
                this.adopt(provider, cx);
            }
        })
        .detach();
        // The streaming engine starts a moment after sign-in, and the queue waits for it.
        cx.observe(&playback, |this, _, cx| {
            this.pump(cx);
            this.unseal(cx);
        })
        .detach();
        // A downloaded playlist changed in Musicat downloads what was added to it.
        cx.subscribe(library, |this, _, event, cx| match event {
            LibraryEvent::TrackAdded { playlist }
            | LibraryEvent::TracksDropped { playlist, .. }
            | LibraryEvent::PlaylistChanged(playlist)
            | LibraryEvent::PlaylistChangedRemotely(playlist, _) => {
                this.sync_soon([playlist.clone()], cx)
            }
            LibraryEvent::PlaylistUpdated(detail) => {
                this.sync_soon([detail.playlist.id.clone()], cx)
            }
            // A like can land in a playlist, as YouTube Music's Liked Music, under an id
            // nothing here can tell apart, so every downloaded playlist is listed again.
            LibraryEvent::TrackSaved => {
                let playlists = this.playlists();
                this.sync_soon(playlists, cx);
            }
            _ => {}
        })
        .detach();
        let (notices, mut changes) = tokio::sync::mpsc::unbounded_channel::<WriteNotice>();
        let listener = cx.spawn(async move |this, cx| {
            while let Some(notice) = changes.recv().await {
                if this
                    .update(cx, |this, cx| this.written(notice, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let hourly = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SYNC_EVERY).await;
                if this.update(cx, |this, cx| this.sync_all(cx)).is_err() {
                    return;
                }
            }
        });
        Self {
            session,
            playback,
            store: Store {
                database,
                writes: Arc::default(),
            },
            io,
            provider: None,
            stamp: Stamp::default(),
            tracks: HashMap::new(),
            completed: Ordered::default(),
            unlisted: Ordered::default(),
            next_order: 0,
            sets: HashMap::new(),
            songs: HashMap::new(),
            queue: VecDeque::new(),
            running: HashMap::new(),
            abandoned: HashMap::new(),
            serial: 0,
            ticker: None,
            resting: None,
            refusals: 0,
            pace: None,
            successes: 0,
            finished_at: VecDeque::new(),
            wake: None,
            failed: HashSet::new(),
            stalled: HashSet::new(),
            fetching: HashMap::new(),
            restore: None,
            notices,
            _notices: listener,
            awaiting_release: HashMap::new(),
            pending_releases: HashSet::new(),
            releasing: None,
            removed_during_restore: None,
            clearing: None,
            measure_after_clear: None,
            unsealing: None,
            unsealed: false,
            owed: VecDeque::new(),
            syncing: None,
            checking: None,
            settling: None,
            synced_at: None,
            _hourly: hourly,
        }
    }

    /// Where a track stands, or `None` when it was never asked for.
    pub fn track(&self, id: &str) -> Option<Progress> {
        let entry = self.tracks.get(id)?;
        Some(match () {
            () if entry.done => Progress::Done,
            () if self.running.contains_key(id) => Progress::Running,
            () if self.failed.contains(id) => Progress::Failed,
            () => Progress::Waiting,
        })
    }

    /// How much of a track that is downloading has arrived, from 0 to 1, when the provider can
    /// tell.
    pub fn fraction(&self, id: &str) -> Option<f32> {
        self.running.get(id)?.progress.get()
    }

    /// Whether the listener downloaded track `id` on its own, rather than only as part of an
    /// album or playlist.
    pub fn single(&self, id: &str) -> bool {
        self.tracks.get(id).is_some_and(|entry| entry.single)
    }

    /// Whether a track is downloaded and plays with no network.
    pub fn has(&self, id: &str) -> bool {
        self.tracks.get(id).is_some_and(|entry| entry.done)
    }

    /// Completed downloads with persisted track metadata, in enlistment order. Populated for
    /// Musicat accounts so standalone unliked downloads stay accessible offline and under the
    /// Downloaded filter after restart.
    pub fn completed_tracks(&self) -> &[Track] {
        &self.completed.tracks
    }

    /// The active list belongs to one provider. A session that lists downloads in the
    /// library already has their metadata, so the sweep borrows that same slice.
    pub(crate) fn lyrics_tracks(&self) -> &[Track] {
        if self.completed.tracks.is_empty() {
            &self.unlisted.tracks
        } else {
            self.completed_tracks()
        }
    }

    /// The owner of completed download `id` of the list that is up, for a lyrics copy saved
    /// with it. `None` while the song is not downloaded. Reads only memory.
    pub(crate) fn lyrics_owner(&self, id: &str) -> Option<LyricsOwner> {
        if self.clearing.is_some() || self.awaiting_release.contains_key(id) {
            return None;
        }
        let provider = self.provider.clone()?;
        let entry = self.tracks.get(id).filter(|entry| entry.done)?;
        Some(LyricsOwner {
            provider,
            stamp: self.stamp,
            id: id.to_owned(),
            live: entry.membership.0.clone(),
            reader: Reader {
                store: self.store.clone(),
                io: self.io.clone(),
            },
        })
    }

    /// Whether `owner` still names a completed download of the list that is up: the same
    /// download, never one removed and asked for again, and not cleared, purged or signed out
    /// since. Reads only memory and the purge stamps.
    pub(crate) fn lyrics_current(&self, owner: &LyricsOwner) -> bool {
        self.clearing.is_none()
            && !self.awaiting_release.contains_key(&owner.id)
            && self.provider.as_ref() == Some(&owner.provider)
            && self.stamp == owner.stamp
            && Arc::ptr_eq(&self.store.writes, &owner.reader.store.writes)
            && owner.live.get()
            && self.tracks.get(&owner.id).is_some_and(|entry| {
                entry.done && Arc::ptr_eq(&entry.membership.0.0, &owner.live.0)
            })
            && stamp_of(&self.store.database, &owner.provider) == owner.stamp
    }

    /// Older standalone downloads have no listing. Learn it once from a lookup
    /// of the same song, without consulting listening history or the network.
    pub(crate) fn learn_lyrics_track(
        &mut self,
        owner: &LyricsOwner,
        track: &Track,
        cx: &mut Context<Self>,
    ) {
        if track.provider_id() != Some(owner.id.as_str())
            || track.name.trim().is_empty()
            || !self.lyrics_current(owner)
        {
            return;
        }
        let Some(entry) = self.tracks.get_mut(&owner.id) else {
            return;
        };
        let Some(kept) = entry.learn_listing(track) else {
            return;
        };
        let listed = entry.listed;
        self.complete_one(&owner.id);
        if listed {
            cx.notify();
        }
        let owner = owner.clone();
        self.write_for(owner.provider.clone(), move |store| {
            if owner.live.get() {
                store.learn_track(&owner.provider, &owner.id, &kept)?;
            }
            Ok(())
        });
    }

    /// Keeps the lyrics `encode` makes with the download `owner` names, while it is still
    /// current. `encode` runs once on the storage thread, in line with the list's other edits, and
    /// its answer is kept across a retry. Only that download's existing completed row changes,
    /// so a copy never outlives or precedes its download. `None`, or a copy over the size limit,
    /// keeps whatever was there. Only a committed first attempt acknowledges the write.
    pub(crate) fn save_lyrics(
        &self,
        owner: &LyricsOwner,
        encode: impl FnOnce(Option<String>) -> Option<String> + Send + 'static,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        if !self.lyrics_current(owner) {
            return None;
        }
        let (edit, committed) = save_edit(
            owner.provider.clone(),
            owner.id.clone(),
            owner.live.clone(),
            encode,
        );
        self.write_for(owner.provider.clone(), edit);
        Some(committed)
    }

    /// Whether the active session persists per-track download metadata for offline access.
    fn keeps_track_metadata(&self, cx: &App) -> bool {
        self.session.read(cx).on_musicat()
    }

    /// Rebuilds the ordered slices of completed tracks from `self.tracks`.
    fn rebuild_completed(&mut self) {
        let mut done: Vec<((i64, u64), bool, &Track)> = self
            .tracks
            .values()
            .filter(|entry| entry.done)
            .filter_map(|entry| {
                Some((
                    (entry.added_at, entry.order),
                    entry.listed,
                    entry.track.as_ref()?,
                ))
            })
            .collect();
        done.sort_unstable_by_key(|(key, _, _)| *key);
        self.completed = done
            .iter()
            .filter(|(_, listed, _)| *listed)
            .map(|(key, _, track)| (*key, (*track).clone()))
            .collect();
        self.unlisted = done
            .into_iter()
            .filter(|(_, listed, _)| !listed)
            .map(|(key, _, track)| (key, track.clone()))
            .collect();
    }

    /// Places the one track that just finished into `completed`, in the spot a rebuild would
    /// give it, so a bulk download does not re-sort the whole list after every track.
    fn complete_one(&mut self, id: &str) {
        let Some(entry) = self.tracks.get(id).filter(|entry| entry.done) else {
            return;
        };
        let Some(track) = entry.track.clone() else {
            return;
        };
        let key = (entry.added_at, entry.order);
        if entry.listed {
            self.completed.place(key, track);
        } else {
            self.unlisted.place(key, track);
        }
    }

    /// Where a downloaded album or playlist stands, taken from the tracks in it that can be
    /// downloaded. A track that failed is skipped, so the rest still finish the set, and the set
    /// only fails when every track did. `None` when it was never downloaded as a whole.
    pub fn set(&self, kind: Collection, id: &ItemId) -> Option<Progress> {
        let set = self.sets.get(&(kind, id.clone()))?;
        let states: Vec<Progress> = self
            .counted(set)
            .map(|id| self.track(id).unwrap_or(Progress::Failed))
            .collect();
        if states.is_empty() && set.ids().next().is_some() {
            return Some(Progress::Failed);
        }
        Some(if states.iter().all(|state| *state == Progress::Done) {
            Progress::Done
        } else if states.contains(&Progress::Running) {
            Progress::Running
        } else if states.contains(&Progress::Waiting) {
            Progress::Waiting
        } else {
            Progress::Failed
        })
    }

    /// How many of a downloaded set's tracks are in, and how many of them can be downloaded.
    pub fn counts(&self, kind: Collection, id: &ItemId) -> Option<(usize, usize)> {
        let set = self.sets.get(&(kind, id.clone()))?;
        let ids = self.counted(set);
        let done = ids.clone().filter(|id| self.has(id)).count();
        Some((done, ids.count()))
    }

    /// Tracks finished per minute over the latest downloads, or `None` while there are too few
    /// or the last one was long ago.
    fn pace(&self) -> Option<f32> {
        let (first, last) = (self.finished_at.front()?, self.finished_at.back()?);
        let span = last.duration_since(*first).as_secs_f32();
        if self.finished_at.len() < 3 || span <= 0. || last.elapsed() > PACE_FRESH {
            return None;
        }
        Some((self.finished_at.len() - 1) as f32 / span * 60.)
    }

    /// The albums and playlists still downloading by name, then the songs picked one by one, each
    /// with the tracks of it still to come.
    pub fn active(&self) -> Vec<Active> {
        let mut active: Vec<Active> = self
            .active_sets()
            .map(|(_, set)| {
                let (name, id, cover, subject) = match &set.head {
                    Head::Album(album) => (
                        &album.name,
                        &album.id,
                        &album.cover,
                        Subject::Album(album.id.clone()),
                    ),
                    Head::Playlist(playlist) => (
                        &playlist.name,
                        &playlist.id,
                        &playlist.cover,
                        Subject::Playlist(playlist.id.clone()),
                    ),
                };
                let mut left: Vec<Pending> = set
                    .tracks
                    .iter()
                    .filter(|track| downloadable(track))
                    .filter_map(|track| self.pending(track))
                    .collect();
                left.sort_by_key(|pending| !pending.running);
                Active {
                    subject,
                    id: id.to_string(),
                    cover: cover.clone(),
                    name: name.clone().into(),
                    left,
                }
            })
            .collect();
        active.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        let mut songs: Vec<Active> = self
            .songs
            .iter()
            .filter_map(|(id, track)| {
                let pending = self.pending(track)?;
                Some(Active {
                    subject: Subject::Song,
                    id: id.clone(),
                    cover: track.cover.as_deref().map(str::to_owned),
                    name: track.name.clone().into(),
                    left: vec![pending],
                })
            })
            .collect();
        songs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        active.extend(songs);
        active
    }

    /// How many tracks are still to come over every running download, how much of them is in
    /// and how long the rest should take. `None` while nothing is downloading.
    pub fn remaining(&self) -> Option<Remaining> {
        let mut ids: Vec<&str> = self
            .active_sets()
            .flat_map(|(_, set)| self.counted(set))
            .collect();
        ids.extend(
            self.songs
                .keys()
                .map(String::as_str)
                .filter(|id| self.on_its_way(id)),
        );
        ids.sort_unstable();
        ids.dedup();
        let songs = ids.iter().filter(|id| self.on_its_way(id)).count();
        if songs == 0 {
            return None;
        }
        Some(Remaining {
            songs,
            share: self.portion(ids.iter().copied()),
            eta: self
                .pace()
                .map(|rate| Duration::from_secs_f32(songs as f32 / rate * 60.)),
            paused: self.paused(),
        })
    }

    /// How much is left of a rest the provider asked for by refusing a download. The short gap
    /// a paced provider keeps between downloads does not count.
    fn paused(&self) -> Option<Duration> {
        if self.refusals == 0 || !self.running.is_empty() {
            return None;
        }
        self.resting
            .map(|until| until.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
    }

    /// The ids of the tracks of `set` its progress counts: the ones that can be downloaded,
    /// leaving out any that failed, such as a song the provider will not serve.
    fn counted<'a>(&'a self, set: &'a Set) -> impl Iterator<Item = &'a str> + Clone {
        set.ids().filter(|id| !self.failed.contains(*id))
    }

    /// The albums and playlists with a track still waiting or running.
    fn active_sets(&self) -> impl Iterator<Item = (&(Collection, ItemId), &Set)> {
        self.sets.iter().filter(|((kind, id), _)| {
            matches!(
                self.set(*kind, id),
                Some(Progress::Waiting | Progress::Running)
            )
        })
    }

    /// Whether a track is waiting its turn or running.
    fn on_its_way(&self, id: &str) -> bool {
        matches!(self.track(id), Some(Progress::Waiting | Progress::Running))
    }

    /// A track as the list of running downloads shows it, or `None` once it is in or failed.
    fn pending(&self, track: &Track) -> Option<Pending> {
        let id = track.provider_id().filter(|id| self.on_its_way(id))?;
        Some(Pending {
            id: id.to_owned(),
            name: track.name.clone().into(),
            artists: track.artists.clone().into(),
            running: self.running.contains_key(id),
            fraction: self.fraction(id),
        })
    }

    /// How much of a downloaded album or playlist is in, from 0 to 1, counting the part of each
    /// running track that has arrived.
    pub fn share(&self, kind: Collection, id: &ItemId) -> f32 {
        let Some(set) = self.sets.get(&(kind, id.clone())) else {
            return 0.;
        };
        self.portion(self.counted(set))
    }

    /// How much of `ids` is in, from 0 to 1, counting the part of each running track that has
    /// arrived. Nothing at all reads as none.
    fn portion<'a>(&self, ids: impl Iterator<Item = &'a str>) -> f32 {
        let (arrived, count) = ids.fold((0., 0usize), |(arrived, count), id| {
            let part = match self.has(id) {
                true => 1.,
                false => self.fraction(id).unwrap_or(0.),
            };
            (arrived + part, count + 1)
        });
        match count {
            0 => 0.,
            count => arrived / count as f32,
        }
    }

    /// Whether anything at all is downloaded or on its way.
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// How many tracks are downloaded or on their way.
    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    /// The ids of the artists credited on a downloaded album or playlist or on any of its tracks.
    pub fn credited(&self) -> impl Iterator<Item = &ItemId> {
        self.sets
            .values()
            .flat_map(|set| {
                let head = match &set.head {
                    Head::Album(album) => album.artist_refs.as_slice(),
                    Head::Playlist(_) => &[],
                };
                head.iter()
                    .chain(set.tracks.iter().flat_map(|track| track.artist_refs.iter()))
            })
            .filter_map(|artist| artist.id.as_ref())
    }

    /// The downloaded copy of an album page, for when the provider is out of reach.
    pub fn album_detail(&self, id: &ItemId) -> Option<AlbumDetail> {
        let set = self.sets.get(&(Collection::Album, id.clone()))?;
        let Head::Album(album) = &set.head else {
            return None;
        };
        Some(AlbumDetail {
            album: album.clone(),
            tracks: set.tracks.clone(),
            release_at: None,
        })
    }

    /// The downloaded copy of a playlist page, for when the provider is out of reach.
    pub fn playlist_detail(&self, id: &ItemId) -> Option<PlaylistDetail> {
        let set = self.sets.get(&(Collection::Playlist, id.clone()))?;
        let Head::Playlist(playlist) = &set.head else {
            return None;
        };
        Some(PlaylistDetail {
            playlist: Playlist {
                revision: None,
                ..playlist.clone()
            },
            tracks: set.tracks.clone(),
            ..Default::default()
        })
    }

    /// A request issued before publication would still carry the stamp being retired.
    fn clearing_downloads(&self, cx: &mut Context<Self>) -> bool {
        if self.clearing.is_none() && !self.session.read(cx).signing_out() {
            return false;
        }
        Toasts::post(Toast::new(Outcome::Failed, "toast-download-clearing"), cx);
        true
    }

    /// Downloads tracks the listener picked one by one.
    pub fn download_tracks(&mut self, tracks: Vec<Track>, cx: &mut Context<Self>) {
        if self.clearing_downloads(cx) {
            return;
        }
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let keep_meta = self.keeps_track_metadata(cx);
        let tracks: Vec<Track> = tracks.into_iter().filter(downloadable).collect();
        for track in &tracks {
            self.enlist(track, true, keep_meta);
            // a song already in never finishes again, so its name would stay for good
            if let Some(id) = track.provider_id().map(str::to_owned)
                && self.tracks.get(&id).is_some_and(|entry| !entry.done)
            {
                self.songs.insert(id, track.clone());
            }
        }
        self.rebuild_completed();
        let about = match tracks.as_slice() {
            [track] => track.provider_id().map(|id| About::Song {
                name: track.name.clone().into(),
                target: Target::Song(id.to_owned().into()),
            }),
            [] => None,
            tracks => Some(About::Songs(tracks.len())),
        };
        self.persist(provider, None, tracks, Vec::new());
        self.pump(cx);
        if let Some(about) = about {
            Toasts::post(about.started(), cx);
        }
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Downloads an album whose tracks are already loaded.
    pub fn download_album(&mut self, detail: AlbumDetail, cx: &mut Context<Self>) {
        if self.clearing_downloads(cx) {
            return;
        }
        let (id, set) = album_set(detail);
        Toasts::post(About::of(&set.head).started(), cx);
        self.download_set(Collection::Album, id, set, cx);
    }

    /// Downloads a playlist whose tracks are already loaded.
    pub fn download_playlist(&mut self, detail: PlaylistDetail, cx: &mut Context<Self>) {
        if self.clearing_downloads(cx) {
            return;
        }
        let (id, set) = playlist_set(detail);
        Toasts::post(About::of(&set.head).started(), cx);
        self.download_set(Collection::Playlist, id, set, cx);
    }

    /// Downloads an album named from a menu, fetching its tracks first.
    pub fn download_album_by_id(&mut self, album: &Album, cx: &mut Context<Self>) {
        if self.clearing_downloads(cx) {
            return;
        }
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&album.id)) else {
            return;
        };
        let id = album.id.clone();
        Toasts::post(
            About::Set {
                name: album.name.clone().into(),
                target: Target::Album(id.text().into()),
            }
            .started(),
            cx,
        );
        let request = self.io.spawn({
            let id = id.clone();
            async move { catalog.album(id.as_str()).await }
        });
        let task = cx.spawn(async move |this, cx| {
            let loaded = join(request).await;
            this.update(cx, |this, cx| {
                this.fetching.remove(&id);
                match loaded {
                    Ok(detail) => {
                        let (id, set) = album_set((*detail).clone());
                        this.download_set(Collection::Album, id, set, cx);
                    }
                    Err(error) => this.failed_to_fetch(&error, cx),
                }
            })
            .ok();
        });
        self.fetching.insert(album.id.clone(), task);
    }

    /// Downloads a playlist named from a menu or its page. The first page of its tracks starts
    /// downloading as soon as it arrives, and every later page joins the download as it comes,
    /// so a long playlist does not wait for all of them.
    pub fn download_playlist_by_id(&mut self, playlist: &Playlist, cx: &mut Context<Self>) {
        if self.clearing_downloads(cx) {
            return;
        }
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&playlist.id)) else {
            return;
        };
        let id = playlist.id.clone();
        Toasts::post(
            About::Set {
                name: playlist.name.clone().into(),
                target: Target::Playlist(id.text().into()),
            }
            .started(),
            cx,
        );
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            let first = io.spawn({
                let (catalog, id) = (catalog.clone(), id.clone());
                async move { catalog.playlist(id.as_str()).await }
            });
            let first = join(first).await;
            let mut next = this
                .update(cx, |this, cx| match first {
                    Ok(detail) => {
                        let mut detail = (*detail).clone();
                        let next = detail.continuation.take();
                        let (id, set) = playlist_set(detail);
                        this.download_set(Collection::Playlist, id, set, cx);
                        next
                    }
                    Err(error) => {
                        this.failed_to_fetch(&error, cx);
                        None
                    }
                })
                .ok()
                .flatten();
            while let Some(continuation) = next {
                let page = io.spawn({
                    let catalog = catalog.clone();
                    async move { catalog.playlist_continuation(&continuation).await }
                });
                let page = join(page).await;
                next = this
                    .update(cx, |this, cx| match page {
                        Ok((tracks, more)) => this
                            .extend_set(Collection::Playlist, &id, tracks, cx)
                            .then_some(more)
                            .flatten(),
                        Err(error) => {
                            log::warn!(
                                "downloads: cannot list more of playlist: {}",
                                music::trouble::log_category(&error)
                            );
                            None
                        }
                    })
                    .ok()
                    .flatten();
            }
            this.update(cx, |this, cx| {
                this.fetching.remove(&id);
                if this.owed.contains(&id) {
                    this.sync(cx);
                }
            })
            .ok();
        });
        self.fetching.insert(playlist.id.clone(), task);
    }

    /// Takes back the listener's own downloads of tracks. A track a downloaded album or
    /// playlist also holds stays downloaded for it, and the rest lose their download.
    pub fn unpin_tracks(&mut self, ids: &[String], cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let held = self.held_by_sets();
        let (kept, gone): (Vec<String>, Vec<String>) =
            ids.iter().cloned().partition(|id| held.contains(id));
        for id in &kept {
            if let Some(entry) = self.tracks.get_mut(id) {
                entry.single = false;
                entry.unpinned = true;
            }
            // no longer a download of its own, though its album or playlist keeps the file
            self.songs.remove(id);
        }
        if !kept.is_empty() {
            let target = provider.clone();
            self.write_for(provider.clone(), move |store| store.unpin(&target, &kept));
        }
        self.drop_tracks(provider, &gone, Removal::Unpinned, cx);
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Removes the downloads of tracks, and takes them out of any downloaded album or playlist
    /// that held them. A set left with no tracks stops being downloaded.
    pub fn remove_tracks(&mut self, ids: &[String], cx: &mut Context<Self>) {
        self.take_out(ids, Removal::Unpinned, cx);
    }

    /// Takes tracks out of the downloads and of every downloaded set, as `removal` says.
    fn take_out(&mut self, ids: &[String], removal: Removal, cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let gone: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut kept = Vec::new();
        let mut emptied = Vec::new();
        for ((kind, id), set) in &mut self.sets {
            let before = set.tracks.len();
            set.tracks
                .retain(|track| !track.provider_id().is_some_and(|id| gone.contains(id)));
            match (set.tracks.len() == before, set.tracks.is_empty()) {
                (true, _) => {}
                (false, true) => emptied.push((*kind, id.clone())),
                (false, false) => kept.push((*kind, id.clone(), set.clone())),
            }
        }
        if let Some(removed) = &mut self.removed_during_restore {
            removed.sets.extend(emptied.iter().cloned());
        }
        for key in &emptied {
            self.sets.remove(key);
        }
        self.drop_tracks(provider.clone(), ids, removal, cx);
        let target = provider.clone();
        self.write_for(provider, move |store| {
            for (kind, id, set) in &kept {
                store.keep_set(&target, *kind, id.as_str(), set)?;
            }
            for (kind, id) in &emptied {
                store.forget_set(&target, *kind, id.as_str())?;
            }
            Ok(())
        });
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Removes a downloaded album or playlist, and every track of it nothing else keeps.
    pub fn remove_set(&mut self, kind: Collection, id: &ItemId, cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let key = (kind, id.clone());
        let Some(set) = self.sets.remove(&key) else {
            return;
        };
        if let Some(removed) = &mut self.removed_during_restore {
            removed.sets.insert(key);
        }
        let held = self.held_by_sets();
        let gone: Vec<String> = set
            .tracks
            .iter()
            .filter_map(|track| track.provider_id().map(str::to_owned))
            .filter(|id| !held.contains(id))
            .filter(|id| !self.tracks.get(id).is_some_and(|entry| entry.single))
            .collect();
        self.release_set_tracks(&gone, cx);
        self.write_set(provider, kind, id.clone(), None, gone, Vec::new());
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Removes every download in the active storage scope, files and lists alike. On a Musicat
    /// account only that account's downloads go, leaving other accounts and services untouched.
    /// Downloads under way are fenced from landing and removed again if any finish.
    pub fn remove_all(&mut self, cx: &mut Context<Self>) {
        if self.clearing.is_some() {
            return;
        }
        let scope = self.session.read(cx).storage_scope();
        let purge = match &scope {
            StorageScope::None => return,
            StorageScope::Account { account, .. } => PurgeScope::Musicat {
                accounts: vec![account.clone()],
                sign_out: false,
            },
            StorageScope::All => PurgeScope::All,
        };
        let database = self.store.database.clone();
        let target = purge.clone();
        let request = self.io.spawn(arm_purge(database, purge, None, || {}));
        self.clearing = Some(cx.spawn(async move |this, cx| {
            let result = join(request).await;
            this.update(cx, |this, cx| {
                this.clearing = None;
                if let Err(error) = result {
                    log::warn!(
                        "downloads: cannot record clear: {}",
                        music::trouble::log_category(&error)
                    );
                    Toasts::post(
                        Toast::new(Outcome::Failed, "toast-download-clear-failed"),
                        cx,
                    );
                    this.pump(cx);
                    return;
                }
                schedule_purges(&this.io, this.store.database.clone());
                // Authorizing temporarily hides the account even though its list stays selected.
                if this
                    .provider
                    .as_deref()
                    .is_some_and(|owner| target.covers(owner))
                {
                    this.clear_active();
                    if let Some(provider) = &this.provider {
                        this.stamp = stamp_of(&this.store.database, provider);
                    }
                }
                this.pump(cx);
                this.measure_after_recovery(target, cx);
                cx.emit(DownloadsChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    /// The first handoff may fail. Measure once recovery has actually detached the audio.
    fn measure_after_recovery(&mut self, target: PurgeScope, cx: &mut Context<Self>) {
        let owners = target.providers();
        let dir = self.store.database.download_purges();
        self.measure_after_clear = Some(cx.spawn(async move |this, cx| {
            let mut delay = FIRST_RETRY;
            while !fences().get(&dir).is_some_and(|state| {
                if owners.is_empty() {
                    state.audio_ready(None)
                } else {
                    owners.iter().all(|owner| state.audio_ready(Some(owner)))
                }
            }) {
                cx.background_executor().timer(delay).await;
                delay = (delay * 2).min(MAX_RETRY);
            }
            this.update(cx, |this, cx| {
                this.playback
                    .update(cx, |playback, cx| playback.measure_storage(cx));
            })
            .ok();
        }));
    }

    /// The ids of the downloaded playlists.
    fn playlists(&self) -> Vec<ItemId> {
        self.sets
            .keys()
            .filter(|(kind, _)| *kind == Collection::Playlist)
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// Lists every downloaded playlist again unless that happened within `SYNC_EVERY`, and
    /// carries on with any listing a lost connection left owed.
    fn sync_due(&mut self, cx: &mut Context<Self>) {
        match self.synced_at {
            Some(at) if at.elapsed() < SYNC_EVERY => self.sync(cx),
            _ => self.sync_all(cx),
        }
    }

    /// Lists every downloaded playlist again and quietly downloads the tracks added to it since.
    /// Nothing happens until the account is signed in and the list is read from disk.
    fn sync_all(&mut self, cx: &mut Context<Self>) {
        let playlists = self.playlists();
        let signed_in = matches!(self.session.read(cx).state(), SessionState::SignedIn(_));
        if !signed_in {
            return;
        }
        self.check_served(cx);
        if playlists.is_empty() {
            return;
        }
        self.synced_at = Some(Instant::now());
        self.owe(playlists);
        self.sync(cx);
    }

    /// Asks the account for every downloaded song and lets go of those it no longer serves,
    /// their files and their places in this list together. Only a provider whose answers are
    /// whole says a song is gone by leaving it out, and a failed answer changes nothing.
    fn check_served(&mut self, cx: &mut Context<Self>) {
        if self.checking.is_some() || !self.session.read(cx).answers_whole() {
            return;
        }
        let (Some(provider), Some(client)) =
            (self.provider.clone(), self.session.read(cx).client())
        else {
            return;
        };
        let asked: Vec<String> = self.tracks.keys().cloned().collect();
        if asked.is_empty() {
            return;
        }
        let request = self.io.spawn({
            let asked = asked.clone();
            async move { client.tracks_by_id(&asked).await }
        });
        self.checking = Some(cx.spawn(async move |this, cx| {
            let read = join(request).await;
            this.update(cx, |this, cx| {
                this.checking = None;
                let found = match read {
                    Ok(found) => found,
                    Err(error) => {
                        return log::warn!(
                            "downloads: cannot check the downloaded songs: {}",
                            music::trouble::log_category(&error)
                        );
                    }
                };
                if this.provider.as_ref() != Some(&provider) {
                    return;
                }
                let gone: Vec<String> = asked
                    .into_iter()
                    .filter(|id| !found.contains_key(id) && this.tracks.contains_key(id))
                    .collect();
                if gone.is_empty() {
                    return;
                }
                log::info!(
                    "downloads: {} downloaded songs are no longer served",
                    gone.len()
                );
                // a set keeps the songs still served, and goes once none are; the songs gone
                // leave nothing to play offline either
                this.take_out(&gone, Removal::Revoked, cx);
            })
            .ok();
        }));
    }

    /// Lists those of `playlists` that are downloaded again once changes stop coming for
    /// `SYNC_SETTLE`.
    fn sync_soon(&mut self, playlists: impl IntoIterator<Item = ItemId>, cx: &mut Context<Self>) {
        let playlists: Vec<ItemId> = playlists
            .into_iter()
            .filter(|id| self.sets.contains_key(&(Collection::Playlist, id.clone())))
            .collect();
        if playlists.is_empty() {
            return;
        }
        self.owe(playlists);
        self.settling = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SYNC_SETTLE).await;
            this.update(cx, |this, cx| {
                this.settling = None;
                this.sync(cx);
            })
            .ok();
        }));
    }

    fn owe(&mut self, playlists: Vec<ItemId>) {
        for id in playlists {
            if !self.owed.contains(&id) {
                self.owed.push_back(id);
            }
        }
    }

    /// Starts listing the owed playlists one at a time, unless that is under way already or
    /// still settling.
    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.syncing.is_some() || self.settling.is_some() || self.owed.is_empty() {
            return;
        }
        let io = self.io.clone();
        self.syncing = Some(cx.spawn(async move |this, cx| {
            while let Some((id, catalog)) = this
                .update(cx, |this, cx| this.next_owed(cx))
                .ok()
                .flatten()
            {
                let listed = join(io.spawn({
                    let id = id.clone();
                    async move { list_whole(&catalog, id.as_str()).await }
                }))
                .await;
                let applied = this.update(cx, |this, cx| match listed {
                    Ok(detail) => this.catch_up(detail, cx),
                    Err(error) => {
                        log::warn!(
                            "downloads: cannot list playlist again: {}",
                            music::trouble::log_category(&error)
                        );
                        crate::noted(&error, cx);
                        if music::trouble::offline(&format!("{error:#}")) {
                            this.owed.push_front(id);
                        }
                    }
                });
                if applied.is_err() {
                    return;
                }
            }
        }));
    }

    /// The next owed playlist that is still downloaded, with the catalog to list it from. When
    /// none is ready the sync ends in the same update, so a playlist owed later (or one whose
    /// ongoing listing finishes) starts a new one. A playlist whose first listing is still running
    /// stays owed until that listing ends, rather than being dropped or spun on. The rest stay
    /// owed while the network is gone or the account is not signed in yet.
    fn next_owed(&mut self, cx: &mut Context<Self>) -> Option<(ItemId, Arc<CatalogSource>)> {
        if !Network::lost(cx)
            && let Some(id) = take_next_owed(&mut self.owed, &self.sets, &self.fetching)
        {
            match self.session.read(cx).catalog(Shelf::of(&id)) {
                Some(catalog) => return Some((id, catalog)),
                None => self.owed.push_front(id),
            }
        }
        self.syncing = None;
        None
    }

    /// Brings a downloaded playlist in line with a fresh listing of it. Tracks added since join
    /// the download with no toast, and tracks taken out lose their download unless a song pick
    /// or another set keeps them. A listing with no tracks empties the download only from a
    /// provider whose listings are whole ([`music::features::WholeAnswers`]); from any other it
    /// changes nothing, since that provider has more likely failed than seen the playlist emptied.
    fn catch_up(&mut self, detail: PlaylistDetail, cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let (id, fresh) = playlist_set(detail);
        if self.fetching.contains_key(&id) {
            return;
        }
        let key = (Collection::Playlist, id.clone());
        let Some(set) = self.sets.get(&key) else {
            return;
        };
        let whole = self.session.read(cx).answers_whole();
        if (fresh.tracks.is_empty() && !whole) || same(set, &fresh) {
            return;
        }
        let Some(kept) = self.sets.insert(key, fresh.clone()) else {
            return;
        };
        let held = self.held_by_sets();
        let gone: Vec<String> = kept
            .tracks
            .iter()
            .filter_map(|track| track.provider_id().map(str::to_owned))
            .filter(|id| !held.contains(id))
            .filter(|id| !self.tracks.get(id).is_some_and(|entry| entry.single))
            .collect();
        let added: Vec<Track> = fresh
            .tracks
            .iter()
            .filter(|track| downloadable(track))
            .filter(|track| {
                track.provider_id().is_some_and(|id| {
                    !self.tracks.contains_key(id)
                        || self.awaiting_release.contains_key(id)
                        || self
                            .removed_during_restore
                            .as_ref()
                            .is_some_and(|removed| removed.uncertain.contains(id))
                })
            })
            .cloned()
            .collect();
        let keep_meta = self.keeps_track_metadata(cx);
        for track in &added {
            self.enlist(track, false, keep_meta);
        }
        self.rebuild_completed();
        if !added.is_empty() || !gone.is_empty() {
            log::info!(
                "downloads: playlist gained {} tracks and lost {}",
                added.len(),
                gone.len()
            );
        }
        self.release_set_tracks(&gone, cx);
        self.persist(
            provider,
            Some((Collection::Playlist, id, fresh)),
            added,
            gone,
        );
        self.pump(cx);
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Downloads an album or playlist.
    fn download_set(&mut self, kind: Collection, id: ItemId, set: Set, cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let keep_meta = self.keeps_track_metadata(cx);
        let tracks: Vec<Track> = set
            .tracks
            .iter()
            .filter(|track| downloadable(track))
            .cloned()
            .collect();
        for track in &tracks {
            self.enlist(track, false, keep_meta);
        }
        self.rebuild_completed();
        self.sets.insert((kind, id.clone()), set.clone());
        self.persist(provider, Some((kind, id, set)), tracks, Vec::new());
        self.pump(cx);
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Adds a later page of tracks to an album or playlist already downloading. Says whether the
    /// set is still there to take them, since one cancelled meanwhile wants no more pages.
    fn extend_set(
        &mut self,
        kind: Collection,
        id: &ItemId,
        tracks: Vec<Track>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(provider) = self.provider.clone() else {
            return false;
        };
        let keep_meta = self.keeps_track_metadata(cx);
        let Some(set) = self.sets.get_mut(&(kind, id.to_owned())) else {
            return false;
        };
        set.tracks.extend(tracks.iter().cloned());
        let set = set.clone();
        let tracks: Vec<Track> = tracks.into_iter().filter(downloadable).collect();
        for track in &tracks {
            self.enlist(track, false, keep_meta);
        }
        self.rebuild_completed();
        self.persist(
            provider,
            Some((kind, id.to_owned(), set)),
            tracks,
            Vec::new(),
        );
        self.pump(cx);
        cx.emit(DownloadsChanged);
        cx.notify();
        true
    }

    /// Puts a track on the list and in the line, unless it is there already.
    fn enlist(&mut self, track: &Track, single: bool, keep_meta: bool) {
        let Some(id) = track.provider_id().map(str::to_owned) else {
            return;
        };
        let resumed = self
            .removed_during_restore
            .as_mut()
            .is_some_and(|removed| removed.uncertain.remove(&id))
            | self.awaiting_release.remove(&id).is_some();
        if self.pending_releases.remove(&id)
            && let Some(releasing) = self
                .releasing
                .as_ref()
                .filter(|releasing| releasing.checking.contains(&id))
        {
            releasing.gate.withdraw(&id);
        }
        match self.tracks.get_mut(&id) {
            Some(entry) => {
                if resumed {
                    entry.membership = Membership::default();
                }
                entry.single |= single;
                entry.refresh(track, keep_meta);
                if !entry.done && (self.failed.remove(&id) || resumed) {
                    self.queue.push_back(id);
                }
            }
            None => {
                let order = self.next_order;
                self.next_order += 1;
                self.tracks.insert(
                    id.clone(),
                    Entry {
                        single,
                        unpinned: false,
                        done: false,
                        added_at: now(),
                        order,
                        track: Some(kept_track(track, keep_meta)),
                        listed: keep_meta,
                        membership: Membership::default(),
                    },
                );
                self.queue.push_back(id);
            }
        }
    }

    /// Writes new entries and, for a whole album or playlist, the set itself. Every entry keeps
    /// its track metadata, so its lyrics can be found offline whatever the provider.
    fn persist(
        &mut self,
        provider: Arc<str>,
        set: Option<(Collection, ItemId, Set)>,
        tracks: Vec<Track>,
        released: Vec<String>,
    ) {
        let rows: Vec<_> = tracks
            .into_iter()
            .filter_map(|track| {
                let id = track.provider_id()?.to_owned();
                let entry = self.tracks.get(&id)?;
                let kept = if entry.listed {
                    track
                } else {
                    kept_track(&track, false)
                };
                Some(entry.row(id, Some(kept)))
            })
            .collect();
        if let Some((kind, id, set)) = set {
            self.write_set(provider, kind, id, Some(set), released, rows);
        } else {
            let target = provider.clone();
            self.write_for(provider, move |store| store.save_tracks(&target, &rows));
        }
    }

    /// The interval the provider wants between starting downloads, zero when it takes bursts.
    fn download_gap(&self, cx: &App) -> Duration {
        self.session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<DownloadGap>()
            .map_or(Duration::ZERO, |gap| gap.0)
    }

    /// Starts the next downloads in line, as many as may run at once, while there is an engine
    /// to fetch through and a network to fetch from.
    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.clearing.is_some()
            || Network::lost(cx)
            || self.provider.is_none()
            || !self.session.read(cx).downloads()
        {
            return;
        }
        // A failed audio handoff can still replay against the original folder. Hold new
        // downloads until recovery has detached it or the locked vault owns the clear.
        if !self.queue.is_empty() {
            let ready = fences()
                .get(&self.store.database.download_purges())
                .is_some_and(|state| state.audio_ready(self.provider.as_deref()));
            // Playback lookups have a short timeout. A queued sealed download must
            // outlast that timeout when startup recovery is still working.
            let waiting_for_key = self.playback.read(cx).vault().unlocking()
                && !self
                    .session
                    .read(cx)
                    .features_of(Shelf::Streaming)
                    .has::<PlainDownloads>();
            if !ready || waiting_for_key {
                return self.wake_at(Instant::now() + Duration::from_secs(1), cx);
            }
        }
        if let Some(until) = self.resting.filter(|until| *until > Instant::now()) {
            return self.wake_at(until, cx);
        }
        // A provider that refuses bursts gets its downloads one at a time.
        let gap = self.pace.unwrap_or_else(|| self.download_gap(cx));
        let at_once = match gap.is_zero() {
            true => AT_ONCE,
            false => 1,
        };
        let mut held_back = Vec::new();
        while self.running.len() < at_once && (gap.is_zero() || self.abandoned.is_empty()) {
            let Some(id) = self.queue.pop_front() else {
                break;
            };
            if self
                .removed_during_restore
                .as_ref()
                .is_some_and(|removed| removed.uncertain.contains(&id))
                || self.awaiting_release.contains_key(&id)
                || self.tracks.get(&id).is_none_or(|entry| entry.done)
            {
                continue;
            }
            // The release pass may be removing the old download of a track asked for again, so
            // its new download waits for the pass to come back.
            if self
                .releasing
                .as_ref()
                .is_some_and(|releasing| releasing.checking.contains(&id))
            {
                held_back.push(id);
                continue;
            }
            let progress = Fraction::default();
            let Some(download) = self.playback.read(cx).download(&id, progress.clone()) else {
                self.queue.push_front(id);
                break;
            };
            let request = self.io.spawn(download);
            let serial = self.serial;
            self.serial += 1;
            let task = cx.spawn({
                let id = id.clone();
                async move |this, cx| {
                    let fetched = join(request).await;
                    this.update(cx, |this, cx| this.finished(id, serial, fetched, cx))
                        .ok();
                }
            });
            self.running.insert(
                id,
                Running {
                    serial,
                    progress,
                    task,
                },
            );
            if !gap.is_zero() {
                self.resting = Some(Instant::now() + gap);
            }
            self.tick(cx);
            cx.notify();
        }
        for id in held_back.into_iter().rev() {
            self.queue.push_front(id);
        }
    }

    /// Keeps the views that show progress redrawing while a download runs, and stops once none
    /// does. A tick redraws only when what they show has moved since the last one.
    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            let mut shown = None;
            loop {
                cx.background_executor().timer(TICK).await;
                let going = this
                    .update(cx, |this, cx| {
                        let now = Some(this.shown());
                        if now != shown {
                            shown = now;
                            cx.notify();
                        }
                        let going = !this.running.is_empty() || this.paused().is_some();
                        if !going {
                            this.ticker = None;
                        }
                        going
                    })
                    .unwrap_or(false);
                if !going {
                    return;
                }
            }
        }));
    }

    /// What the progress views show, at the precision they draw it: each running download's
    /// share in whole tenths of a percent, and the remaining count, share, rest and wait. Two equal
    /// snapshots draw the same, so the ticker skips a redraw between them.
    fn shown(&self) -> Shown {
        let permille = |fraction: f32| (fraction.clamp(0., 1.) * 1000.).floor() as u16;
        let mut running: Vec<(u64, Option<u16>)> = self
            .running
            .values()
            .map(|run| (run.serial, run.progress.get().map(permille)))
            .collect();
        running.sort_unstable();
        let remaining = self.remaining().map(|left| {
            (
                left.songs,
                permille(left.share),
                left.paused.map(|paused| paused.as_secs()),
                left.eta.map(|eta| eta.as_secs().div_ceil(60)),
            )
        });
        Shown { running, remaining }
    }

    /// Settles download `serial` of track `id`. One that was removed while it ran has its file
    /// removed again, unless the track was asked for anew in the meantime.
    fn finished(&mut self, id: String, serial: u64, fetched: Result<()>, cx: &mut Context<Self>) {
        if self.abandoned.remove(&serial).is_some() {
            if fetched.is_ok() && !self.tracks.contains_key(&id) {
                self.playback.read(cx).discard(&id);
            }
            self.pump(cx);
            return;
        }
        if self.running.get(&id).is_none_or(|run| run.serial != serial) {
            return;
        }
        self.running.remove(&id);
        let initial_gap = self.download_gap(cx);
        match fetched {
            Ok(()) => {
                self.refusals = 0;
                if !initial_gap.is_zero() {
                    self.successes += 1;
                    if self.successes == SPEED_UP_AFTER {
                        let gap = self.pace.unwrap_or(initial_gap);
                        self.pace = Some((gap * 3 / 4).max(initial_gap));
                        self.successes = 0;
                    }
                }
                self.finished_at.push_back(Instant::now());
                if self.finished_at.len() > PACE_WINDOW {
                    self.finished_at.pop_front();
                }
                let song = self.songs.remove(&id);
                let keep_meta = self.keeps_track_metadata(cx);
                let fallback = self
                    .tracks
                    .get(&id)
                    .is_some_and(|entry| entry.track.is_none())
                    .then(|| song.or_else(|| find_in_sets(&self.sets, &id)))
                    .flatten();
                if let Some(provider) = self.provider.clone()
                    && let Some(track) = self.tracks.get_mut(&id).map(|entry| {
                        entry.done = true;
                        if entry.track.is_none() {
                            entry.track = fallback.map(|track| kept_track(&track, keep_meta));
                        }
                        entry.listed |= keep_meta;
                        entry.track.clone()
                    })
                {
                    self.complete_one(&id);
                    let done = id.clone();
                    let target = provider.clone();
                    self.write_for(provider, move |store| {
                        store.done(&target, &done, track.as_ref())
                    });
                    cx.emit(DownloadsChanged);
                }
            }
            Err(error) if error.downcast_ref::<music::Throttled>().is_some() => {
                self.refusals = self.refusals.saturating_add(1);
                let wait = rest(self.refusals);
                self.successes = 0;
                if !initial_gap.is_zero() {
                    let gap = self.pace.unwrap_or(initial_gap);
                    self.pace = Some((gap * 2).clamp(initial_gap, initial_gap * 4));
                }
                log::warn!(
                    "downloads: the provider is throttling downloads, retrying after a {}s rest",
                    wait.as_secs()
                );
                self.resting = Some(Instant::now() + wait);
                self.tick(cx);
                // The track goes to the back of the line, so one the provider keeps refusing
                // cannot hold up every other download behind it.
                if self.tracks.contains_key(&id) {
                    self.queue.push_back(id);
                }
            }
            Err(error) => {
                self.successes = 0;
                let reason = format!("{error:#}");
                log::warn!(
                    "downloads: cannot download track: {}",
                    music::trouble::log_category(&reason)
                );
                crate::noted(&error, cx);
                if self.tracks.contains_key(&id) {
                    match music::trouble::offline(&reason) {
                        true => self.stalled.insert(id),
                        false => self.failed.insert(id),
                    };
                }
            }
        }
        self.pump(cx);
        cx.notify();
    }

    /// Starts the queue again at `at`, unless something already will.
    fn wake_at(&mut self, at: Instant, cx: &mut Context<Self>) {
        if self.wake.is_some() {
            return;
        }
        self.wake = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(at.saturating_duration_since(Instant::now()))
                .await;
            this.update(cx, |this, cx| {
                this.wake = None;
                this.pump(cx);
            })
            .ok();
        }));
    }

    /// Says the tracks of an album or playlist could not be listed.
    fn failed_to_fetch(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        log::warn!(
            "downloads: cannot list the tracks to download: {}",
            music::trouble::log_category(error)
        );
        crate::noted(error, cx);
        Toasts::post(Toast::new(Outcome::Failed, "toast-download-failed"), cx);
    }

    /// Cancels the download of a song the listener stopped from the list of running downloads.
    pub fn cancel_song(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(track) = self.songs.remove(id) else {
            return;
        };
        self.remove_tracks(&[id.to_owned()], cx);
        Toasts::post(
            About::Song {
                name: track.name.into(),
                target: Target::Song(id.to_owned().into()),
            }
            .cancelled(),
            cx,
        );
    }

    /// Cancels the download of an album or playlist the listener stopped from the list of running
    /// downloads, removing its tracks, and puts up a toast that says so.
    pub fn cancel_set(&mut self, kind: Collection, id: &ItemId, cx: &mut Context<Self>) {
        let Some(set) = self.sets.get(&(kind, id.clone())) else {
            return;
        };
        let about = About::of(&set.head);
        self.fetching.remove(id);
        self.remove_set(kind, id, cx);
        Toasts::post(about.cancelled(), cx);
    }

    /// Cancels every album, playlist and song still downloading, along with the albums and
    /// playlists whose tracks are still being listed, and puts up one toast with how many tracks
    /// it stopped.
    pub fn cancel_all(&mut self, cx: &mut Context<Self>) {
        let stopped = self.remaining().map_or(0, |remaining| remaining.songs);
        let sets: Vec<(Collection, ItemId)> =
            self.active_sets().map(|(key, _)| key.clone()).collect();
        let songs: Vec<String> = self
            .songs
            .keys()
            .filter(|id| self.on_its_way(id))
            .cloned()
            .collect();
        self.fetching.clear();
        for (kind, id) in sets {
            self.remove_set(kind, &id, cx);
        }
        for id in &songs {
            self.songs.remove(id);
        }
        self.remove_tracks(&songs, cx);
        if stopped > 0 {
            Toasts::post(About::Songs(stopped).cancelled(), cx);
        }
    }

    /// Stop fetching while SQLite checks every stored owner. Keep existing audio
    /// until the membership transaction commits, even after the first restore.
    fn release_set_tracks(&mut self, ids: &[String], cx: &mut Context<Self>) {
        if let Some(removed) = &mut self.removed_during_restore {
            removed.awaiting_commit = true;
            removed.uncertain.extend(ids.iter().cloned());
        }
        self.queue.retain(|id| !ids.contains(id));
        for id in ids {
            if let Some(run) = self.running.remove(id) {
                self.abandoned.insert(run.serial, (id.clone(), run.task));
            }
        }
        self.pump(cx);
    }

    /// A restore consumes committed releases from its snapshot. Later edits notify
    /// this entity directly so the old pin stays intact on rollback.
    fn write_set(
        &mut self,
        provider: Arc<str>,
        kind: Collection,
        id: ItemId,
        set: Option<Set>,
        released: Vec<String>,
        rows: Vec<DownloadRow>,
    ) {
        let target = provider.clone();
        let notices = self.notices.clone();
        let stamp = self.stamp;
        let notify = self.removed_during_restore.is_none() && !released.is_empty();
        let ticket = Arc::new(());
        if notify {
            for id in &released {
                self.awaiting_release.insert(id.clone(), ticket.clone());
            }
        }
        self.write_for(provider, move |store| {
            let confirmed =
                store.commit_set(&target, kind, id.as_str(), set.as_ref(), &released, &rows)?;
            if notify {
                let _ = notices.send(WriteNotice {
                    provider: target.clone(),
                    stamp,
                    outcome: WriteOutcome::Committed {
                        ticket: ticket.clone(),
                        candidates: released.clone(),
                        confirmed,
                    },
                });
            }
            Ok(())
        });
    }

    fn written(&mut self, notice: WriteNotice, cx: &mut Context<Self>) {
        let WriteNotice {
            provider,
            stamp,
            outcome,
        } = notice;
        if self.provider.as_ref() != Some(&provider)
            || self.stamp != stamp
            || stamp_of(&self.store.database, &provider) != stamp
        {
            return;
        }
        let WriteOutcome::Committed {
            ticket,
            candidates,
            confirmed,
        } = outcome
        else {
            Toasts::post(
                Toast::new(Outcome::Failed, "toast-download-save-retrying"),
                cx,
            );
            return;
        };
        let held = self.held_by_sets();
        let mut gone = Vec::new();
        for id in candidates {
            if !take_release(&mut self.awaiting_release, &id, &ticket) {
                continue;
            }
            if confirmed.contains(&id)
                && !held.contains(&id)
                && !self.tracks.get(&id).is_some_and(|entry| entry.single)
            {
                gone.push(id);
            } else if self.tracks.get(&id).is_some_and(|entry| !entry.done)
                && !self.queue.contains(&id)
            {
                self.queue.push_back(id);
            }
        }
        self.release_committed(provider, gone, cx);
        self.pump(cx);
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Takes tracks off the list and removes their audio. A download of one still under way is
    /// left to end, and its file is removed when it does. Its place in line goes to the next
    /// track at once.
    fn drop_tracks(
        &mut self,
        provider: Arc<str>,
        ids: &[String],
        removal: Removal,
        cx: &mut Context<Self>,
    ) {
        if ids.is_empty() {
            return;
        }
        if let Some(removed) = &mut self.removed_during_restore {
            removed.tracks.extend(ids.iter().cloned());
            for id in ids {
                removed.uncertain.remove(id);
            }
        }
        let playback = self.playback.read(cx);
        for id in ids {
            self.tracks.remove(id);
            self.songs.remove(id);
            if let Some(run) = self.running.remove(id) {
                self.abandoned.insert(run.serial, (id.clone(), run.task));
            }
            self.failed.remove(id);
            self.stalled.remove(id);
            match removal {
                Removal::Unpinned => playback.discard(id),
                Removal::Committed => {}
                Removal::Revoked => playback.revoke(id),
            }
        }
        self.queue.retain(|id| !ids.contains(id));
        self.rebuild_completed();
        if !matches!(removal, Removal::Committed) {
            let ids = ids.to_vec();
            let target = provider.clone();
            self.write_for(provider, move |store| store.forget(&target, &ids));
        }
        self.pump(cx);
    }

    /// Every track a downloaded set holds.
    fn held_by_sets(&self) -> HashSet<String> {
        self.sets
            .values()
            .flat_map(|set| {
                set.tracks
                    .iter()
                    .filter_map(|track| track.provider_id().map(str::to_owned))
            })
            .collect()
    }

    /// Puts the downloads the lost connection stopped back at the front of the line, and starts
    /// it again.
    fn resume(&mut self, cx: &mut Context<Self>) {
        for id in self.stalled.drain() {
            self.queue.push_front(id);
        }
        self.pump(cx);
        cx.notify();
    }

    /// Stops the downloads under way and puts them back in the queue, which waits for the account
    /// to sign in again.
    fn halt(&mut self, cx: &mut Context<Self>) {
        self.running.clear();
        self.ticker = None;
        self.requeue();
        cx.notify();
    }

    /// Puts every track not yet in back in line, as after a sign-in.
    fn requeue(&mut self) {
        self.stalled.clear();
        self.queue = self
            .tracks
            .iter()
            .filter(|(id, entry)| !entry.done && !self.running.contains_key(*id))
            .map(|(id, _)| id.clone())
            .collect();
    }

    /// Reads the lists named `provider` from disk, unless they are the ones already up.
    fn adopt(&mut self, provider: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.provider == provider
            && provider
                .as_deref()
                .is_none_or(|owner| stamp_of(&self.store.database, owner) == self.stamp)
        {
            return;
        }
        self.clear(cx);
        let Some(provider) = provider else {
            return;
        };
        self.provider = Some(provider.clone());
        let stamp = stamp_of(&self.store.database, &provider);
        self.stamp = stamp;
        let store = self.store.clone();
        let io = self.io.clone();
        self.removed_during_restore = Some(RemovedDuringRestore::default());
        self.restore = Some(cx.spawn(async move |this, cx| {
            let mut delay = FIRST_RETRY;
            let mut restored = loop {
                let read = provider.clone();
                let reader = store.clone();
                let request = io.spawn_blocking(move || reader.restore(&read));
                match join(request).await {
                    Ok(restored) => {
                        // A removal queued during the read may still be waiting for SQLite.
                        // Wait behind it in the same FIFO, then read the committed releases.
                        let Ok(wait) = this.update(cx, |this, _| {
                            let removed = this.removed_during_restore.as_mut()?;
                            if !std::mem::take(&mut removed.awaiting_commit) {
                                return None;
                            }
                            let (sent, done) = tokio::sync::oneshot::channel();
                            let mut sent = Some(sent);
                            this.write_for(provider.clone(), move |_| {
                                if let Some(sent) = sent.take() {
                                    let _ = sent.send(());
                                }
                                Ok(())
                            });
                            Some(done)
                        }) else {
                            return;
                        };
                        let Some(wait) = wait else { break restored };
                        if wait.await.is_err() {
                            return;
                        }
                        continue;
                    }
                    Err(error) => log::warn!(
                        "downloads: cannot read the list: {}",
                        music::trouble::log_category(&error)
                    ),
                }
                cx.background_executor().timer(delay).await;
                delay = (delay * 2).min(MAX_RETRY);
                if stamp_of(&store.database, &provider) != stamp {
                    return;
                }
            };
            this.update(cx, |this, cx| {
                if this.provider.as_ref() != Some(&provider)
                    || this.stamp != stamp
                    || stamp_of(&this.store.database, &provider) != stamp
                {
                    return;
                }
                let mut removed = this.removed_during_restore.take().unwrap_or_default();
                removed.filter(&mut restored);
                let Restored {
                    tracks,
                    sets,
                    releases,
                } = restored;
                // A request made while the read was in flight supersedes an older release.
                let confirmed: HashSet<_> = releases.into_iter().collect();
                removed.uncertain.extend(
                    confirmed
                        .iter()
                        .filter(|id| !this.tracks.contains_key(*id))
                        .cloned(),
                );
                let keep_meta = this.keeps_track_metadata(cx);
                for (kind, id, set) in sets {
                    this.sets.entry((kind, id)).or_insert(set);
                }
                // A row from before every download kept metadata borrows it from a set.
                let mut in_sets: HashMap<&str, &Track> = HashMap::new();
                if tracks.iter().any(|row| row.track.is_none()) {
                    for track in this.sets.values().flat_map(|set| set.tracks.iter()) {
                        if let Some(id) = track.provider_id() {
                            in_sets.entry(id).or_insert(track);
                        }
                    }
                }
                let shift = tracks.len() as u64;
                if !this.tracks.is_empty() && shift > 0 {
                    for entry in this.tracks.values_mut() {
                        entry.order += shift;
                    }
                    this.next_order += shift;
                }
                for (
                    index,
                    DownloadRow {
                        id,
                        single,
                        done,
                        added_at,
                        track,
                    },
                ) in tracks.into_iter().enumerate()
                {
                    if !done && !this.tracks.contains_key(&id) && !this.queue.contains(&id) {
                        this.queue.push_back(id.clone());
                    }
                    let track =
                        track.or_else(|| in_sets.get(id.as_str()).map(|&track| track.clone()));
                    let order = index as u64;
                    match this.tracks.get_mut(&id) {
                        Some(entry) => {
                            entry.merge_restored(single, done, track);
                            entry.listed |= keep_meta;
                        }
                        None => {
                            this.tracks.insert(
                                id,
                                Entry {
                                    single,
                                    unpinned: false,
                                    done,
                                    added_at,
                                    order,
                                    track,
                                    listed: keep_meta,
                                    membership: Membership::default(),
                                },
                            );
                        }
                    }
                }
                drop(in_sets);
                this.next_order = this.next_order.max(shift);
                if !removed.uncertain.is_empty() {
                    let held = this.held_by_sets();
                    let gone = removed.unowned(&this.tracks, &held, &confirmed);
                    for id in removed.uncertain {
                        if this.tracks.get(&id).is_some_and(|entry| !entry.done)
                            && !this.queue.contains(&id)
                        {
                            this.queue.push_back(id);
                        }
                    }
                    this.release_committed(provider.clone(), gone, cx);
                }
                this.queue
                    .retain(|id| this.tracks.get(id).is_some_and(|entry| !entry.done));
                this.rebuild_completed();
                this.unsealed = this
                    .session
                    .read(cx)
                    .features_of(Shelf::Streaming)
                    .has::<PlainDownloads>();
                this.unseal(cx);
                this.pump(cx);
                this.sync_due(cx);
                cx.emit(DownloadsChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    /// A durable release outlives delayed engine startup and asynchronous demotion. Its file
    /// work runs in passes on a blocking thread, and only the answers come back here.
    fn release_committed(&mut self, provider: Arc<str>, gone: Vec<String>, cx: &mut Context<Self>) {
        if gone.is_empty() {
            return;
        }
        self.drop_tracks(provider.clone(), &gone, Removal::Committed, cx);
        self.pending_releases.extend(gone);
        if self.releasing.is_some() {
            return;
        }
        let stamp = self.stamp;
        let database = self.store.database.clone();
        let io = self.io.clone();
        let gate = Gate::default();
        let task = cx.spawn({
            let gate = gate.clone();
            async move |this, cx| {
                let mut delay = FIRST_RETRY;
                loop {
                    cx.background_executor().timer(delay).await;
                    delay = (delay * 2).min(MAX_RETRY);
                    // Every exit that ends the loop clears its handle, so a later release starts
                    // a new one rather than waiting on a finished task.
                    let step = this
                        .update(cx, |this, cx| this.start_release_pass(&provider, stamp, cx))
                        .unwrap_or(ReleaseStep::End);
                    let (ids, releases) = match step {
                        ReleaseStep::End => break,
                        ReleaseStep::Wait => continue,
                        ReleaseStep::Pass(ids, releases) => (ids, releases),
                    };
                    let pass = {
                        let gate = gate.clone();
                        let database = database.clone();
                        let provider = provider.clone();
                        io.spawn_blocking(move || {
                            release_pass(ids, &*releases, &gate, || {
                                stamp_of(&database, &provider) == stamp
                            })
                        })
                    };
                    let released = pass.await.unwrap_or_default();
                    let more = this
                        .update(cx, |this, cx| {
                            this.settle_release_pass(&provider, stamp, &gate, released, cx)
                        })
                        .unwrap_or(false);
                    if !more {
                        break;
                    }
                }
            }
        });
        self.releasing = Some(Releasing {
            checking: HashSet::new(),
            gate,
            _task: task,
        });
    }

    /// Whether the release loop of `provider` at `stamp` may still act for the account that is
    /// up: `Some(true)` when it may, `Some(false)` while an authorization hides that account, and
    /// `None` once the loop has nothing more to do for it.
    fn release_owner(&self, provider: &Arc<str>, stamp: Stamp, cx: &App) -> Option<bool> {
        if self.provider.as_ref() != Some(provider)
            || stamp_of(&self.store.database, provider) != stamp
        {
            return None;
        }
        // Authorizing a replacement temporarily hides the current owner.
        // A cancellation restores it without triggering another adoption.
        let session = self.session.read(cx);
        let Some(owner) = session.downloads_list() else {
            return matches!(session.state(), SessionState::Authorizing(_)).then_some(false);
        };
        (owner == *provider).then_some(true)
    }

    /// Picks the tracks the next release pass checks, all of them so none waits behind the
    /// rest, and marks them as being checked so none starts downloading while the pass runs.
    fn start_release_pass(&mut self, provider: &Arc<str>, stamp: Stamp, cx: &App) -> ReleaseStep {
        let step = 'step: {
            match self.release_owner(provider, stamp, cx) {
                None => break 'step ReleaseStep::End,
                Some(false) => break 'step ReleaseStep::Wait,
                Some(true) => {}
            }
            let held = self.held_by_sets();
            let tracks = &self.tracks;
            self.pending_releases
                .retain(|id| !tracks.contains_key(id) && !held.contains(id));
            if self.pending_releases.is_empty() {
                break 'step ReleaseStep::End;
            }
            let Some(releases) = self.playback.read(cx).releases() else {
                break 'step ReleaseStep::Wait;
            };
            // A cancelled fetch may still commit after an absence check.
            let ids: Vec<String> = self
                .pending_releases
                .iter()
                .filter(|id| {
                    !self.running.contains_key(*id)
                        && !self.abandoned.values().any(|(writing, _)| writing == *id)
                })
                .cloned()
                .collect();
            if ids.is_empty() {
                break 'step ReleaseStep::Wait;
            }
            if let Some(releasing) = &mut self.releasing {
                releasing.gate.renew();
                releasing.checking = ids.iter().cloned().collect();
            }
            ReleaseStep::Pass(ids, releases)
        };
        if matches!(step, ReleaseStep::End) {
            self.releasing = None;
        }
        step
    }

    /// Takes the answers of a release pass. A track is acknowledged only while its release is
    /// still pending and nothing asked for it since, so a durable release never retires over a
    /// download made after its absence was checked. Answers whether the loop goes on.
    fn settle_release_pass(
        &mut self,
        provider: &Arc<str>,
        stamp: Stamp,
        gate: &Gate,
        released: Vec<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(releasing) = self
            .releasing
            .as_mut()
            .filter(|releasing| releasing.gate.is(gate))
        else {
            return false;
        };
        let checked = std::mem::take(&mut releasing.checking);
        let held_back = self.queue.iter().any(|id| checked.contains(id));
        let more = match self.release_owner(provider, stamp, cx) {
            None => false,
            Some(false) => true,
            Some(true) => {
                let held = self.held_by_sets();
                let finished: Vec<String> = released
                    .into_iter()
                    .filter(|id| {
                        self.pending_releases.contains(id)
                            && !self.tracks.contains_key(id)
                            && !held.contains(id)
                            && !self.running.contains_key(id)
                            && !self.abandoned.values().any(|(writing, _)| writing == id)
                    })
                    .collect();
                for id in &finished {
                    self.pending_releases.remove(id);
                }
                if !finished.is_empty() {
                    let target = provider.clone();
                    self.write_for(provider.clone(), move |store| {
                        store.acknowledge_releases(&target, &finished)
                    });
                }
                !self.pending_releases.is_empty()
            }
        };
        if !more {
            self.releasing = None;
        }
        if held_back {
            self.pump(cx);
        }
        more
    }

    /// Clears the in-memory lists and background work of the current provider while keeping
    /// `self.provider` selected, for `remove_all`.
    fn clear_active(&mut self) {
        self.tracks.clear();
        self.completed = Ordered::default();
        self.unlisted = Ordered::default();
        self.songs.clear();
        self.sets.clear();
        self.queue.clear();
        for (id, run) in self.running.drain() {
            self.abandoned.insert(run.serial, (id, run.task));
        }
        self.ticker = None;
        self.resting = None;
        self.refusals = 0;
        self.pace = None;
        self.successes = 0;
        self.wake = None;
        self.failed.clear();
        self.stalled.clear();
        self.fetching.clear();
        self.restore = None;
        self.releasing = None;
        self.pending_releases.clear();
        self.awaiting_release.clear();
        self.removed_during_restore = None;
        self.unsealing = None;
        self.unsealed = false;
        self.owed.clear();
        self.syncing = None;
        self.checking = None;
        self.settling = None;
        self.synced_at = None;
    }

    /// Forgets the lists of the provider that was up.
    fn clear(&mut self, cx: &mut Context<Self>) {
        self.provider = None;
        self.stamp = Stamp::default();
        self.clear_active();
        self.abandoned.clear();
        cx.emit(DownloadsChanged);
        cx.notify();
    }

    /// Starts the pass that rewrites the finished downloads still sealed as plain files, when
    /// one is owed and an engine is up to run it.
    fn unseal(&mut self, cx: &mut Context<Self>) {
        if !self.unsealed || self.unsealing.is_some() {
            return;
        }
        let ids = self
            .tracks
            .iter()
            .filter(|(_, entry)| entry.done)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            self.unsealed = false;
            return;
        }
        let Some(pass) = self.playback.read(cx).unseal(ids) else {
            return;
        };
        self.unsealed = false;
        let request = self.io.spawn(async move {
            pass.await;
            anyhow::Ok(())
        });
        self.unsealing = Some(cx.spawn(async move |this, cx| {
            join(request).await.ok();
            this.update(cx, |this, _| this.unsealing = None).ok();
        }));
    }

    /// Runs one write for `provider` on a blocking thread and logs what went wrong. Writes land
    /// in the order they were asked for, since a later one may undo an earlier, and are dropped
    /// if a purge moved `provider`'s stamp on since this session adopted it. When a pending purge
    /// fails transiently, valid post-purge edits stay queued and retry instead of being silently
    /// dropped.
    fn write_for(
        &self,
        provider: Arc<str>,
        mut edit: impl FnMut(&Store) -> Result<()> + Send + 'static,
    ) {
        let store = self.store.clone();
        let stamp = self.stamp;
        let target = provider.clone();
        let mut notify = Some(self.notices.clone());
        let edit = move |store: &Store| {
            let result = edit(store);
            if result.is_err()
                && let Some(sender) = notify.take()
            {
                let _ = sender.send(WriteNotice {
                    provider: target.clone(),
                    stamp,
                    outcome: WriteOutcome::Retrying,
                });
            }
            result
        };
        if store.enqueue_write(provider, self.stamp, Box::new(edit)) {
            drop(self.io.spawn(async move {
                retry_storage(move || !store.drain_once()).await;
            }));
        }
    }
}

/// Tracks in enlistment order, with the `(added_at, order)` of each side by side, so one
/// finished download is placed with a binary search rather than a rebuild of the whole list.
#[derive(Default)]
struct Ordered {
    keys: Vec<(i64, u64)>,
    tracks: Vec<Track>,
}

impl Ordered {
    /// Puts `track` where a rebuild would, replacing the one already at `key`.
    fn place(&mut self, key: (i64, u64), track: Track) {
        match self.keys.binary_search(&key) {
            Ok(at) => self.tracks[at] = track,
            Err(at) => {
                self.keys.insert(at, key);
                self.tracks.insert(at, track);
            }
        }
    }
}

impl FromIterator<((i64, u64), Track)> for Ordered {
    /// Takes tracks already sorted by key.
    fn from_iter<I: IntoIterator<Item = ((i64, u64), Track)>>(iter: I) -> Self {
        let (keys, tracks) = iter.into_iter().unzip();
        Self { keys, tracks }
    }
}

/// Whether one download is still the same membership, shared by every [`LyricsOwner`] of it.
/// Only the [`Membership`] of its entry sets it, once, when the entry goes.
#[derive(Clone)]
struct Live(Arc<AtomicBool>);

impl Live {
    fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl PartialEq for Live {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Live {}

/// One download from when it is enlisted until its entry is removed, cleared with its list or
/// replaced by a later restore. A removed and requested download is a new membership.
struct Membership(Live);

impl Default for Membership {
    fn default() -> Self {
        Self(Live(Arc::new(AtomicBool::new(true))))
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.0.0.store(false, Ordering::Release);
    }
}

/// What a [`LyricsOwner`] reads through: the downloads list it came from and the runtime that
/// drains that list's queue.
#[derive(Clone)]
struct Reader {
    store: Store,
    io: Io,
}

impl PartialEq for Reader {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.store.writes, &other.store.writes)
    }
}

impl Eq for Reader {}

/// One completed download a lyrics copy belongs to: its list, the purge epoch that list was
/// adopted at, the song and the membership. Taken with [`Downloads::lyrics_owner`] before any
/// work and checked with [`Downloads::lyrics_current`] before its result is used, it never
/// matches a download that was removed, asked for again, purged or signed out since.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LyricsOwner {
    provider: Arc<str>,
    stamp: Stamp,
    id: String,
    live: Live,
    reader: Reader,
}

impl LyricsOwner {
    /// Reads the lyrics copy kept with this download, behind every list edit already queued,
    /// so a row a removal or a purge is about to delete is never read for a later download.
    /// `None` when there is none or the download is gone. Blocks, so it runs on a background
    /// thread and never inside a downloads list edit. Fails when the list stays busy or
    /// unreadable for a while.
    pub(crate) fn read(&self) -> Result<Option<String>> {
        self.read_within(LYRICS_WAIT)
    }

    fn read_within(&self, wait: Duration) -> Result<Option<String>> {
        if !self.live.get() {
            return Ok(None);
        }
        let (edit, read) = read_edit(self.provider.clone(), self.id.clone(), self.live.clone());
        let store = &self.reader.store;
        // Drain on the runtime like every other write, so lock contention cannot outlast the wait.
        if store.enqueue_write(self.provider.clone(), self.stamp, edit) {
            let store = store.clone();
            drop(self.reader.io.spawn(async move {
                retry_storage(move || !store.drain_once()).await;
            }));
        }
        match read.recv_timeout(wait) {
            Ok(read) => Ok(read?.filter(|_| self.live.get())),
            // A purge moved the stamp on and the read was dropped with the rest.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                anyhow::bail!("the downloads list is busy")
            }
        }
    }
}

/// The queued edit that keeps one download's lyrics copy. It encodes once, keeps the answer
/// for a retry, and skips a download that went before its turn came.
fn save_edit(
    provider: Arc<str>,
    id: String,
    live: Live,
    encode: impl FnOnce(Option<String>) -> Option<String> + Send + 'static,
) -> (Edit, tokio::sync::oneshot::Receiver<()>) {
    let (send, committed) = tokio::sync::oneshot::channel();
    let mut send = Some(send);
    let mut encode = Some(encode);
    let mut encoded = None;
    let edit = move |store: &Store| {
        // A failed attempt may retry locally, but cannot authorize a late upload.
        let send = send.take();
        if !live.get() {
            return Ok(());
        }
        // Read directly on the current queue turn. Enqueuing another read here
        // would wait for the very edit that is holding the queue.
        if encode.is_some() {
            let previous = store.read_lyrics(&provider, &id)?;
            encoded = encode.take().and_then(|make| make(previous));
        }
        let Some(lyrics) = encoded.as_deref() else {
            return Ok(());
        };
        if lyrics.len() > LYRICS_LIMIT {
            log::warn!("downloads: lyrics copy is too large to keep");
            return Ok(());
        }
        if store.save_lyrics(&provider, &id, lyrics)?
            && let Some(send) = send
        {
            let _ = send.send(());
        }
        Ok(())
    };
    (Box::new(edit), committed)
}

/// The queued edit that reads one download's lyrics copy, and where its answer arrives. The
/// edit answers once and always succeeds, so a failed read never holds back the queue.
fn read_edit(
    provider: Arc<str>,
    id: String,
    live: Live,
) -> (Edit, std::sync::mpsc::Receiver<Result<Option<String>>>) {
    let (sent, read) = std::sync::mpsc::sync_channel(1);
    let mut sent = Some(sent);
    let edit: Edit = Box::new(move |store: &Store| {
        if let Some(sent) = sent.take() {
            let lyrics = match live.get() {
                true => store.read_lyrics(&provider, &id),
                false => Ok(None),
            };
            let _ = sent.send(lyrics);
        }
        Ok(())
    });
    (edit, read)
}

/// Why a download is taken out, which decides what becomes of its file.
#[derive(Clone, Copy)]
enum Removal {
    /// SQLite already removed the row. The release worker checks the shelf before discarding.
    Committed,
    /// The listener no longer wants it: the file may stay in the cache to play offline.
    Unpinned,
    /// The provider no longer serves it: the file and its cached copies go.
    Revoked,
}

/// The loop that retries delayed releases until each removed track's audio is confirmed gone.
/// Dropping it closes its gate, so a pass still running on a blocking thread touches no file
/// once the drop returns.
struct Releasing {
    /// The tracks the pass out on a blocking thread may still remove. None of them starts
    /// downloading until the pass comes back.
    checking: HashSet<String>,
    gate: Gate,
    _task: Task<()>,
}

impl Drop for Releasing {
    fn drop(&mut self) {
        self.gate.close();
    }
}

/// Lets a release pass on a blocking thread touch files only while it stays open. Closing it
/// waits out the one track the pass is on.
#[derive(Clone, Default)]
struct Gate(Arc<GateState>);

#[derive(Default)]
struct GateState {
    closed: AtomicBool,
    /// Held while the pass works on a track, so closing waits for it.
    working: Mutex<()>,
    /// Tracks asked for again since the pass started, whose download it leaves alone.
    withdrawn: Mutex<HashSet<String>>,
}

impl Gate {
    fn close(&self) {
        // set before waiting, so the pass cannot take another track while this waits
        self.0.closed.store(true, Ordering::SeqCst);
        drop(
            self.0
                .working
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// Keeps the pass from removing the download of track `id`, which was asked for again.
    fn withdraw(&self, id: &str) {
        self.0
            .withdrawn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned());
    }

    /// Starts a new pass with nothing withdrawn, since every track it checks is pending again.
    fn renew(&self) {
        self.0
            .withdrawn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn withdrawn(&self, id: &str) -> bool {
        self.0
            .withdrawn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }

    /// Runs `work` unless the gate has closed, and keeps it from closing until `work` is done.
    fn through<R>(&self, work: impl FnOnce() -> R) -> Option<R> {
        let _working = self
            .0
            .working
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (!self.0.closed.load(Ordering::SeqCst)).then(work)
    }

    fn is(&self, other: &Gate) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// What the release loop does on its next tick.
enum ReleaseStep {
    /// Nothing is left to release for this provider and stamp.
    End,
    /// Try again later, as while the vault is locked or a cancelled fetch still runs.
    Wait,
    /// Check these tracks on a blocking thread.
    Pass(Vec<String>, Arc<dyn music::Releases>),
}

/// The provider and verified saved owner. A live playback owner alone cannot
/// authorize changes to a replacement credential.
type CredentialGuard = (Arc<dyn music::MusicProvider>, Option<String>);

/// A sign-out can cover both the stored credential and a different live account.
/// Publish them together so a failed write cannot leave a partially armed sign-out.
pub(crate) async fn arm_accounts(
    database: Database,
    accounts: Vec<String>,
    credential: Option<CredentialGuard>,
    fence: impl FnOnce() + Send + 'static,
) -> Result<()> {
    arm_purge(
        database,
        PurgeScope::Musicat {
            accounts,
            sign_out: true,
        },
        credential,
        fence,
    )
    .await
}

/// Publication and retirement both require durable directory entries. Windows provides
/// write-through moves, while Unix syncs the containing directory after each rename.
fn rename_marker(from: &Path, to: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
        use windows::core::HSTRING;
        // SAFETY: both paths are owned, nul-terminated strings for this synchronous call.
        unsafe {
            MoveFileExW(
                &HSTRING::from(from),
                &HSTRING::from(to),
                MOVEFILE_WRITE_THROUGH,
            )?;
        }
    }
    #[cfg(not(windows))]
    fs::rename(from, to)?;
    Ok(())
}

fn move_marker(from: &Path, to: &Path) -> Result<()> {
    rename_marker(from, to)?;
    sync_journal(to.parent().context("missing journal directory")?)
}

fn sync_journal(_dir: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(_dir)?.sync_all()?;
    Ok(())
}

/// A completed marker can be discarded lazily. It must never look pending after a crash.
fn retire_marker(path: &Path) -> Result<()> {
    let retired = path.with_extension("done");
    if path.try_exists()? {
        move_marker(path, &retired)?;
    } else {
        // A prior rename could have succeeded while the directory sync failed.
        #[cfg(unix)]
        fs::File::open(path.parent().context("missing journal directory")?)?.sync_all()?;
    }
    let _ = fs::remove_file(retired);
    Ok(())
}

/// Publish before touching audio. Recovery can finish either phase without a running session.
async fn arm_purge(
    database: Database,
    scope: PurgeScope,
    credential: Option<CredentialGuard>,
    fence: impl FnOnce() + Send + 'static,
) -> Result<()> {
    let dir = database.download_purges();
    let durable = join(tokio::task::spawn_blocking(move || {
        publish_with_sync(
            &database,
            scope,
            Vault::shared().as_ref(),
            credential,
            fence,
            sync_journal,
        )
    }))
    .await?;
    if !durable {
        // A visible marker is committed. Keep the action pending until it is durable.
        retry_storage(move || sync_journal(&dir).is_ok()).await;
    }
    Ok(())
}

/// Only errors before publication reject the request. A false result requires a sync retry.
#[cfg(test)]
fn publish_purge(database: &Database, scope: PurgeScope) -> Result<bool> {
    publish_with_sync(database, scope, None, None, || {}, sync_journal)
}

/// Keep post-rename sync failure distinct from a rejected request.
fn publish_with_sync(
    database: &Database,
    scope: PurgeScope,
    vault: Option<&Arc<Vault>>,
    credential: Option<CredentialGuard>,
    fence: impl FnOnce(),
    sync: impl FnOnce(&Path) -> Result<()>,
) -> Result<bool> {
    if let PurgeScope::Musicat { accounts, .. } = &scope {
        anyhow::ensure!(
            !accounts.is_empty() && accounts.iter().all(|id| !id.is_empty()),
            "missing account for a download clear"
        );
    }
    let dir = database.download_purges();
    let audio = matches!(scope, PurgeScope::Musicat { .. } | PurgeScope::All);
    let extension = match audio {
        true => "audio",
        false => "json",
    };
    let path = dir
        .join(uuid::Uuid::new_v4().to_string())
        .with_extension(extension);
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    fs::File::open(dir.parent().context("missing journal parent")?)?.sync_all()?;
    // A guarded credential names this exact file until the atomic rename.
    // Never reuse staging names, even after a completed clear is retired.
    let file = tempfile::Builder::new().rand_bytes(32).tempfile_in(&dir)?;
    serde_json::to_writer(file.as_file(), &scope)?;
    file.as_file().sync_all()?;
    let mut staged = file.into_temp_path();
    let _publication = PUBLICATION.lock().unwrap_or_else(PoisonError::into_inner);
    sync_journal(&dir)?;
    if let Some((provider, owner)) = credential {
        let source = staged.to_path_buf();
        provider.publish_sign_out(
            owner.as_deref(),
            &mut staged,
            Box::new(|| rename_marker(&source, &path)),
        )?;
    } else {
        rename_marker(&staged, &path)?;
    }
    // No recovery worker can reach this marker until the old engine stops recording.
    fence();
    // A post-rename sync failure still leaves a replayable cache clear. Block successor
    // writes before any retry can release the sign-out, without waiting for folder removal.
    if let PurgeScope::Musicat { accounts, sign_out } = &scope
        && let Some(vault) = vault
    {
        vault.pause_audio(&path, music::MUSICAT_ACCOUNT, accounts, *sign_out);
    }
    let mut guard = fences();
    let state = guard.entry(dir).or_default();
    state.publications += 1;
    if matches!(scope, PurgeScope::All) {
        state.global_epoch += 1;
    }
    for provider in scope.providers() {
        *state.provider_epochs.entry(provider).or_default() += 1;
    }
    state.recovered = false;
    drop(guard);
    if let Err(error) = sync(&database.download_purges()) {
        log::warn!(
            "downloads: waiting for the published clear to sync: {}",
            music::trouble::log_category(&error)
        );
        return Ok(false);
    }
    Ok(true)
}

/// Only the audio phase can remove files. The durable rename prevents a later list retry
/// from clearing fresh audio after a successful handoff.
fn hand_off_marker(path: &Path, scope: &PurgeScope, vault: Option<&Arc<Vault>>) -> Result<PathBuf> {
    let vault = vault.context("vault is not available")?;
    let audio = path.with_extension("audio");
    if let PurgeScope::Musicat { accounts, sign_out } = scope {
        vault.pause_audio(&audio, music::MUSICAT_ACCOUNT, accounts, *sign_out);
    }
    sync_journal(path.parent().context("missing journal directory")?)?;
    let pinned = path.with_extension("pinned");
    let source = if path.extension().is_some_and(|ext| ext == "audio")
        && let PurgeScope::Musicat {
            accounts,
            sign_out: true,
        } = scope
    {
        for account in accounts {
            vault
                .shelf(music::MUSICAT_ACCOUNT)
                .for_account(account)
                .context("missing account for a cache clear")?
                .try_forget_cache()?;
        }
        // A failed download clear must never re-clear a successor session's cache.
        move_marker(path, &pinned)?;
        &pinned
    } else {
        path
    };
    // The durable pinned phase cannot replay cache removal, even on a later retry.
    vault.resume_caches(&audio);
    scope.hand_off_audio(vault)?;
    // Old downloads have detached or are owed before unlock. Even a failed marker
    // rename can no longer expose them, and list recovery still gates new downloads.
    vault.resume_downloads(&audio);
    Ok(source.to_owned())
}

/// Once the vault owns cleanup, only the downloads list needs to wait for this rename.
fn advance_list(source: PathBuf) -> Result<PathBuf> {
    let list = source.with_extension("json");
    move_marker(&source, &list)?;
    Ok(list)
}

/// Keep a single recovery worker per database, even when several accounts sign out in a row.
pub(crate) fn schedule_purges(io: &Io, database: Database) {
    let dir = database.download_purges();
    if std::mem::replace(&mut fences().entry(dir.clone()).or_default().retrying, true) {
        return;
    }
    drop(io.spawn(async move {
        retry_storage(move || {
            let _worker = download_io();
            if !run_pending(&database, None) {
                return false;
            }
            let mut guard = fences();
            let state = guard.entry(dir.clone()).or_default();
            // A new marker may have been published since run_pending scanned the directory.
            if !state.audio_ready(None) || !state.pending.is_empty() {
                return false;
            }
            state.retrying = false;
            true
        })
        .await;
    }));
}

/// Retry until the queue drains. Timers release the worker and all locks between passes.
async fn retry_storage(work: impl Fn() -> bool + Send + Sync + 'static) {
    let work = Arc::new(work);
    let mut delay = FIRST_RETRY;
    loop {
        let pass = work.clone();
        match tokio::task::spawn_blocking(move || pass()).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => log::warn!("downloads: storage worker failed: {error}"),
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(MAX_RETRY);
    }
}

/// Take a consistent snapshot of names and their publication generation. Only the
/// recovery worker moves audio markers, so it can read and process them after unlocking.
fn journal_snapshot(dir: &Path) -> Result<(u64, Vec<PathBuf>)> {
    let _publication = PUBLICATION.lock().unwrap_or_else(PoisonError::into_inner);
    let paths = match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let generation = fences().entry(dir.to_owned()).or_default().publications;
    Ok((generation, paths))
}

/// Before publishing the key, replay outstanding audio requests, including those
/// published during an earlier pass. List-only failures do not block unrelated audio.
pub(crate) fn recover_audio(database: &Database, vault: &Arc<Vault>) -> Result<()> {
    let _claim = RECOVERY.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = database.download_purges();
    loop {
        let (generation, paths) = journal_snapshot(&dir)?;
        for path in paths {
            if matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("audio" | "pinned")
            ) {
                let scope = serde_json::from_reader(fs::File::open(&path)?)?;
                let source = match hand_off_marker(&path, &scope, Some(vault)) {
                    Ok(source) => source,
                    Err(error)
                        if matches!(&scope, PurgeScope::Musicat { accounts, .. }
                        if !accounts.is_empty() && accounts.iter().all(|owner| !owner.is_empty())) =>
                    {
                        // hand_off_marker paused these exact shelves before attempting any I/O.
                        // The list worker retains the request and retries after unlock.
                        log::warn!(
                            "downloads: scoped audio clear still pending: {}",
                            music::trouble::log_category(&error)
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if let Err(error) = advance_list(source) {
                    log::warn!(
                        "downloads: list transition still pending: {}",
                        music::trouble::log_category(&error)
                    );
                }
            }
        }
        if fences()[&dir].publications == generation {
            return Ok(());
        }
    }
}

/// Merge requests left by an earlier process with any already armed in this run. A failed
/// scan blocks access and is retried, since the unread scope might cover the requested list.
fn recover(database: &Database, vault: Option<&Arc<Vault>>, provider: Option<&str>) -> Result<()> {
    let dir = database.download_purges();
    if fences()
        .get(&dir)
        .is_some_and(|state| state.audio_ready(provider))
    {
        return Ok(());
    }
    let _claim = RECOVERY.lock().unwrap_or_else(PoisonError::into_inner);
    let (generation, paths) = journal_snapshot(&dir)?;
    let mut found = HashMap::new();
    let mut blocked = Vec::new();
    for path in paths {
        let audio = match path.extension().and_then(|ext| ext.to_str()) {
            Some("audio" | "pinned") => true,
            Some("json") => false,
            _ => continue,
        };
        let scope = serde_json::from_reader(fs::File::open(&path)?)?;
        let path = match audio {
            true => match hand_off_marker(&path, &scope, vault).and_then(advance_list) {
                Ok(list) => list,
                Err(error) => {
                    log::warn!(
                        "downloads: audio cleanup still pending: {}",
                        music::trouble::log_category(&error)
                    );
                    blocked.push(scope);
                    continue;
                }
            },
            false => path,
        };
        found.insert(path, scope);
    }
    #[cfg(unix)]
    if dir.try_exists()? {
        fs::File::open(&dir)?.sync_all()?;
    }
    let mut guard = fences();
    let state = guard.entry(dir).or_default();
    state.pending.extend(found);
    state.blocked_audio = blocked;
    state.recovered = state.publications == generation;
    Ok(())
}

/// Called under the worker lock. Only acknowledge the exact requests that committed. Until the
/// marker is gone, replay is safe because no newer write to its scope can pass this gate.
fn run_pending(database: &Database, provider: Option<&str>) -> bool {
    let dir = database.download_purges();
    if let Err(error) = recover(database, Vault::shared().as_ref(), provider) {
        fences().entry(dir).or_default().recovered = false;
        log::warn!(
            "downloads: cannot recover pending clears: {}",
            music::trouble::log_category(&error)
        );
        return false;
    }
    let (pending, mut ready) = {
        let guard = fences();
        let state = &guard[&dir];
        (state.pending.clone(), state.audio_ready(provider))
    };
    for (path, scope) in pending {
        if provider.is_some_and(|provider| !scope.covers(provider)) {
            continue;
        }
        if !scope.run(database) {
            ready = false;
            continue;
        }
        if let Err(error) = retire_marker(&path) {
            log::warn!("downloads: cannot retire pending clear: {error}");
            ready = false;
            continue;
        }
        fences().get_mut(&dir).unwrap().pending.remove(&path);
    }
    ready
}

/// Checks each of `ids` on a blocking thread and answers the ones whose download is gone. One
/// still present is removed and checked again on the next pass, and one that cannot be told yet
/// or was asked for again since the pass started stays. It stops once `gate` closes or `current` says a purge has moved the stamp, and works
/// under the download lock so a purge waits for the track it is on.
fn release_pass(
    ids: Vec<String>,
    releases: &dyn music::Releases,
    gate: &Gate,
    current: impl Fn() -> bool,
) -> Vec<String> {
    let mut released = Vec::new();
    for id in ids {
        let _worker = download_io();
        let track = music::TrackId::Provider(id.clone());
        let Some(gone) = gate.through(|| {
            if gate.withdrawn(&id) {
                return Some(false);
            }
            current().then(|| match releases.present(&track) {
                Ok(false) => true,
                Ok(true) => {
                    // asked for again while the check ran
                    if !gate.withdrawn(&id) {
                        releases.discard(&track);
                    }
                    false
                }
                Err(_) => false,
            })
        }) else {
            break;
        };
        match gone {
            None => break,
            Some(true) => released.push(id),
            Some(false) => {}
        }
    }
    released
}

fn stamp_of(database: &Database, provider: &str) -> Stamp {
    fences()
        .get(&database.download_purges())
        .map_or_else(Stamp::default, |state| state.stamp(provider))
}

fn fences() -> MutexGuard<'static, HashMap<PathBuf, Fences>> {
    FENCES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn download_io() -> MutexGuard<'static, ()> {
    DOWNLOAD_IO.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a track is downloaded, for code with no handle on the [`Downloads`] entity.
pub fn downloaded(id: &str, cx: &App) -> bool {
    cx.try_global::<crate::Musicat>()
        .is_some_and(|musicat| musicat.downloads.read(cx).has(id))
}

/// Keep all library fields only for a provider that lists downloaded tracks. Other
/// downloads need no artwork URLs, provider metadata or account links to find lyrics.
fn kept_track(track: &Track, listed: bool) -> Track {
    if listed {
        return track.clone();
    }
    Track {
        id: track.id.clone(),
        name: track.name.clone(),
        artists: track.artists.clone(),
        album: track.album.clone(),
        duration: track.duration,
        ..Track::default()
    }
}

/// Whether a track can be downloaded at all. It has to play and be a song of the streaming
/// provider rather than a file on disk or a station.
fn downloadable(track: &Track) -> bool {
    track.playable && track.provider_id().is_some()
}

/// One track as written to or restored from the `downloads` table.
struct DownloadRow {
    id: String,
    single: bool,
    done: bool,
    added_at: i64,
    track: Option<Track>,
}

/// What was downloaded from one provider, as read back from disk.
struct Restored {
    releases: Vec<String>,
    tracks: Vec<DownloadRow>,
    sets: Vec<(Collection, ItemId, Set)>,
}

/// Removals since adoption override stale rows until the initial read finishes.
#[derive(Default)]
struct RemovedDuringRestore {
    tracks: HashSet<String>,
    sets: HashSet<(Collection, ItemId)>,
    /// Tracks whose last visible set went away before stored ownership was known.
    uncertain: HashSet<String>,
    /// The current read may predate a queued ownership decision.
    awaiting_commit: bool,
}

impl RemovedDuringRestore {
    /// Only SQLite can confirm the last stored owner went away. An unreadable set
    /// may still own a song even if it is missing from the visible playlists.
    fn unowned(
        &self,
        tracks: &HashMap<String, Entry>,
        held: &HashSet<String>,
        confirmed: &HashSet<String>,
    ) -> Vec<String> {
        self.uncertain
            .intersection(confirmed)
            .filter(|id| !held.contains(*id) && !tracks.get(*id).is_some_and(|entry| entry.single))
            .cloned()
            .collect()
    }

    fn filter(&self, restored: &mut Restored) {
        restored.tracks.retain(|row| !self.tracks.contains(&row.id));
        restored.sets.retain_mut(|(kind, id, set)| {
            if self.sets.contains(&(*kind, id.clone())) {
                return false;
            }
            if set.tracks.is_empty() {
                return true;
            }
            set.tracks.retain(|track| {
                !track
                    .provider_id()
                    .is_some_and(|id| self.tracks.contains(id))
            });
            !set.tracks.is_empty()
        });
    }
}

/// One edit of the downloads list, run against the store on a blocking thread.
type Edit = Box<dyn FnMut(&Store) -> Result<()> + Send>;

/// A store result belongs only to the account and purge epoch that submitted it.
struct WriteNotice {
    provider: Arc<str>,
    stamp: Stamp,
    outcome: WriteOutcome,
}

enum WriteOutcome {
    Retrying,
    Committed {
        ticket: Arc<()>,
        candidates: Vec<String>,
        confirmed: HashSet<String>,
    },
}

/// A renewed download can be removed again before the first write reports success.
/// Only the latest removal is allowed to consume the track's pending decision.
fn take_release(pending: &mut HashMap<String, Arc<()>>, id: &str, ticket: &Arc<()>) -> bool {
    if !pending
        .get(id)
        .is_some_and(|current| Arc::ptr_eq(current, ticket))
    {
        return false;
    }
    pending.remove(id);
    true
}

/// One queued write for a specific provider scope and purge epoch.
struct QueuedEdit {
    provider: Arc<str>,
    stamp: Stamp,
    edit: Edit,
}

#[derive(Clone)]
struct Store {
    database: Database,
    /// The edits not yet written, run one at a time in the order they were asked for.
    writes: Arc<Mutex<Writes>>,
}

/// The edits waiting to be written, and whether a thread is already writing them.
#[derive(Default)]
struct Writes {
    edits: VecDeque<QueuedEdit>,
    draining: bool,
}

impl Store {
    /// Queues one edit and returns `true` when the caller should spawn a drain pass.
    fn enqueue_write(&self, provider: Arc<str>, stamp: Stamp, edit: Edit) -> bool {
        let mut writes = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        writes.edits.push_back(QueuedEdit {
            provider,
            stamp,
            edit,
        });
        if writes.draining {
            return false;
        }
        writes.draining = true;
        true
    }

    /// Runs one pass over queued edits. Stale edits whose provider stamp advanced due to a purge
    /// are discarded to preserve account boundaries. Edits blocked by a transient purge failure
    /// stay queued in FIFO order for their provider while unrelated providers still drain. Keep
    /// ownership of the queue until it is empty so concurrent enqueues never start a second drain.
    fn drain_once(&self) -> bool {
        let mut deferred = VecDeque::new();
        let mut blocked: HashSet<Arc<str>> = HashSet::new();
        loop {
            let mut queued = {
                let mut writes = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(queued) = writes.edits.pop_front() {
                    queued
                } else {
                    let deferred_any = !deferred.is_empty();
                    while let Some(queued) = deferred.pop_back() {
                        writes.edits.push_front(queued);
                    }
                    if !deferred_any {
                        writes.draining = false;
                    }
                    return deferred_any;
                }
            };
            if blocked.contains(&queued.provider) {
                deferred.push_back(queued);
                continue;
            }
            let _worker = download_io();
            if stamp_of(&self.database, &queued.provider) != queued.stamp {
                continue;
            }
            if !run_pending(&self.database, Some(&queued.provider)) {
                blocked.insert(queued.provider.clone());
                deferred.push_back(queued);
                continue;
            }
            // A second sign-out may have joined the snapshot after the first stamp check.
            if stamp_of(&self.database, &queued.provider) != queued.stamp {
                continue;
            }
            if let Err(error) = (queued.edit)(self) {
                log::warn!(
                    "downloads: cannot save the list, retrying: {}",
                    music::trouble::log_category(&error)
                );
                blocked.insert(queued.provider.clone());
                deferred.push_back(queued);
            }
        }
    }

    fn open(&self) -> Result<Connection> {
        self.database
            .open()
            .context("cannot open the downloads list")
    }

    fn restore(&self, provider: &str) -> Result<Restored> {
        let _worker = download_io();
        if !run_pending(&self.database, Some(provider)) {
            anyhow::bail!("pending purge for {provider} has not completed");
        }
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT track_id, single, done, added_at, track
             FROM downloads
             WHERE provider = ?
             ORDER BY added_at, rowid",
        )?;
        let tracks = statement
            .query_map(params![provider], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?
            .filter_map(|row| {
                let (id, single, done, added_at, value) = row.ok()?;
                let track = value.and_then(|value| {
                    serde_json::from_str::<Track>(&value)
                        .inspect_err(|error| {
                            log::warn!(
                                "downloads: cannot restore download track: {:?} at line {} column {}", error.classify(), error.line(), error.column()
                            );
                        })
                        .ok()
                        .filter(|track| track.provider_id() == Some(id.as_str()))
                });
                Some(DownloadRow {
                    id,
                    single,
                    done,
                    added_at,
                    track,
                })
            })
            .collect();
        let mut statement = connection.prepare(
            "SELECT kind, set_id, value FROM downloaded_sets WHERE provider = ? ORDER BY added_at, rowid",
        )?;
        let sets = statement
            .query_map(params![provider], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .filter_map(|row| {
                let (kind, id, value) = row.ok()?;
                let kind = match kind.as_str() {
                    "album" => Collection::Album,
                    "playlist" => Collection::Playlist,
                    _ => return None,
                };
                let set = serde_json::from_str::<Set>(&value)
                    .inspect_err(|error| {
                        log::warn!(
                            "downloads: cannot restore download set: {:?} at line {} column {}",
                            error.classify(),
                            error.line(),
                            error.column()
                        );
                    })
                    .ok()?;
                Some((kind, ItemId::provider(id), set))
            })
            .collect();
        let releases = connection
            .prepare("SELECT track_id FROM pending_download_releases WHERE provider = ?")?
            .query_map([provider], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Restored {
            tracks,
            sets,
            releases,
        })
    }

    /// Seed pending entries in storage tests.
    #[cfg(test)]
    fn enlist(&self, provider: &str, rows: &[(String, bool, Option<Track>)]) -> Result<()> {
        let added_at = now();
        let rows: Vec<_> = rows
            .iter()
            .cloned()
            .map(|(id, single, track)| DownloadRow {
                id,
                single,
                track,
                added_at,
                done: false,
            })
            .collect();
        self.save_tracks(provider, &rows)
    }

    /// Preserve completion whether the retained entry or the database observed it first.
    fn save_tracks(&self, provider: &str, rows: &[DownloadRow]) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection.transaction()?;
        Self::write_tracks(&transaction, provider, rows)?;
        transaction.commit()?;
        Ok(())
    }

    fn write_tracks(
        transaction: &rusqlite::Transaction<'_>,
        provider: &str,
        rows: &[DownloadRow],
    ) -> Result<()> {
        for DownloadRow {
            id,
            single,
            done,
            added_at,
            track,
        } in rows
        {
            let track = track
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .context("cannot encode downloaded track metadata")?;
            transaction.execute(
                "DELETE FROM pending_download_releases WHERE provider = ? AND track_id = ?",
                params![provider, id],
            )?;
            transaction.execute(
                "INSERT INTO downloads (provider, track_id, single, done, added_at, track)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (provider, track_id)
                 DO UPDATE SET
                     single = single OR excluded.single,
                     done = done OR excluded.done,
                     track = COALESCE(excluded.track, downloads.track)",
                params![provider, id, single, done, added_at, track],
            )?;
        }
        Ok(())
    }

    fn done(&self, provider: &str, id: &str, track: Option<&Track>) -> Result<()> {
        let track = track
            .map(serde_json::to_string)
            .transpose()
            .context("cannot encode downloaded track metadata")?;
        self.open()?.execute(
            "UPDATE downloads
             SET done = 1, track = COALESCE(?3, track)
             WHERE provider = ?1 AND track_id = ?2",
            params![provider, id, track],
        )?;
        Ok(())
    }

    /// Fill only a missing listing. A concurrent correction or removal wins.
    fn learn_track(&self, provider: &str, id: &str, track: &Track) -> Result<()> {
        self.open()?.execute(
            "UPDATE downloads SET track = ?3
             WHERE provider = ?1 AND track_id = ?2 AND done = 1 AND track IS NULL",
            params![provider, id, serde_json::to_string(track)?],
        )?;
        Ok(())
    }

    /// Keeps a lyrics copy on the completed row of `id`, and never adds a row.
    fn save_lyrics(&self, provider: &str, id: &str, lyrics: &str) -> Result<bool> {
        let written = self.open()?.execute(
            "UPDATE downloads SET lyrics = ?3
             WHERE provider = ?1 AND track_id = ?2 AND done = 1",
            params![provider, id, lyrics],
        )?;
        Ok(written == 1)
    }

    /// The lyrics copy kept on the completed row of `id`, if any. A copy over the size limit
    /// reads as none rather than being loaded.
    fn read_lyrics(&self, provider: &str, id: &str) -> Result<Option<String>> {
        let row = self
            .open()?
            .query_row(
                "SELECT length(CAST(lyrics AS BLOB)),
                        CASE WHEN length(CAST(lyrics AS BLOB)) <= ?3 THEN lyrics END
                 FROM downloads
                 WHERE provider = ?1 AND track_id = ?2 AND done = 1",
                params![provider, id, LYRICS_LIMIT as i64],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?;
        let Some((size, lyrics)) = row else {
            return Ok(None);
        };
        if size.is_some() && lyrics.is_none() {
            log::warn!("downloads: kept lyrics copy is too large to read");
        }
        Ok(lyrics)
    }

    fn unpin(&self, provider: &str, ids: &[String]) -> Result<()> {
        let connection = self.open()?;
        for id in ids {
            connection.execute(
                "UPDATE downloads SET single = 0 WHERE provider = ? AND track_id = ?",
                params![provider, id],
            )?;
        }
        Ok(())
    }

    fn acknowledge_releases(&self, provider: &str, ids: &[String]) -> Result<()> {
        let connection = self.open()?;
        for id in ids {
            connection.execute(
                "DELETE FROM pending_download_releases WHERE provider = ? AND track_id = ?",
                params![provider, id],
            )?;
        }
        Ok(())
    }

    fn forget(&self, provider: &str, ids: &[String]) -> Result<()> {
        let connection = self.open()?;
        for id in ids {
            connection.execute(
                "DELETE FROM downloads WHERE provider = ? AND track_id = ?",
                params![provider, id],
            )?;
        }
        Ok(())
    }

    fn keep_set(&self, provider: &str, kind: Collection, id: &str, set: &Set) -> Result<()> {
        self.change_set(provider, kind, id, Some(set), &[])
    }

    fn forget_set(&self, provider: &str, kind: Collection, id: &str) -> Result<()> {
        self.change_set(provider, kind, id, None, &[])
    }

    /// Commit membership and ownership together. A restart before the UI finishes restoring
    /// must not requeue tracks that lost their last owner when this set changed.
    fn change_set(
        &self,
        provider: &str,
        kind: Collection,
        id: &str,
        set: Option<&Set>,
        released: &[String],
    ) -> Result<()> {
        self.commit_set(provider, kind, id, set, released, &[])
            .map(drop)
    }

    /// Publish the new set, track rows and audio release decisions in one transaction.
    fn commit_set(
        &self,
        provider: &str,
        kind: Collection,
        id: &str,
        set: Option<&Set>,
        released: &[String],
        tracks: &[DownloadRow],
    ) -> Result<HashSet<String>> {
        let mut connection = self.open()?;
        let tx = connection.transaction()?;
        let mut confirmed = HashSet::new();
        if let Some(set) = set {
            tx.execute(
                "INSERT OR REPLACE INTO downloaded_sets (provider, kind, set_id, value, added_at)
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    provider,
                    kind_name(kind),
                    id,
                    serde_json::to_string(set)?,
                    now()
                ],
            )?;
        } else {
            tx.execute(
                "DELETE FROM downloaded_sets WHERE provider = ? AND kind = ? AND set_id = ?",
                params![provider, kind_name(kind), id],
            )?;
        }
        if !released.is_empty() {
            let mut candidates: HashSet<&str> = released.iter().map(String::as_str).collect();
            let mut sets = tx.prepare("SELECT value FROM downloaded_sets WHERE provider = ?")?;
            let mut rows = sets.query([provider])?;
            while !candidates.is_empty()
                && let Some(row) = rows.next()?
            {
                let value: String = row.get(0)?;
                let Ok(other) = serde_json::from_str::<Set>(&value) else {
                    // Membership is unknown. Keep the tracks rather than deleting another owner's files.
                    candidates.clear();
                    break;
                };
                for track in other.tracks {
                    if let Some(id) = track.provider_id() {
                        candidates.remove(id);
                    }
                }
            }
            let mut remove = tx.prepare(
                "DELETE FROM downloads WHERE provider = ? AND track_id = ? AND single = 0",
            )?;
            for track in candidates {
                if remove.execute(params![provider, track])? != 0 {
                    confirmed.insert(track.to_owned());
                    tx.execute(
                        "INSERT OR IGNORE INTO pending_download_releases (provider, track_id) VALUES (?, ?)",
                        params![provider, track],
                    )?;
                }
            }
        }
        Self::write_tracks(&tx, provider, tracks)?;
        tx.commit()?;
        Ok(confirmed)
    }
}

fn kind_name(kind: Collection) -> &'static str {
    match kind {
        Collection::Album => "album",
        Collection::Playlist => "playlist",
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// How long the queue rests after `refusals` refusals in a row.
fn rest(refusals: u32) -> Duration {
    FIRST_REST
        .saturating_mul(1 << refusals.saturating_sub(1).min(8))
        .min(LONGEST_REST)
}

/// Lists a playlist with every page of its tracks.
async fn list_whole(catalog: &CatalogSource, id: &str) -> Result<PlaylistDetail> {
    let mut detail = Arc::unwrap_or_clone(catalog.playlist(id).await?);
    let mut next = detail.continuation.take();
    while let Some(continuation) = next {
        let (tracks, more) = catalog.playlist_continuation(&continuation).await?;
        detail.tracks.extend(tracks);
        next = more;
    }
    Ok(detail)
}

/// Whether two copies of a set would be kept the same, which spares a sync that found
/// nothing new the write.
/// Whether a fresh listing holds what the kept set already stores. A playlist's revision is never
/// stored, so it is left out of the comparison.
fn same(kept: &Set, fresh: &Set) -> bool {
    let head = match (&kept.head, &fresh.head) {
        (Head::Album(kept), Head::Album(fresh)) => kept == fresh,
        (Head::Playlist(kept), Head::Playlist(fresh)) => {
            let kept = Playlist {
                revision: fresh.revision.clone(),
                ..kept.clone()
            };
            kept == *fresh
        }
        _ => false,
    };
    head && kept.tracks == fresh.tracks
}

fn album_set(detail: AlbumDetail) -> (ItemId, Set) {
    let id = detail.album.id.clone();
    let set = Set {
        head: Head::Album(detail.album),
        tracks: detail.tracks,
    };
    (id, set)
}

fn playlist_set(detail: PlaylistDetail) -> (ItemId, Set) {
    let id = detail.playlist.id.clone();
    let set = Set {
        head: Head::Playlist(detail.playlist),
        tracks: detail.tracks,
    };
    (id, set)
}

/// Picks the next owed playlist that is still downloaded and not currently being fetched.
/// Playlists no longer in `sets` are dropped; playlists currently in `fetching` stay at the back
/// of `owed` so their refresh runs once the ongoing listing finishes, without spinning when every
/// owed playlist is still being fetched.
fn take_next_owed<T>(
    owed: &mut VecDeque<ItemId>,
    sets: &HashMap<(Collection, ItemId), Set>,
    fetching: &HashMap<ItemId, T>,
) -> Option<ItemId> {
    let mut remaining = owed.len();
    while remaining > 0 {
        remaining -= 1;
        let Some(id) = owed.pop_front() else {
            break;
        };
        if !sets.contains_key(&(Collection::Playlist, id.clone())) {
            continue;
        }
        if fetching.contains_key(&id) {
            owed.push_back(id);
            continue;
        }
        return Some(id);
    }
    None
}

/// Finds a track by provider id inside any downloaded album or playlist set.
fn find_in_sets(sets: &HashMap<(Collection, ItemId), Set>, id: &str) -> Option<Track> {
    sets.values()
        .flat_map(|set| set.tracks.iter())
        .find(|track| track.provider_id() == Some(id))
        .cloned()
}

/// Removes the download lists of the providers Musicat no longer has: their tracks, the
/// releases still owed and their downloaded albums and playlists. A list is named by its
/// provider's slug, alone or before a `/` and the account, so a Musicat account's or a
/// remaining provider's list is never matched. Answers how many rows went.
pub(crate) fn forget_retired(database: &Database) -> Result<usize> {
    const TABLES: [&str; 3] = ["downloads", "pending_download_releases", "downloaded_sets"];
    let mut connection = database.open().context("cannot open the downloads list")?;
    // Read outside a transaction, so a launch with nothing retired never asks for the write lock.
    let mut retired = Vec::new();
    for table in TABLES {
        let owners = connection
            .prepare(&format!("SELECT DISTINCT provider FROM {table}"))?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        retired.extend(
            owners
                .into_iter()
                .filter(|owner| {
                    let slug = owner
                        .split_once('/')
                        .map_or(owner.as_str(), |(slug, _)| slug);
                    music::retired::is_retired(slug)
                })
                .map(|owner| (table, owner)),
        );
    }
    if retired.is_empty() {
        return Ok(0);
    }
    // An immediate transaction waits out the busy timeout for the write lock, where a deferred
    // one that read first fails at once while another writer holds it.
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut gone = 0;
    for (table, owner) in retired {
        gone += transaction.execute(
            &format!("DELETE FROM {table} WHERE provider = ?"),
            params![owner],
        )?;
    }
    transaction.commit()?;
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use music::TrackId;

    use super::*;

    fn test_store() -> (tempfile::TempDir, Database, Store) {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let store = Store {
            database: database.clone(),
            writes: Arc::default(),
        };
        (dir, database, store)
    }

    fn forget_provider(database: Database, provider: String) -> impl FnOnce() {
        publish_purge(&database, PurgeScope::Provider(provider)).unwrap();
        move || {
            let _worker = download_io();
            run_pending(&database, None);
        }
    }

    #[test]
    fn playlist_restore_preserves_a_pin_unless_explicitly_removed() {
        let mut entry = Entry {
            single: false,
            unpinned: false,
            done: false,
            added_at: 0,
            order: 0,
            track: None,
            listed: false,
            membership: Membership::default(),
        };
        entry.merge_restored(true, true, None);
        assert!(entry.single && entry.done);
        entry.single = false;
        entry.unpinned = true;
        entry.merge_restored(true, false, None);
        assert!(!entry.single && entry.done);
    }

    #[test]
    fn post_rename_sync_failure_fences_the_visible_clear_until_retry() {
        let (_dir, db, store) = test_store();
        store
            .enlist("owner", &[("old".into(), true, None)])
            .unwrap();
        let before = stamp_of(&db, "owner");
        let durable = publish_with_sync(
            &db,
            PurgeScope::Provider("owner".into()),
            None,
            None,
            || {},
            |_| anyhow::bail!("injected directory sync failure"),
        )
        .unwrap();
        assert!(!durable);
        assert_ne!(stamp_of(&db, "owner"), before);
        assert!(!fences()[&db.download_purges()].recovered);
        assert!(store.restore("owner").unwrap().tracks.is_empty());
        assert_eq!(fs::read_dir(db.download_purges()).unwrap().count(), 0);
    }

    #[test]
    fn publishing_during_a_claimed_snapshot_requires_another_pass() {
        let (_dir, db, _) = test_store();
        let dir = db.download_purges();
        let _claim = RECOVERY.lock().unwrap_or_else(PoisonError::into_inner);
        let (generation, snapshot) = journal_snapshot(&dir).unwrap();
        assert!(snapshot.is_empty());
        publish_purge(&db, PurgeScope::Provider("later".into())).unwrap();
        let guard = fences();
        assert_ne!(guard[&dir].publications, generation);
        assert!(!guard[&dir].audio_ready(Some("later")));
    }

    #[test]
    fn remove_all_hides_only_the_owners_downloads_before_the_worker_starts() {
        let (dir, db, _) = test_store();
        let vault = Arc::new(Vault::new(
            dir.path().join("cache"),
            dir.path().join("pinned"),
            0,
        ));
        let owner = vault.shelf(music::MUSICAT_ACCOUNT).within("owner");
        let other = vault.shelf(music::MUSICAT_ACCOUNT).within("other");
        assert!(owner.may_hold("track"));
        publish_with_sync(
            &db,
            PurgeScope::Musicat {
                accounts: vec!["owner".into()],
                sign_out: false,
            },
            Some(&vault),
            None,
            || {},
            sync_journal,
        )
        .unwrap();
        assert!(!owner.may_hold("track"));
        assert!(!owner.cache_paused());
        assert!(other.may_hold("track"));
        recover_audio(&db, &vault).unwrap();
        assert!(owner.may_hold("track"));
    }

    #[test]
    fn publication_pauses_caching_even_when_sync_needs_a_retry_and_leaves_io_to_recovery() {
        for fail in [true, false] {
            let (dir, db, _) = test_store();
            let cache = dir.path().join("cache");
            let vault = Arc::new(Vault::new(cache.clone(), dir.path().join("pinned"), 0));
            let shelf = vault.shelf(music::MUSICAT_ACCOUNT).within("owner");
            let durable = publish_with_sync(
                &db,
                PurgeScope::Musicat {
                    accounts: vec!["owner".into()],
                    sign_out: true,
                },
                Some(&vault),
                None,
                || {},
                |_| {
                    assert!(shelf.cache_paused());
                    anyhow::ensure!(!fail, "injected directory sync failure");
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(durable, !fail);
            assert!(shelf.cache_paused());
            assert!(!cache.exists());
            recover_audio(&db, &vault).unwrap();
            assert!(!shelf.cache_paused());
            assert!(cache.exists());
        }
    }

    async fn assert_rejected_without_fencing(db: &Database, owners: Vec<String>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fenced = Arc::new(AtomicBool::new(false));
        let flag = fenced.clone();
        let result = arm_accounts(db.clone(), owners, None, move || {
            flag.store(true, Ordering::Release)
        })
        .await;
        assert!(result.is_err());
        assert!(!fenced.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn invalid_account_cannot_publish_a_partial_sign_out() {
        let (_dir, db, _) = test_store();
        assert_rejected_without_fencing(&db, vec!["owner".into(), String::new()]).await;
        assert!(!db.download_purges().exists());
    }

    #[tokio::test]
    async fn journal_failure_leaves_the_current_account_writable() {
        let (_dir, db, store) = test_store();
        fs::write(db.download_purges(), b"blocked").unwrap();
        assert_rejected_without_fencing(&db, vec!["owner".into()]).await;
        assert_eq!(stamp_of(&db, "owner"), Stamp::default());
        assert!(fences().get(&db.download_purges()).is_none());
        fs::remove_file(db.download_purges()).unwrap();
        store
            .enlist("owner", &[("track".into(), true, None)])
            .unwrap();
        assert_eq!(store.restore("owner").unwrap().tracks.len(), 1);
    }

    #[test]
    fn a_failed_list_rename_after_handoff_allows_unlock_but_keeps_the_request() {
        let (dir, db, _) = test_store();
        let vault = Arc::new(Vault::new(
            dir.path().join("cache"),
            dir.path().join("pinned"),
            0,
        ));
        let scope = PurgeScope::Musicat {
            accounts: vec!["owner".into()],
            sign_out: true,
        };
        fs::create_dir_all(db.download_purges()).unwrap();
        let marker = db.download_purges().join("logout.pinned");
        let list = marker.with_extension("json");
        fs::write(&marker, serde_json::to_vec(&scope).unwrap()).unwrap();
        fs::create_dir(&list).unwrap();
        recover_audio(&db, &vault).unwrap();
        assert!(marker.exists());
        assert!(vault.unlock(&Vault::new_master().unwrap()));
        fs::remove_dir(&list).unwrap();
        recover_audio(&db, &vault).unwrap();
        assert!(list.is_file());
    }

    #[test]
    fn a_pinned_retry_does_not_repeat_the_sign_out_cache_clear() {
        let (dir, db, _) = test_store();
        let pinned = dir.path().join("pinned");
        let cache = dir.path().join("cache");
        let vault = Arc::new(Vault::new(cache.clone(), pinned.clone(), 0));
        fs::write(&pinned, b"blocked").unwrap();
        let scope = PurgeScope::Musicat {
            accounts: vec!["owner".into()],
            sign_out: true,
        };
        fs::create_dir_all(db.download_purges()).unwrap();
        let marker = db.download_purges().join("logout.audio");
        fs::write(&marker, serde_json::to_vec(&scope).unwrap()).unwrap();
        recover_audio(&db, &vault).unwrap();
        assert!(
            !vault
                .shelf(music::MUSICAT_ACCOUNT)
                .within("owner")
                .may_hold("track")
        );
        assert!(
            vault
                .shelf(music::MUSICAT_ACCOUNT)
                .within("other")
                .may_hold("track")
        );
        assert!(marker.with_extension("pinned").exists());
        let record = fs::read_dir(cache).unwrap().next().unwrap().unwrap().path();
        let before = fs::read(&record).unwrap();
        fs::remove_file(pinned).unwrap();
        recover_audio(&db, &vault).unwrap();
        assert_eq!(fs::read(record).unwrap(), before);
        assert!(marker.with_extension("json").exists());
    }

    /// Simulate interruption after publication, then again after handing a locked vault
    /// its clear. A failed handoff must not advance the journal or remove another list.
    #[test]
    fn interrupted_clear_recovers_audio_before_retiring_the_list() {
        let (dir, db, store) = test_store();
        let owner = format!("{}/a", music::MUSICAT_ACCOUNT);
        for list in [&*owner, "youtube"] {
            store.enlist(list, &[("old".into(), true, None)]).unwrap();
        }
        let scope = PurgeScope::Musicat {
            accounts: vec!["a".into()],
            sign_out: false,
        };
        fs::create_dir_all(db.download_purges()).unwrap();
        let intent = db.download_purges().join("interrupted.audio");
        fs::write(&intent, serde_json::to_vec(&scope).unwrap()).unwrap();
        let pinned = dir.path().join("pinned");
        let vault = Arc::new(Vault::new(dir.path().join("cache"), pinned.clone(), 0));
        fs::write(&pinned, b"unavailable").unwrap();
        recover_audio(&db, &vault).unwrap();
        assert!(
            !vault
                .shelf(music::MUSICAT_ACCOUNT)
                .within("a")
                .may_hold("track")
        );
        assert!(intent.exists());
        {
            let _worker = download_io();
            recover(&db, Some(&vault), None).unwrap();
            let guard = fences();
            let state = &guard[&db.download_purges()];
            assert!(!state.audio_ready(None));
            assert!(!state.audio_ready(Some(&owner)));
            assert!(state.audio_ready(Some("youtube")));
        }
        assert_eq!(store.restore("youtube").unwrap().tracks.len(), 1);
        assert!(store.enqueue_write(
            "youtube".into(),
            Stamp::default(),
            Box::new(|store| { store.enlist("youtube", &[("new".into(), true, None)]) })
        ));
        assert!(!store.drain_once());
        assert_eq!(store.restore("youtube").unwrap().tracks.len(), 2);
        fs::remove_file(&pinned).unwrap();
        recover_audio(&db, &vault).unwrap();
        assert!(!intent.exists());
        assert!(intent.with_extension("json").exists());
        assert_eq!(fs::read_dir(&pinned).unwrap().count(), 1);
        let master = Vault::new_master().unwrap();
        assert!(vault.unlock(&master));
        assert_eq!(fs::read_dir(&pinned).unwrap().count(), 0);
        let relocked = Arc::new(Vault::new(dir.path().join("cache"), pinned.clone(), 0));
        recover_audio(&db, &relocked).unwrap();
        assert_eq!(fs::read_dir(&pinned).unwrap().count(), 0);
        assert!(store.restore(&owner).unwrap().tracks.is_empty());
        assert_eq!(store.restore("youtube").unwrap().tracks.len(), 2);
        assert!(!intent.with_extension("json").exists());
    }

    /// Clearing can finish without another sign-in or edit after the database becomes writable.
    #[tokio::test]
    async fn recovery_retries_without_a_new_request() {
        let (_dir, db, store) = test_store();
        for owner in ["a", "b", "untouched"] {
            store.enlist(owner, &[("old".into(), true, None)]).unwrap();
        }
        let connection = db.open().unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_once BEFORE DELETE ON downloads
            BEGIN SELECT RAISE(ABORT, 'busy'); END;",
            )
            .unwrap();
        publish_purge(&db, PurgeScope::Providers(vec!["a".into(), "b".into()])).unwrap();
        fences().remove(&db.download_purges());
        let (sent, mut attempted) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(retry_storage(move || {
            let _worker = download_io();
            let done = run_pending(&db, None);
            sent.send(done).unwrap();
            done
        }));
        assert_eq!(attempted.recv().await, Some(false));
        connection.execute_batch("DROP TRIGGER fail_once;").unwrap();
        tokio::time::timeout(Duration::from_secs(10), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(store.restore("a").unwrap().tracks.is_empty());
        assert!(store.restore("b").unwrap().tracks.is_empty());
        assert_eq!(store.restore("untouched").unwrap().tracks.len(), 1);
    }

    fn sample_track(id: &str, name: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: name.to_owned(),
            playable: true,
            artists: "Artist".into(),
            album: "Album".into(),
            duration: Duration::from_secs(180),
            ..Track::default()
        }
    }

    /// Completed Musicat track metadata restores under its own account scope, keeps pending rows
    /// distinct, and leaves other accounts and non-Musicat providers isolated.
    #[test]
    fn persisted_track_metadata_is_scoped_per_account() {
        let (_dir, _db, store) = test_store();
        let t1 = sample_track("t1", "Standalone One");
        let t2 = sample_track("t2", "Pending Two");
        let t3 = sample_track("t3", "Other Account");

        store
            .enlist(
                "musicat/test-scope-a",
                &[
                    ("t1".to_owned(), true, Some(t1.clone())),
                    ("t2".to_owned(), true, Some(t2)),
                ],
            )
            .unwrap();
        store.done("musicat/test-scope-a", "t1", Some(&t1)).unwrap();

        store
            .enlist(
                "musicat/test-scope-b",
                &[("t3".to_owned(), true, Some(t3.clone()))],
            )
            .unwrap();
        store.done("musicat/test-scope-b", "t3", Some(&t3)).unwrap();

        store
            .enlist("spotify/test-scope", &[("s1".to_owned(), true, None)])
            .unwrap();
        store.done("spotify/test-scope", "s1", None).unwrap();

        let restored_a = store.restore("musicat/test-scope-a").unwrap();
        assert_eq!(restored_a.tracks.len(), 2);
        let row_t1 = restored_a.tracks.iter().find(|row| row.id == "t1").unwrap();
        assert!(row_t1.done);
        assert!(row_t1.single);
        assert_eq!(row_t1.track.as_ref(), Some(&t1));
        let row_t2 = restored_a.tracks.iter().find(|row| row.id == "t2").unwrap();
        assert!(!row_t2.done);

        let restored_b = store.restore("musicat/test-scope-b").unwrap();
        assert_eq!(restored_b.tracks.len(), 1);
        assert_eq!(restored_b.tracks[0].track.as_ref(), Some(&t3));

        let restored_spotify = store.restore("spotify/test-scope").unwrap();
        assert_eq!(restored_spotify.tracks.len(), 1);
        assert!(restored_spotify.tracks[0].done);
        assert!(restored_spotify.tracks[0].track.is_none());
    }

    /// Removing a download deletes its metadata, and purging one Musicat account on sign-out or
    /// Clear Downloads wipes only that account's rows while preserving other accounts.
    #[test]
    fn removing_download_and_purging_account_clear_metadata() {
        let (_dir, db, store) = test_store();
        let t1 = sample_track("t1", "Track One");
        let t2 = sample_track("t2", "Track Two");
        let t3 = sample_track("t3", "Other Account");

        store
            .enlist(
                "musicat/test-clean-a",
                &[
                    ("t1".to_owned(), true, Some(t1.clone())),
                    ("t2".to_owned(), true, Some(t2.clone())),
                ],
            )
            .unwrap();
        store.done("musicat/test-clean-a", "t1", Some(&t1)).unwrap();
        store.done("musicat/test-clean-a", "t2", Some(&t2)).unwrap();

        store
            .enlist(
                "musicat/test-clean-b",
                &[("t3".to_owned(), true, Some(t3.clone()))],
            )
            .unwrap();
        store.done("musicat/test-clean-b", "t3", Some(&t3)).unwrap();

        store
            .forget("musicat/test-clean-a", &["t1".to_owned()])
            .unwrap();
        let after_forget = store.restore("musicat/test-clean-a").unwrap();
        assert_eq!(after_forget.tracks.len(), 1);
        assert_eq!(after_forget.tracks[0].id, "t2");

        forget_provider(db, "musicat/test-clean-a".to_owned())();
        assert!(
            store
                .restore("musicat/test-clean-a")
                .unwrap()
                .tracks
                .is_empty()
        );
        let kept_b = store.restore("musicat/test-clean-b").unwrap();
        assert_eq!(kept_b.tracks.len(), 1);
        assert_eq!(kept_b.tracks[0].track.as_ref(), Some(&t3));
    }

    /// A sign-out purge advances the provider stamp immediately and drains before any subsequent
    /// restore reads from SQLite.
    #[test]
    fn fenced_purge_advances_stamp_and_runs_before_restore() {
        let (_dir, db, store) = test_store();
        let provider = "musicat/test-fence-a";
        let before = stamp_of(&store.database, provider);
        let t1 = sample_track("t1", "Fenced Track");

        store
            .enlist(provider, &[("t1".to_owned(), true, Some(t1.clone()))])
            .unwrap();
        store.done(provider, "t1", Some(&t1)).unwrap();

        let purge = forget_provider(db, provider.to_owned());
        assert_ne!(stamp_of(&store.database, provider), before);
        assert!(store.restore(provider).unwrap().tracks.is_empty());
        purge();
    }

    /// A process can exit between arming a clear and scheduling its worker. Recovery must run
    /// before the first new write, even if the account was never restored.
    #[test]
    fn restart_replays_only_the_requested_clear_before_writing() {
        let (dir, db, store) = test_store();
        let owner = "musicat/a";
        for provider in [owner, "musicat/b", "youtube"] {
            store
                .enlist(provider, &[("old".into(), true, None)])
                .unwrap();
        }
        drop(forget_provider(db.clone(), owner.into()));
        fences().remove(&db.download_purges());
        drop(store);
        let reopened = Store {
            database: Database::at(dir.path().join("state.sqlite")),
            writes: Arc::default(),
        };
        reopened.enqueue_write(
            owner.into(),
            Stamp::default(),
            Box::new(move |store| store.enlist(owner, &[("new".into(), true, None)])),
        );
        assert!(!reopened.drain_once());
        fences().remove(&db.download_purges());
        let tracks = reopened.restore(owner).unwrap().tracks;
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "new");
        for provider in ["musicat/b", "youtube"] {
            assert_eq!(reopened.restore(provider).unwrap().tracks[0].id, "old");
        }
    }

    /// Hold a real write in the worker critical section while the account changes. The fence
    /// must advance before that edit finishes, and the eventual clear must remove the edit.
    #[test]
    fn account_change_does_not_wait_for_an_in_flight_write() {
        let (_dir, db, store) = test_store();
        let owner = "musicat/busy";
        let (entered, started) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        store.enqueue_write(
            owner.into(),
            Stamp::default(),
            Box::new(move |store| {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                store.enlist(owner, &[("late".into(), true, None)])
            }),
        );
        std::thread::scope(|threads| {
            let worker = threads.spawn(|| assert!(!store.drain_once()));
            started.recv().unwrap();
            let purge = forget_provider(db.clone(), owner.into());
            assert_ne!(stamp_of(&db, owner), Stamp::default());
            release.send(()).unwrap();
            worker.join().unwrap();
            purge();
        });
        assert!(store.restore(owner).unwrap().tracks.is_empty());
    }

    #[test]
    fn only_an_unknown_audio_scope_blocks_key_publication() {
        let (dir, db, _) = test_store();
        let vault = Arc::new(Vault::new(
            dir.path().join("cache"),
            dir.path().join("pinned"),
            0,
        ));
        fs::create_dir_all(db.download_purges()).unwrap();
        fs::write(db.download_purges().join("list.json"), b"null").unwrap();
        for phase in ["audio", "pinned"] {
            let path = db.download_purges().join("clear").with_extension(phase);
            fs::write(&path, b"null").unwrap();
            assert!(recover_audio(&db, &vault).is_err());
            assert!(path.exists());
            fs::remove_file(path).unwrap();
        }
        recover_audio(&db, &vault).unwrap();
        assert!(vault.unlock(&Vault::new_master().unwrap()));
    }

    /// A damaged record must never turn into a global delete or let potentially stale rows out.
    #[test]
    fn malformed_purge_blocks_restore_without_deleting_rows() {
        let (_dir, db, store) = test_store();
        store
            .enlist("youtube", &[("old".into(), true, None)])
            .unwrap();
        fs::create_dir_all(db.download_purges()).unwrap();
        let path = db.download_purges().join("damaged.json");
        fs::write(&path, b"null").unwrap();
        assert!(store.restore("youtube").is_err());
        fs::remove_file(path).unwrap();
        assert_eq!(store.restore("youtube").unwrap().tracks[0].id, "old");
    }

    /// Corrupt metadata JSON in one row degrades to `None` without breaking restore of valid rows.
    #[test]
    fn corrupt_track_metadata_does_not_break_restore() {
        let (_dir, _db, store) = test_store();
        let provider = "musicat/test-corrupt-a";
        let valid = sample_track("good", "Valid Track");

        store
            .enlist(provider, &[("good".to_owned(), true, Some(valid.clone()))])
            .unwrap();
        store.done(provider, "good", Some(&valid)).unwrap();

        store
            .open()
            .unwrap()
            .execute(
                "INSERT INTO downloads (provider, track_id, single, done, added_at, track)
                 VALUES (?1, 'bad', 1, 1, 1, 'not-json')",
                params![provider],
            )
            .unwrap();

        let restored = store.restore(provider).unwrap();
        assert_eq!(restored.tracks.len(), 2);
        let bad = restored.tracks.iter().find(|row| row.id == "bad").unwrap();
        assert!(bad.done);
        assert!(bad.track.is_none());
        let good = restored.tracks.iter().find(|row| row.id == "good").unwrap();
        assert_eq!(good.track.as_ref(), Some(&valid));
    }

    /// Upgrading an older database without `downloads.track` preserves existing downloads and
    /// allows persisting track metadata afterward.
    #[test]
    fn legacy_database_restores_and_accepts_track_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        {
            let legacy = Connection::open(&path).unwrap();
            legacy
                .execute_batch(
                    "CREATE TABLE downloads (
                        provider TEXT NOT NULL,
                        track_id TEXT NOT NULL,
                        single INTEGER NOT NULL,
                        done INTEGER NOT NULL,
                        added_at INTEGER NOT NULL,
                        PRIMARY KEY (provider, track_id)
                    );
                    INSERT INTO downloads (provider, track_id, single, done, added_at)
                    VALUES ('musicat/test-legacy', 'legacy-1', 1, 1, 50);",
                )
                .unwrap();
        }
        let database = Database::at(path);
        let store = Store {
            database,
            writes: Arc::default(),
        };

        let before = store.restore("musicat/test-legacy").unwrap();
        assert_eq!(before.tracks.len(), 1);
        assert_eq!(before.tracks[0].id, "legacy-1");
        assert!(before.tracks[0].done);
        assert!(before.tracks[0].track.is_none());

        let track = sample_track("legacy-1", "Restored Legacy");
        store
            .done("musicat/test-legacy", "legacy-1", Some(&track))
            .unwrap();
        let after = store.restore("musicat/test-legacy").unwrap();
        assert_eq!(after.tracks[0].track.as_ref(), Some(&track));
    }

    fn sample_playlist_set(id: &str) -> Set {
        Set {
            head: Head::Playlist(Playlist {
                id: ItemId::provider(id),
                name: format!("Playlist {id}"),
                description: None,
                owner: String::new(),
                owner_id: String::new(),
                owned: true,
                collaborative: false,
                blend: false,
                public: false,
                cover: None,
                cover_origin: music::CoverOrigin::Unknown,
                track_count: 1,
                modified_at: None,
                read_only: false,
                left_out: 0,
                incomplete: false,
                revision: None,
            }),
            tracks: vec![sample_track("t1", "Track One")],
        }
    }

    #[test]
    fn delayed_release_cannot_consume_a_later_removal_of_the_same_track() {
        let old = Arc::new(());
        let next = Arc::new(());
        let mut pending = HashMap::from([("song".into(), next.clone())]);
        assert!(!take_release(&mut pending, "song", &old));
        assert!(take_release(&mut pending, "song", &next));
        assert!(!take_release(&mut pending, "song", &next));
    }

    #[test]
    fn failed_membership_delete_holds_the_restore_barrier_for_only_its_owner() {
        let (_dir, db, store) = test_store();
        store.enlist("a", &[("t1".into(), false, None)]).unwrap();
        store
            .keep_set(
                "a",
                Collection::Playlist,
                "old",
                &sample_playlist_set("old"),
            )
            .unwrap();
        let conn = db.open().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_delete BEFORE DELETE ON downloaded_sets
            BEGIN SELECT RAISE(ABORT, 'temporary failure'); END;",
        )
        .unwrap();
        let (sent, done) = std::sync::mpsc::channel();
        let stamp = stamp_of(&db, "a");
        store.enqueue_write(
            "a".into(),
            stamp,
            Box::new(|store| {
                store.change_set("a", Collection::Playlist, "old", None, &["t1".into()])
            }),
        );
        store.enqueue_write(
            "a".into(),
            stamp,
            Box::new(move |_| {
                sent.send(()).unwrap();
                Ok(())
            }),
        );
        store.enqueue_write(
            "b".into(),
            stamp_of(&db, "b"),
            Box::new(|store| store.enlist("b", &[("t1".into(), true, None)])),
        );
        assert!(store.drain_once());
        assert!(matches!(
            done.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        let before = store.restore("a").unwrap();
        assert_eq!(before.sets.len(), 1);
        assert!(before.releases.is_empty());
        assert!(store.restore("b").unwrap().tracks[0].single);
        conn.execute_batch("DROP TRIGGER reject_delete").unwrap();
        assert!(!store.drain_once());
        done.try_recv().unwrap();
        let after = store.restore("a").unwrap();
        assert!(after.sets.is_empty() && after.tracks.is_empty());
        assert_eq!(after.releases, ["t1"]);
    }

    #[test]
    fn failed_track_insert_rolls_back_membership_and_both_release_decisions() {
        let (_dir, db, store) = test_store();
        store
            .enlist("owner", &[("t1".into(), false, None)])
            .unwrap();
        let mut playlist = sample_playlist_set("list");
        store
            .keep_set("owner", Collection::Playlist, "list", &playlist)
            .unwrap();
        let conn = db.open().unwrap();
        conn.execute_batch(
            "INSERT INTO pending_download_releases VALUES ('owner', 'new');
            CREATE TRIGGER reject_insert BEFORE INSERT ON downloads
            BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
        playlist.tracks = vec![sample_track("new", "New")];
        let row = DownloadRow {
            id: "new".into(),
            single: false,
            done: false,
            added_at: 5,
            track: None,
        };
        let refresh = || {
            store.commit_set(
                "owner",
                Collection::Playlist,
                "list",
                Some(&playlist),
                &["t1".into()],
                std::slice::from_ref(&row),
            )
        };
        assert!(refresh().is_err());
        let old = store.restore("owner").unwrap();
        assert_eq!(old.sets[0].2.tracks[0].provider_id(), Some("t1"));
        assert_eq!(old.tracks[0].id, "t1");
        assert_eq!(old.releases, ["new"]);
        conn.execute_batch("DROP TRIGGER reject_insert").unwrap();
        assert_eq!(refresh().unwrap(), HashSet::from(["t1".into()]));
        let new = store.restore("owner").unwrap();
        assert_eq!(new.sets[0].2.tracks[0].provider_id(), Some("new"));
        assert_eq!(new.tracks[0].id, "new");
        assert_eq!(new.releases, ["t1"]);
    }

    #[test]
    fn requesting_a_released_track_before_restore_keeps_it_complete_after_restart() {
        let (dir, _, store) = test_store();
        let track = sample_track("t1", "Track One");
        let mut entry = Entry {
            single: false,
            unpinned: false,
            done: true,
            added_at: 123,
            order: 0,
            track: Some(track.clone()),
            listed: false,
            membership: Membership::default(),
        };
        store
            .keep_set(
                "owner",
                Collection::Playlist,
                "old",
                &sample_playlist_set("old"),
            )
            .unwrap();
        store
            .save_tracks("owner", &[entry.row("t1".into(), Some(track.clone()))])
            .unwrap();
        store
            .change_set("owner", Collection::Playlist, "old", None, &["t1".into()])
            .unwrap();
        let snapshot = store.restore("owner").unwrap();
        assert!(snapshot.tracks.is_empty());
        assert_eq!(snapshot.releases, ["t1"]);

        // The live entry is retained until the outstanding restore resolves ownership.
        entry.single = true;
        store
            .save_tracks("owner", &[entry.row("t1".into(), Some(track))])
            .unwrap();
        // A later pending playlist request cannot undo the completed standalone download.
        store
            .enlist("owner", &[("t1".into(), false, None)])
            .unwrap();
        drop(store);
        let reopened = Store {
            database: Database::at(dir.path().join("state.sqlite")),
            writes: Arc::default(),
        };
        let restored = reopened.restore("owner").unwrap();
        assert!(restored.releases.is_empty());
        let [row] = restored.tracks.as_slice() else {
            panic!("expected the renewed track")
        };
        assert!(row.done && row.single);
        assert_eq!(row.added_at, 123);
        assert_eq!(row.track.as_ref().unwrap().provider_id(), Some("t1"));
    }

    #[test]
    fn cancellation_and_refresh_preserve_only_owned_tracks_across_restart() {
        for cancel in [true, false] {
            let (dir, _, store) = test_store();
            let mut old = sample_playlist_set("old");
            old.tracks = vec![
                sample_track("single", "Pin"),
                sample_track("t1", "Shared"),
                sample_track("gone", "Gone"),
            ];
            store
                .keep_set("owner", Collection::Playlist, "old", &old)
                .unwrap();
            store
                .keep_set(
                    "owner",
                    Collection::Playlist,
                    "other",
                    &sample_playlist_set("other"),
                )
                .unwrap();
            store
                .enlist(
                    "owner",
                    &[
                        ("single".into(), true, None),
                        ("t1".into(), false, None),
                        ("gone".into(), false, None),
                    ],
                )
                .unwrap();
            old.tracks.clear();
            store
                .change_set(
                    "owner",
                    Collection::Playlist,
                    "old",
                    (!cancel).then_some(&old),
                    &["single".into(), "t1".into(), "gone".into()],
                )
                .unwrap();
            drop(store);
            let reopened = Store {
                database: Database::at(dir.path().join("state.sqlite")),
                writes: Arc::default(),
            };
            let snapshot = reopened.restore("owner").unwrap();
            assert_eq!(snapshot.releases, ["gone"]);
            assert!(reopened.restore("other").unwrap().releases.is_empty());
            reopened
                .acknowledge_releases("owner", &snapshot.releases)
                .unwrap();
            assert!(reopened.restore("owner").unwrap().releases.is_empty());
            assert_eq!(snapshot.sets.len(), if cancel { 1 } else { 2 });
            assert_eq!(
                snapshot
                    .tracks
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>(),
                ["single", "t1"]
            );
        }
    }

    #[test]
    fn unreadable_playlist_prevents_both_row_and_audio_release() {
        let (_dir, _, store) = test_store();
        store
            .enlist("owner", &[("t1".into(), false, None)])
            .unwrap();
        store
            .keep_set(
                "owner",
                Collection::Playlist,
                "other",
                &sample_playlist_set("other"),
            )
            .unwrap();
        store
            .open()
            .unwrap()
            .execute(
                "UPDATE downloaded_sets SET value = 'broken' WHERE provider = 'owner'",
                [],
            )
            .unwrap();
        store
            .change_set(
                "owner",
                Collection::Playlist,
                "removed",
                None,
                &["t1".into()],
            )
            .unwrap();
        let restored = store.restore("owner").unwrap();
        assert_eq!(restored.tracks.len(), 1);
        assert!(restored.sets.is_empty());
        let removed = RemovedDuringRestore {
            uncertain: HashSet::from(["t1".into()]),
            ..Default::default()
        };
        let confirmed = restored.releases.into_iter().collect();
        assert!(
            removed
                .unowned(&HashMap::new(), &HashSet::new(), &confirmed)
                .is_empty()
        );
    }

    #[test]
    fn cancelled_playlist_only_releases_tracks_without_another_owner_after_restore() {
        let removed = RemovedDuringRestore {
            uncertain: HashSet::from(["pin".into(), "shared".into(), "alone".into()]),
            ..Default::default()
        };
        let mut entry = Entry {
            single: false,
            unpinned: false,
            done: false,
            added_at: 0,
            order: 0,
            track: None,
            listed: false,
            membership: Membership::default(),
        };
        entry.merge_restored(true, true, None);
        let tracks = HashMap::from([("pin".into(), entry)]);
        assert_eq!(
            removed.unowned(
                &tracks,
                &HashSet::from(["shared".into()]),
                &removed.uncertain
            ),
            ["alone"]
        );
    }

    #[test]
    fn restore_keeps_an_empty_playlist_but_drops_one_emptied_by_removal() {
        let mut empty = sample_playlist_set("empty");
        empty.tracks.clear();
        let mut snapshot = Restored {
            releases: vec![],
            tracks: vec![],
            sets: vec![
                (Collection::Playlist, ItemId::provider("empty"), empty),
                (
                    Collection::Playlist,
                    ItemId::provider("full"),
                    sample_playlist_set("full"),
                ),
            ],
        };
        let mut removed = RemovedDuringRestore::default();
        removed.tracks.insert("t1".into());
        removed.filter(&mut snapshot);
        assert_eq!(snapshot.sets.len(), 1);
        assert_eq!(snapshot.sets[0].1, ItemId::provider("empty"));
    }

    #[test]
    fn delayed_restore_skips_a_removed_playlist_and_its_tracks_only() {
        let (_dir, _db, store) = test_store();
        let playlist = sample_playlist_set("gone");
        store
            .keep_set("owner", Collection::Playlist, "gone", &playlist)
            .unwrap();
        store
            .enlist(
                "owner",
                &[("t1".into(), false, None), ("keep".into(), true, None)],
            )
            .unwrap();
        let mut snapshot = store.restore("owner").unwrap();
        assert_eq!(snapshot.sets.len(), 1);
        let mut removed = RemovedDuringRestore::default();
        removed
            .sets
            .insert((Collection::Playlist, ItemId::provider("gone")));
        removed.tracks.insert("t1".into());
        removed.filter(&mut snapshot);
        assert!(snapshot.sets.is_empty());
        assert_eq!(snapshot.tracks.len(), 1);
        assert_eq!(snapshot.tracks[0].id, "keep");
    }

    /// Owed refreshes for a playlist whose initial listing is still running stay queued without
    /// causing a busy loop, while ready playlists still advance and removed sets are dropped.
    #[test]
    fn take_next_owed_defers_fetching_playlists_without_busy_loop() {
        let p1 = ItemId::provider("p1");
        let p2 = ItemId::provider("p2");
        let gone = ItemId::provider("gone");
        let mut sets = HashMap::new();
        sets.insert(
            (Collection::Playlist, p1.clone()),
            sample_playlist_set("p1"),
        );
        sets.insert(
            (Collection::Playlist, p2.clone()),
            sample_playlist_set("p2"),
        );

        let mut fetching = HashMap::new();
        fetching.insert(p1.clone(), ());

        let mut owed = VecDeque::from([p1.clone(), gone, p2.clone()]);
        // p1 is deferred, gone is dropped, p2 is returned immediately.
        assert_eq!(take_next_owed(&mut owed, &sets, &fetching), Some(p2));
        assert_eq!(owed, VecDeque::from([p1.clone()]));

        // With only a fetching playlist owed, take_next_owed returns None without spinning and
        // preserves p1 in owed.
        assert_eq!(take_next_owed(&mut owed, &sets, &fetching), None);
        assert_eq!(owed, VecDeque::from([p1.clone()]));

        // Once p1 finishes fetching, the deferred refresh is picked up.
        fetching.remove(&p1);
        assert_eq!(take_next_owed(&mut owed, &sets, &fetching), Some(p1));
        assert!(owed.is_empty());
    }

    /// A purge deletes both `downloads` and `downloaded_sets` atomically, so a failure on the
    /// second table rolls back the first instead of leaving half-purged state.
    #[test]
    fn purge_is_atomic_when_second_delete_fails() {
        let (_dir, db, store) = test_store();
        let provider = "musicat/test-atomic-a";
        let t1 = sample_track("t1", "Atomic Track");
        let set = sample_playlist_set("p1");

        store
            .enlist(provider, &[("t1".to_owned(), true, Some(t1.clone()))])
            .unwrap();
        store.done(provider, "t1", Some(&t1)).unwrap();
        store
            .keep_set(provider, Collection::Playlist, "p1", &set)
            .unwrap();

        store
            .open()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_sets_delete
                 BEFORE DELETE ON downloaded_sets
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated failure');
                 END;",
            )
            .unwrap();

        let purge = forget_provider(db, provider.to_owned());
        purge();

        // Both tables still have their rows intact because the transaction rolled back.
        let conn = store.open().unwrap();
        let track_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM downloads WHERE provider = ?",
                params![provider],
                |row| row.get(0),
            )
            .unwrap();
        let set_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM downloaded_sets WHERE provider = ?",
                params![provider],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(track_count, 1);
        assert_eq!(set_count, 1);

        // Simulate losing all in-memory requests before the failed delete can retry.
        fences().remove(&store.database.download_purges());
        assert!(store.restore(provider).is_err());
        // Once the transient failure clears, the pending purge drains atomically before restore.
        conn.execute_batch("DROP TRIGGER fail_sets_delete;")
            .unwrap();
        drop(conn);

        let restored = store.restore(provider).unwrap();
        assert!(restored.tracks.is_empty());
        assert!(restored.sets.is_empty());
    }

    /// A transient purge failure keeps valid post-purge edits queued in order instead of silently
    /// dropping them, while still fencing out pre-purge edits and keeping other accounts isolated.
    #[test]
    fn transient_purge_failure_preserves_post_purge_edits_and_account_boundaries() {
        let (_dir, db, store) = test_store();
        let provider_a: Arc<str> = "musicat/test-transient-a".into();
        let provider_b: Arc<str> = "musicat/test-transient-b".into();
        let old_a = sample_track("old-a", "Old A");
        let stale_a = sample_track("stale-a", "Stale Pre-Purge A");
        let fresh_a = sample_track("fresh-a", "Fresh Post-Purge A");
        let keep_b = sample_track("keep-b", "Account B Track");

        store
            .enlist(
                &provider_a,
                &[("old-a".to_owned(), true, Some(old_a.clone()))],
            )
            .unwrap();
        store.done(&provider_a, "old-a", Some(&old_a)).unwrap();
        store
            .keep_set(
                &provider_a,
                Collection::Playlist,
                "p-old",
                &sample_playlist_set("p-old"),
            )
            .unwrap();

        let pre_purge_stamp = stamp_of(&store.database, &provider_a);
        let stamp_b = stamp_of(&store.database, &provider_b);

        // Force the provider A purge to fail transiently on its second table delete.
        store
            .open()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_transient_purge
                 BEFORE DELETE ON downloaded_sets
                 BEGIN
                     SELECT RAISE(ABORT, 'transient busy');
                 END;",
            )
            .unwrap();

        let purge = forget_provider(db, provider_a.to_string());
        let post_purge_stamp = stamp_of(&store.database, &provider_a);
        assert_ne!(pre_purge_stamp, post_purge_stamp);
        purge();

        // Queue: (1) stale pre-purge edit for A, (2) post-purge enlist + done for A, (3) edit for B.
        let pa = provider_a.clone();
        store.enqueue_write(
            provider_a.clone(),
            pre_purge_stamp,
            Box::new(move |store| {
                store.enlist(&pa, &[("stale-a".to_owned(), true, Some(stale_a.clone()))])
            }),
        );
        let pa = provider_a.clone();
        let fa = fresh_a.clone();
        store.enqueue_write(
            provider_a.clone(),
            post_purge_stamp,
            Box::new(move |store| {
                store.enlist(&pa, &[("fresh-a".to_owned(), true, Some(fa.clone()))])
            }),
        );
        let pa = provider_a.clone();
        let fa = fresh_a.clone();
        store.enqueue_write(
            provider_a.clone(),
            post_purge_stamp,
            Box::new(move |store| store.done(&pa, "fresh-a", Some(&fa))),
        );
        let pb = provider_b.clone();
        store.enqueue_write(
            provider_b.clone(),
            stamp_b,
            Box::new(move |store| {
                store.enlist(&pb, &[("keep-b".to_owned(), true, Some(keep_b.clone()))])?;
                store.done(&pb, "keep-b", Some(&keep_b))
            }),
        );

        // First drain pass: A's purge still fails, so stale A edit is fenced out, post-purge A
        // edits remain deferred, and B's edit lands immediately.
        assert!(store.drain_once());
        assert!(store.restore(&provider_a).is_err());
        let restored_b = store.restore(&provider_b).unwrap();
        assert_eq!(restored_b.tracks.len(), 1);
        assert_eq!(restored_b.tracks[0].id, "keep-b");

        // Clear the transient failure and drain again: pending purge runs, then A's post-purge
        // edits land in FIFO order (enlist followed by done).
        store
            .open()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_transient_purge;")
            .unwrap();
        assert!(!store.drain_once());

        let restored_a = store.restore(&provider_a).unwrap();
        assert!(restored_a.sets.is_empty());
        assert_eq!(restored_a.tracks.len(), 1);
        assert_eq!(restored_a.tracks[0].id, "fresh-a");
        assert!(restored_a.tracks[0].done);
        assert_eq!(restored_a.tracks[0].track.as_ref(), Some(&fresh_a));

        // Account B remains intact.
        let restored_b = store.restore(&provider_b).unwrap();
        assert_eq!(restored_b.tracks.len(), 1);
        assert_eq!(restored_b.tracks[0].id, "keep-b");
    }

    /// Downloads enlisted within the same second restore in exact enlistment order rather than
    /// alphabetical `track_id` order.
    #[test]
    fn equal_time_downloads_restore_in_enlistment_order() {
        let (_dir, _db, store) = test_store();
        let provider = "musicat/test-order";
        let z = sample_track("z-first", "First");
        let m = sample_track("m-second", "Second");
        let a = sample_track("a-third", "Third");

        store
            .enlist(
                provider,
                &[
                    ("z-first".to_owned(), true, Some(z)),
                    ("m-second".to_owned(), true, Some(m)),
                    ("a-third".to_owned(), true, Some(a)),
                ],
            )
            .unwrap();
        // Force identical timestamps to simulate same-second enlistment deterministically.
        store
            .open()
            .unwrap()
            .execute(
                "UPDATE downloads SET added_at = 1000 WHERE provider = ?",
                params![provider],
            )
            .unwrap();

        let restored = store.restore(provider).unwrap();
        let ids: Vec<&str> = restored.tracks.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["z-first", "m-second", "a-third"]);
    }

    #[test]
    fn forgetting_retired_lists_keeps_every_remaining_owner() {
        let (_dir, db, _) = test_store();
        let owners = [
            "spotify",
            "subsonic-19a3f2b1c4d",
            "plex/acct-9",
            "youtube",
            "soundcloud",
            "local",
            "musicat-account/acct-1",
        ];
        {
            let connection = db.open().unwrap();
            for owner in owners {
                connection
                    .execute(
                        "INSERT INTO downloads (provider, track_id, single, done, added_at)
                         VALUES (?, 't', 1, 1, 0)",
                        params![owner],
                    )
                    .unwrap();
                connection
                    .execute(
                        "INSERT INTO pending_download_releases (provider, track_id) VALUES (?, 't')",
                        params![owner],
                    )
                    .unwrap();
                connection
                    .execute(
                        "INSERT INTO downloaded_sets (provider, kind, set_id, value, added_at)
                         VALUES (?, 'album', 's', '{}', 0)",
                        params![owner],
                    )
                    .unwrap();
            }
        }
        assert_eq!(forget_retired(&db).unwrap(), 9);
        assert_eq!(forget_retired(&db).unwrap(), 0);
        let connection = db.open().unwrap();
        for table in ["downloads", "pending_download_releases", "downloaded_sets"] {
            let mut left = connection
                .prepare(&format!("SELECT provider FROM {table} ORDER BY provider"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            left.sort();
            assert_eq!(
                left,
                ["local", "musicat-account/acct-1", "soundcloud", "youtube"],
                "{table}"
            );
        }
    }

    /// A shelf whose downloads `present` and `unknown` are on disk or cannot be told, and which
    /// records every removal.
    #[derive(Default)]
    struct FakeShelf {
        present: Mutex<HashSet<String>>,
        unknown: HashSet<String>,
        discarded: Mutex<Vec<String>>,
        /// Withdraws each track from this gate while its presence is checked, as a request
        /// arriving mid-check would.
        asked_during_check: Option<Gate>,
    }

    impl music::Releases for FakeShelf {
        fn present(&self, track_id: &TrackId) -> Result<bool> {
            let id = track_id.to_string();
            anyhow::ensure!(!self.unknown.contains(&id), "cannot tell");
            if let Some(gate) = &self.asked_during_check {
                gate.withdraw(&id);
            }
            Ok(self.present.lock().unwrap().contains(&id))
        }

        fn discard(&self, track_id: &TrackId) {
            let id = track_id.to_string();
            self.present.lock().unwrap().remove(&id);
            self.discarded.lock().unwrap().push(id);
        }
    }

    #[test]
    fn release_pass_answers_only_a_verified_absence_and_stops_once_closed() {
        let ids = |names: &[&str]| names.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let shelf = FakeShelf {
            present: Mutex::new(ids(&["kept"]).into_iter().collect()),
            unknown: ids(&["locked"]).into_iter().collect(),
            ..FakeShelf::default()
        };
        let gate = Gate::default();
        let released = release_pass(ids(&["gone", "kept", "locked"]), &shelf, &gate, || true);
        // a present download is removed but answered only once a later pass finds it gone
        assert_eq!(released, ids(&["gone"]));
        assert_eq!(*shelf.discarded.lock().unwrap(), ids(&["kept"]));
        assert_eq!(
            release_pass(ids(&["kept"]), &shelf, &gate, || true),
            ids(&["kept"])
        );

        // a track asked for again keeps its download, and a purge that moved the stamp stops the
        // pass before it touches anything, as does dropping the loop that owns the gate
        shelf.present.lock().unwrap().insert("kept".into());
        let asked_again = Gate::default();
        asked_again.withdraw("kept");
        assert!(release_pass(ids(&["kept"]), &shelf, &asked_again, || true).is_empty());
        let mid_check = Gate::default();
        let racing = FakeShelf {
            present: Mutex::new(ids(&["kept"]).into_iter().collect()),
            asked_during_check: Some(mid_check.clone()),
            ..FakeShelf::default()
        };
        assert!(release_pass(ids(&["kept"]), &racing, &mid_check, || true).is_empty());
        assert!(racing.discarded.lock().unwrap().is_empty());
        assert!(release_pass(ids(&["gone", "kept"]), &shelf, &gate, || false).is_empty());
        gate.close();
        assert!(release_pass(ids(&["gone", "kept"]), &shelf, &gate, || true).is_empty());
        assert_eq!(*shelf.discarded.lock().unwrap(), ids(&["kept"]));
    }

    fn lyrics_of(store: &Store, provider: &str, id: &str) -> Option<String> {
        let _worker = download_io();
        store.read_lyrics(provider, id).unwrap()
    }

    fn rows(database: &Database) -> i64 {
        database
            .open()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM downloads", [], |row| row.get(0))
            .unwrap()
    }

    fn completed(store: &Store, provider: &str, id: &str) {
        store.enlist(provider, &[(id.into(), true, None)]).unwrap();
        store.done(provider, id, None).unwrap();
    }

    fn owner_of(
        store: &Store,
        provider: &str,
        id: &str,
        live: &Membership,
        io: &Io,
    ) -> LyricsOwner {
        LyricsOwner {
            provider: provider.into(),
            stamp: stamp_of(&store.database, provider),
            id: id.into(),
            live: live.0.clone(),
            reader: Reader {
                store: store.clone(),
                io: io.clone(),
            },
        }
    }

    #[test]
    fn lyrics_land_only_on_a_completed_row_and_go_with_it() {
        let (_dir, db, store) = test_store();
        store.save_lyrics("owner", "absent", "copy").unwrap();
        assert_eq!(rows(&db), 0, "a lyrics save never adds a download");
        store.enlist("owner", &[("t1".into(), true, None)]).unwrap();
        store.save_lyrics("owner", "t1", "early").unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1"), None);
        store.done("owner", "t1", None).unwrap();
        store.save_lyrics("owner", "t1", "copy").unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1").as_deref(), Some("copy"));
        // Another account's song of the same id stays apart.
        completed(&store, "other", "t1");
        assert_eq!(lyrics_of(&store, "other", "t1"), None);
        // Later list writes keep the copy while the download stays.
        store
            .save_tracks(
                "owner",
                &[DownloadRow {
                    id: "t1".into(),
                    single: true,
                    done: true,
                    added_at: 1,
                    track: Some(sample_track("t1", "One")),
                }],
            )
            .unwrap();
        store.unpin("owner", &["t1".into()]).unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1").as_deref(), Some("copy"));
        store.forget("owner", &["t1".into()]).unwrap();
        completed(&store, "owner", "t1");
        assert_eq!(
            lyrics_of(&store, "owner", "t1"),
            None,
            "re-download starts empty"
        );
        assert_eq!(lyrics_of(&store, "other", "t1"), None);
    }

    #[test]
    fn removing_the_last_set_owner_clears_its_songs_lyrics() {
        let (_dir, _db, store) = test_store();
        let set = sample_playlist_set("list");
        store
            .commit_set(
                "owner",
                Collection::Playlist,
                "list",
                Some(&set),
                &[],
                &[DownloadRow {
                    id: "t1".into(),
                    single: false,
                    done: true,
                    added_at: 1,
                    track: None,
                }],
            )
            .unwrap();
        store.save_lyrics("owner", "t1", "copy").unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1").as_deref(), Some("copy"));
        let released = store
            .commit_set(
                "owner",
                Collection::Playlist,
                "list",
                None,
                &["t1".into()],
                &[],
            )
            .unwrap();
        assert!(released.contains("t1"));
        store
            .save_tracks(
                "owner",
                &[DownloadRow {
                    id: "t1".into(),
                    single: true,
                    done: true,
                    added_at: 2,
                    track: None,
                }],
            )
            .unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1"), None);
    }

    #[test]
    fn purging_an_account_clears_its_lyrics_and_drops_its_reads() {
        let (_dir, db, store) = test_store();
        let io = Io::new().unwrap();
        completed(&store, "lyrics-purged", "t1");
        completed(&store, "lyrics-kept", "t1");
        store.save_lyrics("lyrics-purged", "t1", "gone").unwrap();
        store.save_lyrics("lyrics-kept", "t1", "kept").unwrap();
        let membership = Membership::default();
        let owner = owner_of(&store, "lyrics-purged", "t1", &membership, &io);
        let other = Membership::default();
        let kept = owner_of(&store, "lyrics-kept", "t1", &other, &io);
        // Allow for other tests holding the shared download lock while we check purge ordering.
        let wait = Duration::from_secs(5);
        assert_eq!(owner.read_within(wait).unwrap().as_deref(), Some("gone"));
        let finish = forget_provider(db, "lyrics-purged".into());
        // The read of the old epoch is dropped with the other stale edits.
        assert_eq!(owner.read_within(wait).unwrap(), None);
        finish();
        assert_eq!(lyrics_of(&store, "lyrics-purged", "t1"), None);
        assert_eq!(kept.read_within(wait).unwrap().as_deref(), Some("kept"));
        drop(other);
        assert_eq!(
            kept.read().unwrap(),
            None,
            "a removed download reads nothing"
        );
    }

    #[test]
    fn a_read_after_remove_and_redownload_never_sees_the_old_row() {
        let (_dir, _db, store) = test_store();
        completed(&store, "owner", "t1");
        let old = Membership::default();
        let stamp = Stamp::default();
        let queue = |edit: Edit| {
            store.enqueue_write("owner".into(), stamp, edit);
        };
        // The old download's save, removal and re-download are all still queued.
        let (edit, mut committed) = save_edit("owner".into(), "t1".into(), old.0.clone(), |_| {
            Some("old".into())
        });
        queue(edit);
        let (stale, stale_read) = read_edit("owner".into(), "t1".into(), old.0.clone());
        queue(stale);
        queue(Box::new(|store: &Store| {
            store.forget("owner", &["t1".into()])
        }));
        drop(old);
        let new = Membership::default();
        queue(Box::new(|store: &Store| {
            store.enlist("owner", &[("t1".into(), true, None)])?;
            store.done("owner", "t1", None)
        }));
        let (fresh, fresh_read) = read_edit("owner".into(), "t1".into(), new.0.clone());
        queue(fresh);
        let (gone, gone_read) =
            read_edit("owner".into(), "t1".into(), Membership::default().0.clone());
        queue(gone);
        assert!(!store.drain_once());
        assert!(committed.try_recv().is_err());
        // The old read ran before the removal, but its membership had already ended.
        assert_eq!(stale_read.recv().unwrap().unwrap(), None);
        assert_eq!(fresh_read.recv().unwrap().unwrap(), None);
        assert_eq!(gone_read.recv().unwrap().unwrap(), None);
        assert_eq!(lyrics_of(&store, "owner", "t1"), None);
    }

    #[test]
    fn a_save_queued_before_removal_is_deleted_with_the_row() {
        let (_dir, _db, store) = test_store();
        completed(&store, "owner", "t1");
        let old = Membership::default();
        let stamp = Stamp::default();
        let (edit, mut committed) = save_edit("owner".into(), "t1".into(), old.0.clone(), |_| {
            Some("old".into())
        });
        assert!(committed.try_recv().is_err());
        store.enqueue_write("owner".into(), stamp, edit);
        store.enqueue_write(
            "owner".into(),
            stamp,
            Box::new(|store: &Store| store.forget("owner", &["t1".into()])),
        );
        store.enqueue_write(
            "owner".into(),
            stamp,
            Box::new(|store: &Store| {
                store.enlist("owner", &[("t1".into(), true, None)])?;
                store.done("owner", "t1", None)
            }),
        );
        assert!(!store.drain_once());
        committed.try_recv().unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1"), None);
    }

    #[test]
    fn a_failed_lyrics_save_retries_with_the_same_encoding() {
        let (_dir, db, store) = test_store();
        completed(&store, "owner", "t1");
        let conn = db.open().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_lyrics BEFORE UPDATE OF lyrics ON downloads
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
        let encodings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let membership = Membership::default();
        let (mut edit, mut committed) =
            save_edit("owner".into(), "t1".into(), membership.0.clone(), {
                let encodings = encodings.clone();
                move |_| {
                    encodings.fetch_add(1, Ordering::SeqCst);
                    Some("copy".into())
                }
            });
        assert!(edit(&store).is_err());
        assert!(matches!(
            committed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        conn.execute_batch("DROP TRIGGER reject_lyrics").unwrap();
        edit(&store).unwrap();
        assert_eq!(encodings.load(Ordering::SeqCst), 1);
        assert_eq!(lyrics_of(&store, "owner", "t1").as_deref(), Some("copy"));
        // Nothing to keep leaves the copy, and an ended membership writes nothing.
        save_edit("owner".into(), "t1".into(), membership.0.clone(), |_| None).0(&store).unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1").as_deref(), Some("copy"));
        let live = membership.0.clone();
        drop(membership);
        save_edit("owner".into(), "t1".into(), live, |_| Some("late".into())).0(&store).unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1").as_deref(), Some("copy"));
    }

    #[test]
    fn an_oversized_lyrics_copy_reads_as_none() {
        let (_dir, db, store) = test_store();
        completed(&store, "owner", "t1");
        db.open()
            .unwrap()
            .execute(
                "UPDATE downloads SET lyrics = printf('%.*c', ?1, 'x') WHERE track_id = 't1'",
                params![LYRICS_LIMIT as i64 + 1],
            )
            .unwrap();
        assert_eq!(lyrics_of(&store, "owner", "t1"), None);
        let membership = Membership::default();
        save_edit("owner".into(), "t1".into(), membership.0.clone(), |_| {
            Some("x".repeat(LYRICS_LIMIT + 1))
        })
        .0(&store)
        .unwrap();
        save_edit("owner".into(), "t1".into(), membership.0.clone(), |_| {
            Some("x".repeat(LYRICS_LIMIT))
        })
        .0(&store)
        .unwrap();
        assert_eq!(
            lyrics_of(&store, "owner", "t1").map(|lyrics| lyrics.len()),
            Some(LYRICS_LIMIT)
        );
    }

    #[test]
    fn lyrics_survive_reopening_the_database() {
        let (dir, _db, store) = test_store();
        completed(&store, "owner", "t1");
        store.save_lyrics("owner", "t1", "copy").unwrap();
        drop(store);
        let reopened = Store {
            database: Database::at(dir.path().join("state.sqlite")),
            writes: Arc::default(),
        };
        assert_eq!(lyrics_of(&reopened, "owner", "t1").as_deref(), Some("copy"));
        let restored = reopened.restore("owner").unwrap();
        assert!(restored.tracks[0].done);
    }

    #[test]
    fn an_old_single_can_learn_its_listing_without_being_downloaded_again() {
        let (_dir, _db, store) = test_store();
        completed(&store, "owner", "t1");
        completed(&store, "other", "t1");
        store.enlist("owner", &[("t2".into(), true, None)]).unwrap();
        let track = super::kept_track(&sample_track("t1", "Song"), false);
        store.learn_track("owner", "t1", &track).unwrap();
        store
            .learn_track("owner", "t1", &sample_track("t1", "Old"))
            .unwrap();
        store
            .learn_track("owner", "t2", &sample_track("t2", "Pending"))
            .unwrap();
        store
            .learn_track("owner", "t3", &sample_track("t3", "Removed"))
            .unwrap();
        let rows = store.restore("owner").unwrap().tracks;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].track, Some(track));
        assert!(rows[1].track.is_none());
        assert!(store.restore("other").unwrap().tracks[0].track.is_none());
    }

    #[test]
    fn a_read_gives_up_on_a_busy_list_and_drains_later() {
        let (_dir, _db, store) = test_store();
        let io = Io::new().unwrap();
        completed(&store, "owner", "t1");
        store.save_lyrics("owner", "t1", "copy").unwrap();
        let membership = Membership::default();
        let owner = owner_of(&store, "owner", "t1", &membership, &io);
        let busy = download_io();
        let started = Instant::now();
        assert!(
            owner.read_within(Duration::from_millis(20)).is_err(),
            "a held list times out"
        );
        assert!(started.elapsed() < LYRICS_WAIT * 4);
        drop(busy);
        // Other tests also take the global download lock. Check eventual
        // recovery separately from the timeout we measured above.
        let recovered = owner.read_within(Duration::from_secs(5)).unwrap();
        assert_eq!(recovered.as_deref(), Some("copy"));
    }

    #[test]
    fn re_enlisting_an_unlisted_download_keeps_the_corrected_details() {
        let mut entry = Entry {
            single: true,
            unpinned: false,
            done: false,
            added_at: 1,
            order: 0,
            track: Some(super::kept_track(&sample_track("t1", "Old"), false)),
            listed: false,
            membership: Membership::default(),
        };
        let mut corrected = sample_track("t1", "New");
        corrected.cover = Some("https://example.invalid/cover".into());
        entry.refresh(&corrected, false);
        let kept = entry.track.clone().unwrap();
        assert_eq!(kept.name, "New");
        assert!(
            kept.cover.is_none(),
            "an unlisted copy keeps no library fields"
        );
        // A listed copy stays listed and keeps every field.
        entry.listed = true;
        entry.refresh(&corrected, false);
        assert_eq!(entry.track, Some(corrected.clone()));

        // An older Musicat single with no saved details must learn a full,
        // playable library listing, never an incomplete preview or stripped copy.
        entry.track = None;
        entry.done = true;
        let mut preview = corrected.clone();
        preview.playable = false;
        assert!(entry.learn_listing(&preview).is_none());
        assert_eq!(entry.learn_listing(&corrected), Some(corrected.clone()));
        assert!(entry.learn_listing(&sample_track("t1", "Old")).is_none());
        assert_eq!(entry.track, Some(corrected.clone()));
        entry.track = None;
        entry.listed = false;
        assert_eq!(entry.learn_listing(&corrected), Some(kept));
    }

    #[test]
    fn owners_match_only_their_own_membership() {
        let (_dir, _db, store) = test_store();
        let io = Io::new().unwrap();
        let first = Membership::default();
        let owner = owner_of(&store, "owner", "t1", &first, &io);
        assert!(owner == owner.clone());
        let second = Membership::default();
        assert!(owner != owner_of(&store, "owner", "t1", &second, &io));
        let (_other_dir, _, other) = test_store();
        assert!(owner != owner_of(&other, "owner", "t1", &first, &io));
        assert!(owner.live.get());
        drop(first);
        assert!(!owner.live.get());
        assert!(second.0.get());
    }

    #[test]
    fn a_download_outside_the_library_keeps_only_its_recording_details() {
        let mut track = sample_track("song", "Song");
        track.cover = Some("https://example.invalid/cover".into());
        let kept = super::kept_track(&track, false);
        assert_eq!(kept.id, track.id);
        assert_eq!(kept.name, track.name);
        assert_eq!(kept.artists, track.artists);
        assert_eq!(kept.album, track.album);
        assert_eq!(kept.duration, track.duration);
        assert!(kept.cover.is_none());
        assert_eq!(super::kept_track(&track, true), track);
    }
}
