//! Tracks kept on disk, so the next play needs no download: the ones that played, in a cache
//! with a size limit, and the ones the listener downloaded, which stay until they are removed
//! and play with no network at all.
//!
//! A kept track is never a file another program can play. Each one is sealed with
//! ChaCha20-Poly1305 under a key derived from a master key, so the folder read without that key
//! is noise. File names are keyed hashes, so the folder does not say which tracks are in it
//! either. The master key lives in the OS keychain, or on a desktop with no keychain in a key
//! file readable by the owner alone in the data folder the downloads share. There, copying the
//! whole data folder carries the key along with the downloads.
//!
//! What goes in is what the provider sent, before its [`Body`](sound::stream::Body) touched it.
//! A Deezer track stays striped with Blowfish inside the vault, so its decrypted audio still
//! never reaches the disk. An Apple Music track stays under Widevine and is licensed again on
//! every play, so peeling off the vault's layer leaves nothing easier to play than the stream
//! and nothing that plays once Apple stops handing out the key.
//!
//! Spotify files stay encrypted in the vault, with the granted audio key sealed beside them.
//!
//! The owner of the machine can always read the master key out of their keychain or key file,
//! or the audio out of the process. The vault keeps kept tracks from playing outside Musicat for
//! anyone without the master key, and nothing more.
//!
//! A provider whose bytes carry no protection of their own, such as the listener's own Subsonic
//! server, keeps its downloads as plain audio files instead, named after the track and playable
//! in any other player. [`Shelf::plain`] turns that on. A plain download says which file holds
//! it in a small index file under [`INDEX`], so it is found without the key. The cache is sealed
//! whatever the provider.
//!
//! An entry is the file's random salt, then the track in sealed chunks of [`CHUNK`] bytes, then
//! the provider's facts about the track sealed on their own, then the length of that last block.
//! Every chunk's nonce carries its index and whether it is the last, so a truncated, reordered or
//! swapped entry fails to open rather than playing wrong.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::mem::DropGuard;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail};
use bytes::Bytes;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{digest, hkdf, hmac};
use sound::stream::Source;
use tempfile::NamedTempFile;
use tokio::sync::watch;

/// How much of a track one sealed chunk holds. Big enough that the tags cost nothing, small
/// enough that a damaged chunk is found long before the decoder needs it.
const CHUNK: usize = 64 * 1024;
/// The bytes of a ChaCha20-Poly1305 tag.
const TAG: usize = 16;
/// The bytes of the random salt every entry starts with.
const SALT: usize = 32;
/// The bytes of the master key.
pub const MASTER: usize = 32;
/// Mixed into every key the vault derives, so a change of layout cannot read an older one.
// Salts the key every vault entry is sealed with, so it keeps the name it was first written
// under: another one would leave every saved sign-in and download unreadable.
const VERSION: &[u8] = b"sonora vault 1";
/// What one track may take of the whole vault at most, as a fraction of the limit.
const SHARE: u64 = 4;
/// How many tenths of the limit the cache keeps after a sweep makes room.
const KEPT_AFTER_SWEEP: u64 = 9;
/// How long a half-written entry left by a crash stays before a sweep removes it.
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);
/// The hidden folder beside a provider's plain downloads holding one index file per track,
/// which names the audio file and carries the provider's facts.
const INDEX: &str = ".index";
/// The most bytes of a plain download's file name before its extension.
const NAME_BYTES: usize = 120;
/// How much of a plain download's start is held to tell its format by.
const HEAD: usize = 64;
/// How long a lookup made before the vault has its key waits for it. Reading the keychain takes
/// milliseconds, so this only runs out while the keychain is prompting or stuck.
const UNLOCK_WAIT: Duration = Duration::from_secs(5);

/// How many times a folder removal retries when a file inside it is still closing on Windows.
const FORGET_ATTEMPTS: usize = 10;
/// How long each retry waits for the closing engine to drop its file handle.
const FORGET_RETRY: Duration = Duration::from_millis(50);

/// The file in the cache or downloads folder listing the scoped clears a locked vault still
/// owes, one provider and scope per line, carried out once the vault has its key.
const OWED: &str = ".owed-clears";
/// A separate list keeps older readers from consuming encoded scopes as literal owners.
const OWED_V2: &str = ".owed-clears-v2";
/// What a removal ticket reads for a track the provider no longer serves, whose download and
/// cached copies go rather than move. Tickets count up from zero and never reach it.
const REVOKED: u64 = u64::MAX;

/// The vault the app plays through, see [`Vault::share`].
static SHARED: Mutex<Weak<Vault>> = Mutex::new(Weak::new());

/// Answers the facts a provider keeps beside a track once the whole track has arrived, or
/// `None` when the provider cannot vouch that it has.
type Describe = Box<dyn FnOnce() -> Option<Vec<u8>> + Send>;

/// What a sealed block is, which its nonce carries so one cannot stand in for another.
#[derive(Clone, Copy)]
enum Block {
    Chunk = 0,
    Last = 1,
    Facts = 2,
}

/// Every kept track on this machine, under one master key.
///
/// Tracks live in one of two places. The cache holds what has played, within one size limit,
/// and gives up the least recently played tracks to stay under it. Downloads are tracks the
/// listener asked to keep, in Musicat's data folder rather than its cache, and stay until they
/// are discarded.
///
/// The vault exists before its key does. Until [`unlock`](Self::unlock) or
/// [`stay_locked`](Self::stay_locked) runs, nothing is kept, and a lookup from an engine waits up
/// to [`UNLOCK_WAIT`] for the key rather than missing a track that is there.
pub struct Vault {
    root: PathBuf,
    /// Where downloads live.
    pinned: PathBuf,
    /// The most the cache may hold, in bytes.
    limit: AtomicU64,
    /// Whether tracks that only played are kept in the cache.
    caching: AtomicBool,
    keys: OnceLock<hkdf::Prk>,
    /// Serializes a locked clear with settling the list and publishing the key.
    owed: Mutex<u64>,
    unlocking_key: Mutex<()>,
    /// Shelves still subject to a replayable clear, keyed by cleanup request.
    audio_pauses: Mutex<HashMap<PathBuf, AudioPause>>,
    cache_clears: Mutex<HashMap<(&'static str, String), usize>>,
    /// Turns true once the vault has its key or will not get one this session.
    settled: watch::Sender<bool>,
    /// What the cache takes on disk, once a sweep has counted it.
    used: Mutex<Option<u64>>,
    /// The tracks being downloaded, by shelf, scope and id, with what to call a plain download's file.
    /// Whatever arrives for one of them goes to the downloads rather than the cache.
    wanted: Mutex<HashMap<Generation, Option<String>>>,
    /// How many times each cache or downloads folder was cleared by [`Shelf::forget_cache`] or
    /// [`Shelf::forget_downloads`], by folder. Held while an entry is moved into place, so a
    /// clear and a keep never interleave.
    purges: Mutex<HashMap<PathBuf, u64>>,
    /// The downloads on their way into the cache, by shelf, scope and id, with the ticket of the move.
    /// A download of the track asked for since takes its entry, so the move leaves the file.
    demoting: Mutex<HashMap<Generation, u64>>,
    /// Hands out the tickets of [`demoting`](Self::demoting).
    demotions: AtomicU64,
    /// How many times each track's audio was removed or revoked, by shelf, scope and id. An
    /// entry lands only when its track's count is still the one it began under, so a write
    /// begun before a removal never brings the track back. Moved only under
    /// [`demoting`](Self::demoting).
    generations: Mutex<HashMap<Generation, u64>>,
}

/// Names a track in the vault's coordination maps: its shelf, the scope of the account it is
/// kept for, and its id.
type Generation = (&'static str, String, String);

impl fmt::Debug for Vault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vault")
            .field("root", &self.root)
            .field("pinned", &self.pinned)
            .field("limit", &self.limit())
            .field("unlocked", &self.keys.get().is_some())
            .finish()
    }
}

/// Keeps a scoped cache hidden from the moment Clear is requested through worker completion.
struct CacheClear(Shelf);

impl Drop for CacheClear {
    fn drop(&mut self) {
        let mut clears = self
            .0
            .vault
            .cache_clears
            .lock()
            .unwrap_or_else(|held| held.into_inner());
        let key = (self.0.provider, self.0.scope.clone());
        if let Some(count) = clears.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                clears.remove(&key);
            }
        }
    }
}

/// A sign-out blocks both stores until the cache and downloads detach in turn.
struct AudioPause {
    cache: bool,
    provider: &'static str,
    accounts: Vec<String>,
}

impl Vault {
    /// A vault that caches at most `limit` bytes in `root` and keeps downloads in `pinned`.
    pub fn new(root: PathBuf, pinned: PathBuf, limit: u64) -> Self {
        Self {
            root,
            pinned,
            limit: AtomicU64::new(limit),
            caching: AtomicBool::new(true),
            keys: OnceLock::new(),
            owed: Mutex::new(0),
            unlocking_key: Mutex::new(()),
            audio_pauses: Mutex::default(),
            cache_clears: Mutex::default(),
            settled: watch::Sender::new(false),
            used: Mutex::new(None),
            wanted: Mutex::new(HashMap::new()),
            purges: Mutex::new(HashMap::new()),
            demoting: Mutex::new(HashMap::new()),
            demotions: AtomicU64::new(0),
            generations: Mutex::new(HashMap::new()),
        }
    }

    /// A vault in Musicat's folders: the cache in `$XDG_CACHE_HOME/musicat-prototype/vault` and downloads in
    /// `$XDG_DATA_HOME/musicat-prototype/downloads`.
    pub fn standard(limit: u64) -> Self {
        Self::new(standard_root(), pinned_root(), limit)
    }

    /// Makes this the vault [`shared`](Self::shared) answers, for the app's own vault.
    pub fn share(self: &Arc<Self>) {
        *SHARED.lock().unwrap_or_else(|held| held.into_inner()) = Arc::downgrade(self);
    }

    /// The app's vault, for a provider that reaches its kept tracks with no engine running, as
    /// signing out does after a run that never started one. `None` before the app made it.
    pub fn shared() -> Option<Arc<Self>> {
        SHARED
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .upgrade()
    }

    /// Changes how much the cache may hold. A lower limit evicts the least recently played
    /// tracks at once, which walks the cache on disk, so call it off the main thread.
    pub fn set_limit(&self, limit: u64) {
        let before = self.limit.swap(limit, Ordering::Relaxed);
        if limit < before {
            self.sweep();
        }
    }

    fn limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    /// Whether tracks that only played are cached. Downloads are kept either way.
    pub fn set_caching(&self, on: bool) {
        self.caching.store(on, Ordering::Relaxed);
    }

    /// A fresh random master key, for a machine whose keychain has none yet.
    pub fn new_master() -> Result<[u8; MASTER]> {
        let mut master = [0; MASTER];
        SystemRandom::new()
            .fill(&mut master)
            .map_err(|_| anyhow!("cannot draw a random master key"))?;
        Ok(master)
    }

    /// Lets the vault find and keep tracks under `master`, and carries out the clears it owed
    /// while locked before releasing any waiters. Only the first successful call counts.
    /// Run off the main thread since clearing a folder may have to wait for an open file.
    /// Returns false if cleanup needs another attempt with the same master key.
    pub fn unlock(self: &Arc<Self>, master: &[u8]) -> bool {
        let _guard = self
            .unlocking_key
            .lock()
            .unwrap_or_else(|held| held.into_inner());
        if self.keys.get().is_some() {
            return true;
        }
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, VERSION).extract(master);
        loop {
            let generation = *self.owed.lock().unwrap_or_else(|held| held.into_inner());
            if let Err(error) = self.settle_owed(&prk, generation) {
                log::warn!("vault: stays locked until pending clears succeed: {error:#}");
                return false;
            }
            let current = self.owed.lock().unwrap_or_else(|held| held.into_inner());
            if *current == generation {
                let _ = self.keys.set(prk);
                break;
            }
        }
        self.settled.send_replace(true);
        self.unlocked()
    }

    /// Once unlock starts, a concurrent clear must use the published key or be recorded for
    /// the next attempt. It must never append to a list being removed.
    fn key_for_clear(
        &self,
        place: Place,
        provider: &str,
        scope: &str,
    ) -> Result<Option<&hkdf::Prk>> {
        let mut generation = self.owed.lock().unwrap_or_else(|held| held.into_inner());
        let key = self.keys.get();
        if key.is_none() {
            anyhow::ensure!(!scope.is_empty(), "cannot defer an unscoped vault clear");
            *generation += 1;
            self.owe_clear(place, provider, scope)?;
        }
        Ok(key)
    }

    /// Writes down that `place` of `provider` for `scope` is to be cleared once the vault has
    /// its key, which a sign-out or scoped clear asks for while it has none. The list survives a
    /// restart, so a keychain that answers only on a later run still gets the account's files
    /// cleared.
    fn owe_clear(&self, place: Place, provider: &str, scope: &str) -> Result<()> {
        let base = self.base(place);
        create_private(base)?;
        if scope.contains(['\r', '\n']) {
            Self::append_clear(base, OWED_V2, |file| {
                serde_json::to_writer(&mut *file, &(provider, scope))?;
                writeln!(file)?;
                Ok(())
            })
        } else {
            Self::append_clear(base, OWED, |file| {
                writeln!(file, "{provider}\t{scope}")?;
                Ok(())
            })
        }
    }

    /// Replace the whole list only after the new record has been written and synced.
    fn append_clear(
        base: &Path,
        name: &str,
        write: impl FnOnce(&mut File) -> Result<()>,
    ) -> Result<()> {
        let list = base.join(name);
        let mut file = NamedTempFile::new_in(base)?;
        match File::open(&list) {
            Ok(mut previous) => {
                io::copy(&mut previous, &mut file)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        write(file.as_file_mut())?;
        file.as_file().sync_all()?;
        file.persist(list).map_err(io::Error::from)?;
        #[cfg(unix)]
        File::open(base)?.sync_all()?;
        Ok(())
    }

    /// Clears every cache and downloads folder owed since a run that had no key, then the lists
    /// of them.
    fn settle_owed(&self, prk: &hkdf::Prk, generation: u64) -> Result<()> {
        for place in [Place::Cache, Place::Pinned] {
            let base = self.base(place);
            for name in [OWED, OWED_V2] {
                let list = base.join(name);
                let current = self.owed.lock().unwrap_or_else(|held| held.into_inner());
                if *current != generation {
                    return Ok(());
                }
                let owed = match fs::read_to_string(&list) {
                    Ok(owed) => owed,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                drop(current);
                for line in owed.lines() {
                    let decoded;
                    let (provider, scope) = if name == OWED_V2 {
                        decoded = serde_json::from_str::<(String, String)>(line)?;
                        (decoded.0.as_str(), decoded.1.as_str())
                    } else if let Some(pair) = line.split_once('\t') {
                        pair
                    } else {
                        continue;
                    };
                    if scope.is_empty()
                        || Path::new(provider).file_name() != Some(provider.as_ref())
                    {
                        continue;
                    }
                    let folder = scoped_folder_in(base, prk, provider, scope)
                        .context("cannot locate a pending vault clear")?;
                    forget_folder(&folder)?;
                }
                // A foreground clear may have appended to this list during recursive deletion.
                // Leave the full list for another pass before publishing the key.
                let current = self.owed.lock().unwrap_or_else(|held| held.into_inner());
                if *current != generation {
                    return Ok(());
                }
                fs::remove_file(list)?;
            }
            // A previous attempt may have unlinked the list but failed to sync the directory.
            #[cfg(unix)]
            match File::open(base) {
                Ok(dir) => dir.sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Hide the old audio from a returning session immediately, even before the worker
    /// starts. Retrying the download phase must not pause a fresh cache again.
    pub fn pause_audio(
        &self,
        request: &Path,
        provider: &'static str,
        accounts: &[String],
        cache: bool,
    ) {
        self.audio_pauses
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .entry(request.to_owned())
            .or_insert_with(|| AudioPause {
                provider,
                accounts: accounts.to_vec(),
                cache,
            });
    }

    /// New cached audio is safe once the cache step can no longer replay.
    pub fn resume_caches(&self, request: &Path) {
        if let Some(pause) = self
            .audio_pauses
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .get_mut(request)
        {
            pause.cache = false;
        }
    }

    /// Release only this request, leaving any overlapping sign-out in effect.
    pub fn resume_downloads(&self, request: &Path) {
        self.audio_pauses
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .remove(request);
    }

    /// Fence late writes and detach the live folder before scheduling recursive cleanup.
    /// If a rename fails, keep the fence locked until in-place removal has finished.
    fn clear_folder(&self, place: Place, folder: PathBuf) -> Result<()> {
        let mut purges = self.purges();
        *purges.entry(folder.clone()).or_default() += 1;
        let mut tag = [0; 8];
        SystemRandom::new()
            .fill(&mut tag)
            .map_err(|_| anyhow!("cannot name a retired folder"))?;
        let base = self.base(place);
        let aside = base.join(format!(".forgotten-{}", hex(&tag)));
        match fs::rename(&folder, &aside) {
            Ok(()) => {
                drop(purges);
                let retired = aside.clone();
                if std::thread::Builder::new()
                    .name("vault-forget".into())
                    .spawn(move || {
                        if forget_folder(&retired).is_err() {
                            log::warn!("vault: cannot remove a retired folder");
                        }
                    })
                    .is_err()
                {
                    forget_folder(&aside)?;
                }
            }
            // A previous detach may have succeeded before its directory sync failed.
            Err(error) if error.kind() == io::ErrorKind::NotFound => drop(purges),
            Err(_) => {
                forget_folder(&folder)?;
                drop(purges);
            }
        }
        #[cfg(unix)]
        sync_existing_directory(base)?;
        if place == Place::Cache {
            *self.used.lock().unwrap_or_else(|held| held.into_inner()) = None;
        }
        Ok(())
    }

    /// Gives up on the key for this session, so lookups stop waiting for it and miss at once.
    pub fn stay_locked(&self) {
        self.settled.send_replace(true);
    }

    /// Whether the vault has its key yet.
    pub fn unlocked(&self) -> bool {
        self.keys.get().is_some()
    }

    /// Whether the key is still being looked for, so which tracks are downloaded cannot be told
    /// yet.
    pub fn unlocking(&self) -> bool {
        !*self.settled.borrow()
    }

    /// The key, waiting up to [`UNLOCK_WAIT`] for it while it is still being looked for.
    async fn ready(&self) -> Option<&hkdf::Prk> {
        if let Some(prk) = self.keys.get() {
            return Some(prk);
        }
        let mut settled = self.settled.subscribe();
        if tokio::time::timeout(UNLOCK_WAIT, settled.wait_for(|done| *done))
            .await
            .is_err()
        {
            log::warn!("vault: still locked after {UNLOCK_WAIT:?}, looking past it");
        }
        self.keys.get()
    }

    /// The part of the vault one provider keeps its tracks in. `provider` names its folder and
    /// goes into every key, so no provider can open another's entries.
    pub fn shelf(self: &Arc<Self>, provider: &'static str) -> Shelf {
        Shelf {
            vault: self.clone(),
            provider,
            scope: String::new(),
            plain: false,
        }
    }

    /// Removes every cached track while keeping downloads.
    pub fn forget(&self) {
        *self.purges().entry(self.root.clone()).or_default() += 1;
        let mut failed = false;
        for item in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let path = item.path();
            if let Err(error) = remove(&path) {
                failed = true;
                log::warn!("vault: cannot forget the cached tracks: {error}");
            }
        }
        if !failed {
            log::info!("vault: forgot every cached track");
        }
        *self.used.lock().unwrap_or_else(|held| held.into_inner()) = None;
    }

    fn generations(&self) -> MutexGuard<'_, HashMap<Generation, u64>> {
        self.generations
            .lock()
            .unwrap_or_else(|held| held.into_inner())
    }

    fn demoting(&self) -> std::sync::MutexGuard<'_, HashMap<Generation, u64>> {
        self.demoting
            .lock()
            .unwrap_or_else(|held| held.into_inner())
    }

    fn purges(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, u64>> {
        self.purges.lock().unwrap_or_else(|held| held.into_inner())
    }

    /// How many times `place`'s root and `folder` were cleared, which an entry remembers from
    /// its start and checks again as it is kept.
    fn purged(&self, place: Place, folder: &Path) -> (u64, u64) {
        let purges = self.purges();
        (
            purges.get(self.base(place)).copied().unwrap_or(0),
            purges.get(folder).copied().unwrap_or(0),
        )
    }

    /// The folder `provider` keeps its downloads in, made readable by the owner alone when it
    /// does not exist yet, for opening it in a file manager.
    pub fn downloads_of(&self, provider: &str) -> Result<PathBuf> {
        let folder = self.pinned.join(provider);
        create_private(&self.pinned)?;
        create_private(&folder)?;
        Ok(folder)
    }

    /// What the cache and the downloads take on disk, in bytes. Walks both folders.
    pub fn usage(&self) -> (u64, u64) {
        (footprint(&self.root), footprint(&self.pinned))
    }

    /// Whether any sealed download is on disk, whatever key it was sealed under. Plain downloads
    /// need no key, so they do not count. It walks the downloads folder, so call it off the main
    /// thread.
    pub fn holds_downloads(&self) -> bool {
        fs::read_dir(&self.pinned)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|shelf| !bookkeeping(&shelf.file_name().to_string_lossy()))
            .any(|shelf| {
                fs::read_dir(shelf.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|item| sealed_name(&item.file_name().to_string_lossy()))
            })
    }

    /// Removes every download.
    pub fn try_forget_downloads(&self) -> Result<()> {
        {
            let mut demoting = self.demoting();
            let mut generations = self.generations();
            let mut wanted = self.wanted();
            for (key, _) in demoting.drain() {
                *generations.entry(key).or_insert(0) += 1;
            }
            for (key, _) in wanted.drain() {
                *generations.entry(key).or_insert(0) += 1;
            }
        }
        let mut purges = self.purges();
        *purges.entry(self.pinned.clone()).or_default() += 1;
        forget_folder(&self.pinned)?;
        drop(purges);
        #[cfg(unix)]
        if let Some(parent) = self.pinned.parent() {
            sync_existing_directory(parent)?;
        }
        Ok(())
    }

    fn base(&self, place: Place) -> &Path {
        match place {
            Place::Cache => &self.root,
            Place::Pinned => &self.pinned,
        }
    }

    fn wanted(&self) -> std::sync::MutexGuard<'_, HashMap<Generation, Option<String>>> {
        self.wanted.lock().unwrap_or_else(|held| held.into_inner())
    }

    /// Counts a new cache entry of `size` bytes and evicts the least recently played ones once
    /// the cache holds more than its limit.
    fn settle(&self, size: u64) {
        let over = {
            let mut used = self.used.lock().unwrap_or_else(|held| held.into_inner());
            *used = used.map(|used| used.saturating_add(size));
            used.is_none_or(|used| used > self.limit())
        };
        if over {
            self.sweep();
        }
    }

    /// Drops what a crash left half-written in either place and the least recently played cache
    /// entries until the cache holds `KEPT_AFTER_SWEEP` tenths of its limit, so the next tracks
    /// fit without walking both folders again for each one.
    fn sweep(&self) {
        let limit = self.limit() / 10 * KEPT_AFTER_SWEEP;
        abandoned(&self.pinned);
        if let Err(error) = fs::remove_dir_all(self.root.join("players"))
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn!("vault: cannot remove the obsolete player cache: {error}");
        }
        let own = evict(&self.root, limit);
        *self.used.lock().unwrap_or_else(|held| held.into_inner()) = Some(own);
    }
}

/// Where in the vault an entry lives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Cache,
    Pinned,
}

impl Place {
    fn label(self) -> &'static str {
        match self {
            Self::Cache => "cached tracks",
            Self::Pinned => "downloads",
        }
    }
}

/// One provider's tracks in the vault.
#[derive(Clone)]
pub struct Shelf {
    vault: Arc<Vault>,
    provider: &'static str,
    /// What else tells two tracks with one id apart, such as the server a Subsonic id is from.
    scope: String,
    /// Whether downloads may be kept as plain files, see [`Shelf::plain`].
    plain: bool,
}

/// A download on its way into the cache, from [`Shelf::demotion`] to [`Shelf::demote`].
#[derive(Debug)]
pub struct Demotion {
    shelf: Shelf,
    id: String,
    ticket: u64,
    /// The purge counts of the cache root and folder when the move was asked for, or `None`
    /// while the vault was locked.
    purged: Option<(u64, u64)>,
    /// The track's [`Vault::generations`] count once the move was asked for, which the copy in
    /// the cache lands under, so a revoke since takes it away.
    generation: u64,
}

/// A worker that never starts drops its ticket. A later claim or revocation
/// can already have replaced it, so only remove the original ticket.
impl Drop for Demotion {
    fn drop(&mut self) {
        let key = self.shelf.track_key(&self.id);
        let mut demoting = self.shelf.vault.demoting();
        if demoting.get(&key) == Some(&self.ticket) {
            demoting.remove(&key);
        }
    }
}

impl fmt::Debug for Shelf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shelf")
            .field("provider", &self.provider)
            .finish()
    }
}

impl Shelf {
    /// The same shelf for ids that are only unique within `scope`.
    pub fn within(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self
    }

    /// An account must never fall back to the shared folder used before account isolation.
    /// An empty scope on a shelf would allow both reading and clearing those older files.
    pub fn for_account(self, account: &str) -> Option<Self> {
        (!account.is_empty()).then(|| self.within(account))
    }

    /// The same shelf with downloads kept as plain audio files another player opens. Only for a
    /// provider whose bytes carry no protection of their own, since a plain download is exactly
    /// what the provider sent.
    pub fn plain(mut self) -> Self {
        self.plain = true;
        self
    }

    /// Whether downloads on this shelf are kept as plain files.
    pub fn keeps_plain(&self) -> bool {
        self.plain
    }

    /// The kept copy of track `id`, a download first and then a cached copy as `variant`
    /// describes it, when there is a whole one. An entry that fails to open is removed, so a
    /// damaged file costs one download and no more. A cached copy of a track being downloaded
    /// moves to the downloads on the way out.
    ///
    /// `variant` is whatever changes the bytes for the same id, such as the quality asked for.
    /// A download is found whatever the variant, since the listener asked for that copy. A
    /// lookup made while the vault is still unlocking waits for it, up to [`UNLOCK_WAIT`].
    pub async fn find(&self, id: &str, variant: &str) -> Option<Kept> {
        if let Some(kept) = self.find_plain(id) {
            return Some(kept);
        }
        let prk = self.vault.ready().await?;
        if let Some(kept) = self.find_in(prk, Place::Pinned, id, variant) {
            return Some(kept);
        }
        if !self.vault.caching.load(Ordering::Relaxed) {
            return None;
        }
        let kept = self.find_in(prk, Place::Cache, id, variant)?;
        if !self.is_wanted(id) {
            return Some(kept);
        }
        match self.promote_cached(id, kept).await {
            Ok(kept) => Some(kept),
            Err(error) => {
                log::warn!("vault: cannot move a cached track to the downloads: {error:#}");
                self.find_in(prk, Place::Cache, id, variant)
            }
        }
    }

    async fn promote_cached(&self, id: &str, kept: Kept) -> Result<Kept> {
        let shelf = self.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || shelf.promote(&id, kept)).await?
    }

    /// Wraps `source` so that everything it yields is sealed into the vault as it passes, and
    /// the entry is kept once the source has yielded its last byte. `facts` answers whatever the
    /// provider needs to play the track again without asking the network, which comes back
    /// from [`Kept::facts`]. It runs when the entry is kept, so it can describe the whole
    /// download, and answering `None` there keeps nothing.
    ///
    /// A track being downloaded goes to the downloads, and any other to the cache while caching
    /// is on. The source passes through untouched whatever happens to the vault. A disk that
    /// refuses the entry only means the track is not kept.
    pub fn keep<S: Source>(
        &self,
        id: &str,
        variant: &str,
        facts: impl FnOnce() -> Option<Vec<u8>> + Send + 'static,
        source: S,
    ) -> Recording<S> {
        let place = match self.is_wanted(id) {
            true => Place::Pinned,
            false if self.vault.caching.load(Ordering::Relaxed) => Place::Cache,
            false => return Recording::through(source),
        };
        let pending = match self.begin(place, id, variant, Box::new(facts)) {
            Ok(pending) => pending,
            Err(error) => {
                log::debug!("vault: not keeping a track: {error:#}");
                None
            }
        };
        Recording { source, pending }
    }

    /// The download of track `id`, ready to be read anywhere in it, for a player that seeks in
    /// the file itself.
    pub fn open_pinned(&self, id: &str) -> Option<(Vec<u8>, StoredReader)> {
        let kept = self.find_download(id)?;
        Some((kept.facts, kept.source.into_reader(kept.length)))
    }

    /// Marks track `id` as being downloaded, so the next fetch of it is kept as a download.
    /// `label` names the file when the download is plain, and `None` names it after a hash.
    pub fn want(&self, id: &str, label: Option<String>) {
        self.vault.wanted().insert(self.track_key(id), label);
    }

    /// Ends what [`want`](Self::want) started.
    pub fn unwant(&self, id: &str) {
        self.vault.wanted().remove(&self.track_key(id));
    }

    /// Whether track `id` has been downloaded. It answers no while the vault is still unlocking,
    /// so an engine calls [`settle`](Self::settle) first.
    pub fn holds(&self, id: &str) -> bool {
        !self.paused(Place::Pinned) && (self.plain_file(id).is_some() || self.holds_sealed(id))
    }

    /// Unlike a playback lookup, cleanup must distinguish absence from a locked,
    /// paused or inaccessible shelf. Plain shelves can still contain older sealed files.
    pub fn download_present(&self, id: &str) -> Result<bool> {
        anyhow::ensure!(!self.paused(Place::Pinned), "download clear pending");
        anyhow::ensure!(
            !self.vault.wanted().contains_key(&self.track_key(id)),
            "download still running"
        );
        let prk = self.vault.keys.get().context("vault locked")?;
        if self.try_plain_file(id)?.is_some() {
            return Ok(true);
        }
        let (_, path) = self
            .spot(prk, Place::Pinned, id, "")
            .context("cannot locate download")?;
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => Ok(true),
            Ok(_) => bail!("invalid download path"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn holds_sealed(&self, id: &str) -> bool {
        let Some(prk) = self.vault.keys.get() else {
            return false;
        };
        self.spot(prk, Place::Pinned, id, "")
            .is_some_and(|(_, path)| path.is_file())
    }

    /// Whether track `id` is still sealed on a shelf that keeps plain files, as a download made
    /// before the shelf did is, so [`unseal`](Self::unseal) has something to do. It answers no
    /// while the vault is locked.
    pub fn sealed_download(&self, id: &str) -> bool {
        self.plain && !self.paused(Place::Pinned) && self.holds_sealed(id)
    }

    /// Rewrites a sealed download of track `id` as a plain file named after `label`, and removes
    /// the sealed copy once the plain one is in place. It reads and writes the whole track, so it
    /// runs on a blocking thread.
    pub fn unseal(&self, id: &str, label: Option<String>) -> Result<()> {
        if !self.plain {
            return Ok(());
        }
        let prk = self.vault.keys.get().context("the vault is locked")?;
        let Some(kept) = self.find_in(prk, Place::Pinned, id, "") else {
            return Ok(());
        };
        let old = kept.source.path.clone();
        let facts = kept.facts.clone();
        let mut pending = self
            .begin(Place::Pinned, id, "", Box::new(move || Some(facts)))?
            .context("the vault is locked")?;
        if let Some(label) = label {
            pending.label(label);
        }
        copy(kept, pending)?;
        fs::remove_file(old).ok();
        log::debug!("vault: rewrote a sealed download as a file");
        Ok(())
    }

    /// Whether track `id` has been downloaded, or may have been since the vault is still
    /// unlocking and cannot tell yet.
    pub fn may_hold(&self, id: &str) -> bool {
        !self.paused(Place::Pinned) && (self.vault.unlocking() || self.holds(id))
    }

    /// Waits up to [`UNLOCK_WAIT`] for the vault to have its key or give up on it.
    pub async fn settle(&self) {
        self.vault.ready().await;
    }

    /// Removes the download of track `id`.
    pub fn discard(&self, id: &str) {
        self.discard_plain(id);
        let Some(prk) = self.vault.keys.get() else {
            return;
        };
        let Some((_, path)) = self.spot(prk, Place::Pinned, id, "") else {
            return;
        };
        match fs::remove_file(path) {
            Ok(()) => log::debug!("vault: removed a download"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => log::warn!("vault: cannot remove a download: {error}"),
        }
    }

    /// What this shelf's cache and downloads take on disk, in bytes. For a scoped sealed shelf
    /// while the vault is locked, answers `(0, 0)` since its folder names depend on the key.
    pub fn usage(&self) -> (u64, u64) {
        let cache = self
            .vault
            .keys
            .get()
            .and_then(|prk| self.cache_folder(prk))
            .map_or(0, |folder| footprint(&folder));
        let pinned = match self.plain {
            true => footprint(&self.downloads()),
            false => self
                .vault
                .keys
                .get()
                .and_then(|prk| self.pinned_folder(prk))
                .map_or(0, |folder| footprint(&folder)),
        };
        (cache, pinned)
    }

    /// A pending sign-out can still remove the folder used by this shelf.
    pub fn cache_paused(&self) -> bool {
        self.paused(Place::Cache)
    }

    fn paused(&self, place: Place) -> bool {
        if place == Place::Cache
            && self
                .vault
                .cache_clears
                .lock()
                .unwrap_or_else(|held| held.into_inner())
                .contains_key(&(self.provider, self.scope.clone()))
        {
            return true;
        }
        self.vault
            .audio_pauses
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .values()
            .any(|pause| {
                (place == Place::Pinned || pause.cache)
                    && pause.provider == self.provider
                    && pause.accounts.contains(&self.scope)
            })
    }

    /// Hide the old cache immediately and return its blocking cleanup for a worker.
    pub fn defer_cache_clear(self) -> impl FnOnce() + Send + 'static {
        *self
            .vault
            .cache_clears
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .entry((self.provider, self.scope.clone()))
            .or_default() += 1;
        let clear = CacheClear(self);
        move || {
            clear.0.forget_cache();
            drop(clear);
        }
    }

    /// Removes what this shelf cached, for its own scope alone, and at once refuses what its
    /// recordings still in flight would add. The folder is moved aside before it is removed, so
    /// a later shelf of the same scope starts empty and the removal never reaches what that one
    /// keeps. A locked vault clears it once it has its key, on this run or a later one.
    /// Downloads stay.
    pub fn forget_cache(&self) {
        if self.try_forget_cache().is_err() {
            log::warn!("vault: cannot clear cached audio");
        }
    }

    /// Succeeds after detaching the cache or durably recording its deferred clear.
    pub fn try_forget_cache(&self) -> Result<()> {
        let Some(prk) = self
            .vault
            .key_for_clear(Place::Cache, self.provider, &self.scope)?
        else {
            return Ok(());
        };
        let folder = self.cache_folder(prk).context("cannot locate the cache")?;
        self.vault.clear_folder(Place::Cache, folder)
    }

    /// Removes every download this shelf keeps, for its own scope alone, and at once refuses
    /// what recordings still in flight would add. The folder is moved aside before it is
    /// removed, so a later shelf of the same scope starts empty and the removal never reaches
    /// what that one keeps. A locked vault clears it once it has its key, on this run or a
    /// later one. Cached tracks stay.
    pub fn forget_downloads(&self) {
        if self.try_forget_downloads().is_err() {
            log::warn!("vault: cannot clear downloaded audio");
        }
    }

    /// Succeeds after detaching the downloads or durably recording their deferred clear.
    pub fn try_forget_downloads(&self) -> Result<()> {
        {
            let mut demoting = self.vault.demoting();
            let mut generations = self.vault.generations();
            let mut wanted = self.vault.wanted();
            // A bulk clear cancels the move. Only a provider revocation may remove a
            // cached copy, which might already belong to a newer play.
            demoting.retain(|key, _| {
                let same = key.0 == self.provider && key.1 == self.scope;
                if same {
                    *generations.entry(key.clone()).or_insert(0) += 1;
                }
                !same
            });
            wanted.retain(|(provider, scope, id), _| {
                let same = *provider == self.provider && *scope == self.scope;
                if same {
                    *generations
                        .entry((*provider, scope.clone(), id.clone()))
                        .or_insert(0) += 1;
                }
                !same
            });
        }
        // Plain downloads share a provider folder. Recording a scoped, sealed folder
        // would acknowledge a clear that cannot reach the requested files.
        anyhow::ensure!(
            !self.plain || self.vault.unlocked(),
            "cannot defer a plain download clear"
        );
        let Some(prk) = self
            .vault
            .key_for_clear(Place::Pinned, self.provider, &self.scope)?
        else {
            return Ok(());
        };
        let folder = self.pinned_folder(prk).context("cannot locate downloads")?;
        self.vault.clear_folder(Place::Pinned, folder)
    }

    /// Starts moving the download of track `id` into the cache, on the thread that removes the
    /// download, before [`demote`](Self::demote) runs elsewhere. The ticket remembers the move
    /// and the cache as it is now, so a download of the track asked for since keeps the file,
    /// and a cache cleared since takes nothing from the move.
    /// A retry leaves an existing move or revocation in charge of the file.
    pub fn demotion(&self, id: &str) -> Option<Demotion> {
        let ticket = self.vault.demotions.fetch_add(1, Ordering::Relaxed);
        let generation = {
            let mut demoting = self.vault.demoting();
            let std::collections::hash_map::Entry::Vacant(slot) =
                demoting.entry(self.track_key(id))
            else {
                return None;
            };
            slot.insert(ticket);
            // a write of the track begun before this removal does not land
            self.bump(id);
            self.generation(id)
        };
        let purged = self
            .vault
            .keys
            .get()
            .and_then(|prk| self.cache_folder(prk))
            .map(|folder| self.vault.purged(Place::Cache, &folder));
        Some(Demotion {
            shelf: self.clone(),
            id: id.to_owned(),
            ticket,
            purged,
            generation,
        })
    }

    /// Whether the download of track `id` is being moved into the cache, its removal under way.
    pub fn demoting(&self, id: &str) -> bool {
        self.vault.demoting().contains_key(&self.track_key(id))
    }

    /// Takes the download of track `id` back from a move into the cache still under way, so the
    /// move leaves the file, and says whether the download is on disk. Both happen under the lock
    /// [`demote`](Self::demote) decides and removes under, so a download it answers yes for
    /// stays.
    pub fn claim(&self, id: &str) -> bool {
        let mut demoting = self.vault.demoting();
        demoting.remove(&self.track_key(id));
        self.holds(id)
    }

    /// Removes the download of track `id` and its cached copies under `cached`, for a track
    /// the provider no longer serves, rather than moving it into the cache as a removal does.
    /// A move into the cache still under way drops what it copied, and a download still
    /// arriving does not land, until a download of the track is asked for anew.
    pub fn revoke(&self, id: &str, cached: &[String]) {
        let mut demoting = self.vault.demoting();
        demoting.insert(self.track_key(id), REVOKED);
        // a download or cached copy still arriving does not land
        self.bump(id);
        self.discard(id);
        for variant in cached {
            self.forget_cached(id, variant);
        }
    }

    /// The removal lock, held while a download of track `id` begun at `generation` lands, when
    /// the download is still the track's: nothing removed the track since it began, nothing is
    /// removing it, and it is being downloaded or replaces the download on disk. `None` when it
    /// is not, and it must not land.
    fn landing(
        &self,
        id: &str,
        generation: u64,
    ) -> Option<MutexGuard<'_, HashMap<Generation, u64>>> {
        let demoting = self.vault.demoting();
        let removing = demoting.contains_key(&self.track_key(id));
        let current = self.generation(id) == generation;
        (current && !removing && (self.is_wanted(id) || self.holds(id))).then_some(demoting)
    }

    /// How many times the audio of track `id` was removed or revoked on this shelf.
    fn generation(&self, id: &str) -> u64 {
        self.vault
            .generations()
            .get(&self.track_key(id))
            .copied()
            .unwrap_or(0)
    }

    /// What the vault's coordination maps name track `id` of this shelf by: its provider, the
    /// scope of the account it is kept for, and the id, so one account never stands in for
    /// another that has a track of the same id.
    fn track_key(&self, id: &str) -> Generation {
        (self.provider, self.scope.clone(), id.to_owned())
    }

    /// Counts a removal of the audio of track `id`. Called holding the removal lock.
    fn bump(&self, id: &str) {
        *self
            .vault
            .generations()
            .entry(self.track_key(id))
            .or_insert(0) += 1;
    }

    /// Moves the download `demotion` names into the cache, where it plays like any track that
    /// played and is given up when the cache needs the room. `variant` reads from the kept facts
    /// what the cached copy is found under, and answering `None` removes the download instead,
    /// as a plain shelf, caching turned off or a copy that cannot move does. A download of the
    /// track asked for since the demotion began keeps the file. It reads and writes the whole
    /// track, so it runs on a blocking thread.
    pub fn demote(&self, demotion: Demotion, variant: impl FnOnce(&[u8]) -> Option<String>) {
        let demoted = self.move_to_cache(&demotion, variant);
        if let Err(error) = &demoted {
            log::warn!("vault: cannot move a download to the cache: {error:#}");
        }
        let id = demotion.id.as_str();
        let key = self.track_key(id);
        // the decision and the removal hold the lock a claim takes, so a download that claims the
        // file either keeps it or finds it gone; the lock order is demoting, then wanted
        let mut demoting = self.vault.demoting();
        if demoting.get(&key) == Some(&REVOKED) {
            // no longer served while it moved: neither the download nor its copy stays
            self.discard(id);
            if let Ok(Some(variant)) = &demoted {
                self.forget_cached(id, variant);
            }
            return;
        }
        if demoting.get(&key) != Some(&demotion.ticket) {
            return;
        }
        demoting.remove(&key);
        // downloaded again while it moved: the download stays
        if !self.is_wanted(id) {
            self.discard(id);
        }
    }

    /// Copies the download `demotion` names into the cache, and says which variant it copied
    /// it under, if any.
    fn move_to_cache(
        &self,
        demotion: &Demotion,
        variant: impl FnOnce(&[u8]) -> Option<String>,
    ) -> Result<Option<String>> {
        let id = demotion.id.as_str();
        let caching = self.vault.caching.load(Ordering::Relaxed);
        let Some(prk) = self.vault.keys.get().filter(|_| caching && !self.plain) else {
            return Ok(None);
        };
        let Some(kept) = self.find_in(prk, Place::Pinned, id, "") else {
            return Ok(None);
        };
        let Some(variant) = variant(&kept.facts) else {
            return Ok(None);
        };
        let moved = variant.clone();
        let facts = kept.facts.clone();
        let mut pending = self
            .begin(Place::Cache, id, &variant, Box::new(move || Some(facts)))?
            .context("the vault is locked")?;
        // a cache cleared since the move was asked for, as a sign-out does, takes nothing of it
        pending.purged = demotion.purged.context("the vault was locked")?;
        // nor does a revoke since: the copy lands under the move's generation, not today's
        if let Some(born) = &mut pending.born {
            born.generation = demotion.generation;
        }
        copy(kept, pending)?;
        log::debug!("vault: moved a download to the cache");
        Ok(Some(moved))
    }

    /// Whether a whole cached copy of track `id` as `variant` describes it is on disk, while
    /// caching is on. It answers no while the vault is locked.
    pub fn caches(&self, id: &str, variant: &str) -> bool {
        let Some(prk) = self.vault.keys.get() else {
            return false;
        };
        self.vault.caching.load(Ordering::Relaxed)
            && !self.cache_paused()
            && self
                .spot(prk, Place::Cache, id, variant)
                .is_some_and(|(_, path)| path.is_file())
    }

    /// Removes the cached copy of track `id` as `variant` describes it, such as one the provider
    /// no longer serves. A download of it stays.
    pub fn forget_cached(&self, id: &str, variant: &str) {
        let Some(prk) = self.vault.keys.get() else {
            return;
        };
        let Some((_, path)) = self.spot(prk, Place::Cache, id, variant) else {
            return;
        };
        match fs::remove_file(path) {
            Ok(()) => {
                log::debug!("vault: forgot a cached track");
                *self
                    .vault
                    .used
                    .lock()
                    .unwrap_or_else(|held| held.into_inner()) = None;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => log::warn!("vault: cannot forget a cached track: {error}"),
        }
    }

    /// Whether track `id` is being downloaded, so what arrives for it goes to the downloads.
    pub fn is_wanted(&self, id: &str) -> bool {
        self.vault.wanted().contains_key(&self.track_key(id))
    }

    fn find_in(&self, prk: &hkdf::Prk, place: Place, id: &str, variant: &str) -> Option<Kept> {
        if self.paused(place) {
            return None;
        }
        let (name, path) = self.spot(prk, place, id, variant)?;
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                log::warn!("vault: cannot open a kept track: {error}");
                return None;
            }
        };
        match self.open(prk, &name, &path, file) {
            Ok(kept) => {
                if place == Place::Cache {
                    let now = SystemTime::now();
                    if let Ok(file) = OpenOptions::new().write(true).open(&path) {
                        file.set_times(FileTimes::new().set_accessed(now).set_modified(now))
                            .ok();
                    }
                }
                Some(kept)
            }
            Err(error) => {
                log::warn!("vault: dropping a damaged track: {error:#}");
                fs::remove_file(&path).ok();
                None
            }
        }
    }

    /// Writes a cached copy again as a download and removes the cached one. It reads and writes
    /// the whole track, so it runs on a blocking thread rather than an engine's.
    fn promote(&self, id: &str, kept: Kept) -> Result<Kept> {
        let facts = kept.facts.clone();
        let cached = kept.source.path.clone();
        let pending = self
            .begin(Place::Pinned, id, "", Box::new(move || Some(facts)))?
            .context("the vault is locked")?;
        copy(kept, pending)?;
        fs::remove_file(cached).ok();
        log::debug!("vault: moved a cached track to the downloads");
        self.find_download(id).context("the download does not open")
    }

    /// The download of track `id`, plain or sealed.
    fn find_download(&self, id: &str) -> Option<Kept> {
        if let Some(kept) = self.find_plain(id) {
            return Some(kept);
        }
        let prk = self.vault.keys.get()?;
        self.find_in(prk, Place::Pinned, id, "")
    }

    /// The index file of a plain download of track `id`. Its name is a plain hash of the id,
    /// since a plain download is found without the key.
    fn index_path(&self, id: &str) -> PathBuf {
        let mut context = digest::Context::new(&digest::SHA256);
        for part in [self.provider, id, &self.scope] {
            context.update(part.as_bytes());
            context.update(&[0]);
        }
        let name = hex(&context.finish().as_ref()[..16]);
        self.downloads().join(INDEX).join(name)
    }

    /// The audio file of a plain download of track `id` and the facts its index carries, or
    /// `None` when there is none. An index whose file is gone is removed.
    fn plain_file(&self, id: &str) -> Option<(PathBuf, Vec<u8>)> {
        self.try_plain_file(id).ok().flatten()
    }

    /// An unreadable index or file is not evidence that its audio is gone.
    fn try_plain_file(&self, id: &str) -> Result<Option<(PathBuf, Vec<u8>)>> {
        if !self.plain {
            return Ok(None);
        }
        let index = self.index_path(id);
        let read = match fs::read(&index) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let at = read
            .iter()
            .position(|byte| *byte == b'\n')
            .context("invalid download index")?;
        let name = std::str::from_utf8(&read[..at])?;
        if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
            bail!("a download index names no usable file");
        }
        let path = self.downloads().join(name);
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => Ok(Some((path, read[at + 1..].to_vec()))),
            Ok(_) => bail!("invalid plain download path"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::remove_file(&index).ok();
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The plain download of track `id`, ready to play.
    fn find_plain(&self, id: &str) -> Option<Kept> {
        if !self.plain || self.paused(Place::Pinned) {
            return None;
        }
        let (path, facts) = self.plain_file(id)?;
        let file = File::open(&path)
            .inspect_err(|error| log::warn!("vault: cannot open a plain download: {error}"))
            .ok()?;
        let length = file.metadata().ok()?.len();
        Some(Kept {
            facts,
            length,
            source: Stored {
                file,
                key: None,
                name: String::new(),
                path,
                index: 0,
                left: length,
                buffer: Vec::with_capacity(CHUNK),
            },
        })
    }

    /// Removes the plain download of track `id` and its index.
    fn discard_plain(&self, id: &str) {
        let Some((path, _)) = self.plain_file(id) else {
            return;
        };
        match fs::remove_file(&path) {
            Ok(()) => log::debug!("vault: removed a plain download"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                log::warn!("vault: cannot remove a plain download: {error}");
                return;
            }
        }
        fs::remove_file(self.index_path(id)).ok();
    }

    /// The folder this shelf keeps its entries in within `place`. A scoped shelf keeps its
    /// cached tracks and its sealed downloads in folders of their own beside the provider's,
    /// named by a keyed hash of the scope, so one scope's files are cleared without touching
    /// another's. Plain downloads share one folder under the provider.
    fn folder(&self, prk: &hkdf::Prk, place: Place) -> Option<PathBuf> {
        match place {
            Place::Pinned => self.pinned_folder(prk),
            Place::Cache => self.cache_folder(prk),
        }
    }

    fn cache_folder(&self, prk: &hkdf::Prk) -> Option<PathBuf> {
        scoped_folder_in(&self.vault.root, prk, self.provider, &self.scope)
    }

    fn pinned_folder(&self, prk: &hkdf::Prk) -> Option<PathBuf> {
        match self.plain {
            true => Some(self.downloads()),
            false => scoped_folder_in(&self.vault.pinned, prk, self.provider, &self.scope),
        }
    }

    /// The folder this shelf keeps its downloads in.
    fn downloads(&self) -> PathBuf {
        self.vault.pinned.join(self.provider)
    }

    /// The file name and path of a track in `place`. The name is a keyed hash that says nothing
    /// to anyone without the key. A download's ignores `variant`.
    fn spot(
        &self,
        prk: &hkdf::Prk,
        place: Place,
        id: &str,
        variant: &str,
    ) -> Option<(String, PathBuf)> {
        let key: hmac::Key = prk
            .expand(&[b"name", self.provider.as_bytes()], hmac::HMAC_SHA256)
            .ok()?
            .into();
        let mut context = hmac::Context::with_key(&key);
        context.update(id.as_bytes());
        context.update(&[0]);
        context.update(self.scope.as_bytes());
        context.update(&[0]);
        match place {
            Place::Cache => context.update(variant.as_bytes()),
            Place::Pinned => context.update(&[1]),
        }
        let name = hex(&context.sign().as_ref()[..16]);
        let path = self.folder(prk, place)?.join(&name);
        Some((name, path))
    }

    /// The key that seals one entry, from the master key, this shelf and the entry's salt.
    fn key(&self, prk: &hkdf::Prk, salt: &[u8]) -> Result<LessSafeKey> {
        let info = [b"track".as_slice(), self.provider.as_bytes(), salt];
        let okm = prk
            .expand(&info, &CHACHA20_POLY1305)
            .map_err(|_| anyhow!("cannot derive a track key"))?;
        Ok(LessSafeKey::new(UnboundKey::from(okm)))
    }

    /// Opens a temporary file for a new entry in `place`, or answers `None` while the vault is
    /// locked and the entry would be sealed. A download on a plain shelf is a plain file, and
    /// anything cached is sealed.
    fn begin(
        &self,
        place: Place,
        id: &str,
        variant: &str,
        facts: Describe,
    ) -> Result<Option<Pending>> {
        if self.paused(place) {
            return Ok(None);
        }
        if place == Place::Pinned && self.plain {
            return self.begin_plain(id, facts).map(Some);
        }
        let Some(prk) = self.vault.keys.get() else {
            return Ok(None);
        };
        let (name, path) = self
            .spot(prk, place, id, variant)
            .context("cannot name the entry")?;
        let base = self.vault.base(place);
        let folder = self.folder(prk, place).context("cannot name the folder")?;
        create_private(base)?;
        create_private(&folder)?;
        let mut salt = [0; SALT];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| anyhow!("cannot draw a salt"))?;
        let key = self.key(prk, &salt)?;
        let mut file = NamedTempFile::new_in(&folder).context("cannot stage the entry")?;
        file.write_all(&salt).context("cannot start the entry")?;
        let ceiling = match place {
            Place::Cache => self.vault.limit() / SHARE,
            Place::Pinned => u64::MAX,
        };
        Ok(Some(Pending {
            purged: self.vault.purged(place, &folder),
            fence: folder,
            vault: self.vault.clone(),
            place,
            born: Some(Born {
                shelf: self.clone(),
                id: id.to_owned(),
                generation: self.generation(id),
                pinned: place == Place::Pinned,
            }),
            path,
            name,
            file,
            key: Some(key),
            plain: None,
            facts: Some(facts),
            buffer: Vec::with_capacity(CHUNK + TAG),
            index: 0,
            written: SALT as u64,
            ceiling,
        }))
    }

    /// Opens a temporary file for a plain download of track `id`. Its file name and extension
    /// are settled when it is kept, once the label and the format are known.
    fn begin_plain(&self, id: &str, facts: Describe) -> Result<Pending> {
        let index = self.index_path(id);
        let folder = self.downloads();
        create_private(self.vault.base(Place::Pinned))?;
        create_private(&folder)?;
        create_private(&folder.join(INDEX))?;
        let name = index
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file = NamedTempFile::new_in(&folder).context("cannot stage the download")?;
        let label = self
            .vault
            .wanted()
            .get(&self.track_key(id))
            .cloned()
            .flatten();
        Ok(Pending {
            vault: self.vault.clone(),
            place: Place::Pinned,
            born: Some(Born {
                shelf: self.clone(),
                id: id.to_owned(),
                generation: self.generation(id),
                pinned: true,
            }),
            purged: self.vault.purged(Place::Pinned, &folder),
            fence: folder.clone(),
            path: folder,
            name,
            file,
            key: None,
            plain: Some(Plain {
                index,
                label,
                head: Vec::with_capacity(HEAD),
            }),
            facts: Some(facts),
            buffer: Vec::new(),
            index: 0,
            written: 0,
            ceiling: u64::MAX,
        })
    }

    /// Reads the salt and the facts of an entry, and leaves a source at its first chunk.
    fn open(&self, prk: &hkdf::Prk, name: &str, path: &Path, mut file: File) -> Result<Kept> {
        let size = file.metadata()?.len();
        let mut salt = [0; SALT];
        file.read_exact(&mut salt).context("cannot read the salt")?;
        let key = self.key(prk, &salt)?;
        if size < (SALT + TAG + 4) as u64 {
            bail!("the entry is too short");
        }
        let mut length = [0; 4];
        file.seek(SeekFrom::End(-4))?;
        file.read_exact(&mut length)?;
        let sealed = u64::from(u32::from_le_bytes(length));
        let facts_at = size
            .checked_sub(4 + sealed)
            .filter(|at| *at >= SALT as u64)
            .context("the entry's facts run past its start")?;
        let mut facts = vec![0; sealed as usize];
        file.seek(SeekFrom::Start(facts_at))?;
        file.read_exact(&mut facts)?;
        let opened = open(&key, name, Block::Facts, 0, &mut facts)?;
        let (length, facts) = opened
            .split_first_chunk::<8>()
            .context("the entry's facts have no length")?;
        let length = u64::from_le_bytes(*length);
        let facts = facts.to_vec();
        file.seek(SeekFrom::Start(SALT as u64))?;
        Ok(Kept {
            facts,
            length,
            source: Stored {
                file,
                key: Some(key),
                name: name.to_owned(),
                path: path.to_owned(),
                index: 0,
                left: facts_at - SALT as u64,
                buffer: Vec::with_capacity(CHUNK + TAG),
            },
        })
    }
}

/// A kept track, ready to be played again.
pub struct Kept {
    /// What the provider stored beside the track when it was kept.
    pub facts: Vec<u8>,
    /// The length of the track as the provider sent it.
    pub length: u64,
    /// The track, chunk by chunk, as the provider sent it.
    pub source: Stored,
}

/// The bytes of a kept track, read a chunk at a time as the stream asks for them. A sealed
/// chunk that fails to open removes the entry, so the next play downloads the track again. A
/// plain download is read as it lies and never removed here.
pub struct Stored {
    file: File,
    /// What opens each chunk, or `None` for a plain download.
    key: Option<LessSafeKey>,
    name: String,
    /// Where the entry lies, so a chunk that fails to open can take the entry with it.
    path: PathBuf,
    index: u64,
    /// The stored bytes still to read.
    left: u64,
    buffer: Vec<u8>,
}

impl Source for Stored {
    async fn chunk(&mut self) -> Result<Option<Bytes>> {
        let chunk = self.open_next();
        if let Err(error) = &chunk {
            log::warn!("vault: cannot read a kept track: {error:#}");
            if self.key.is_some() {
                fs::remove_file(&self.path).ok();
            }
        }
        chunk
    }
}

impl Stored {
    /// The same bytes read anywhere in them. `length` is how long the track is.
    pub fn into_reader(self, length: u64) -> StoredReader {
        StoredReader {
            file: self.file,
            key: self.key,
            name: self.name,
            stored: self.left,
            length,
            position: 0,
            opened: None,
        }
    }

    /// Reads and opens the next chunk, or answers `None` once there are none left.
    fn open_next(&mut self) -> Result<Option<Bytes>> {
        if self.left == 0 {
            return Ok(None);
        }
        let tag = self.key.as_ref().map_or(0, |_| TAG);
        let take = self.left.min((CHUNK + tag) as u64) as usize;
        self.buffer.resize(take, 0);
        self.file
            .read_exact(&mut self.buffer)
            .context("cannot read a kept track")?;
        self.left -= take as u64;
        let Some(key) = &self.key else {
            return Ok(Some(Bytes::copy_from_slice(&self.buffer)));
        };
        let block = match self.left {
            0 => Block::Last,
            _ => Block::Chunk,
        };
        let opened = open(key, &self.name, block, self.index, &mut self.buffer)?;
        self.index += 1;
        Ok(Some(Bytes::copy_from_slice(opened)))
    }
}

/// A kept track read anywhere in it. Every chunk but the last holds [`CHUNK`] bytes, so a
/// position names its chunk directly, and the chunk last opened is held for the reads after it.
pub struct StoredReader {
    file: File,
    /// What opens each chunk, or `None` for a plain download.
    key: Option<LessSafeKey>,
    name: String,
    /// The bytes of stored chunks, after the salt of a sealed entry.
    stored: u64,
    /// The bytes of the track.
    length: u64,
    position: u64,
    opened: Option<(u64, Vec<u8>)>,
}

impl StoredReader {
    /// How long the track is.
    pub fn length(&self) -> u64 {
        self.length
    }

    /// The plain bytes of chunk `index`.
    fn chunk(&mut self, index: u64) -> io::Result<&[u8]> {
        if self.opened.as_ref().is_none_or(|(held, _)| *held != index) {
            let (tag, salt) = match self.key {
                Some(_) => (TAG, SALT),
                None => (0, 0),
            };
            let stride = (CHUNK + tag) as u64;
            let start = index * stride;
            let size = stride.min(self.stored.saturating_sub(start)) as usize;
            let mut buffer = vec![0; size];
            self.file.seek(SeekFrom::Start(salt as u64 + start))?;
            self.file.read_exact(&mut buffer)?;
            let plain = match &self.key {
                Some(key) => {
                    let block = match start + size as u64 >= self.stored {
                        true => Block::Last,
                        false => Block::Chunk,
                    };
                    open(key, &self.name, block, index, &mut buffer)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
                        .to_vec()
                }
                None => buffer,
            };
            self.opened = Some((index, plain));
        }
        Ok(self
            .opened
            .as_ref()
            .map_or(&[], |(_, plain)| plain.as_slice()))
    }
}

impl Read for StoredReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.length || out.is_empty() {
            return Ok(0);
        }
        let index = self.position / CHUNK as u64;
        let within = (self.position % CHUNK as u64) as usize;
        let chunk = self.chunk(index)?;
        let take = chunk.len().saturating_sub(within).min(out.len());
        out[..take].copy_from_slice(&chunk[within..within + take]);
        self.position += take as u64;
        Ok(take)
    }
}

impl Seek for StoredReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.length.checked_add_signed(by),
            SeekFrom::Current(by) => self.position.checked_add_signed(by),
        };
        self.position = target.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a seek before the start")
        })?;
        Ok(self.position)
    }
}

/// A source whose bytes are sealed into the vault as they pass through.
pub struct Recording<S> {
    source: S,
    /// The entry being written, until it is kept or given up on.
    pending: Option<Pending>,
}

impl<S> Recording<S> {
    /// A source that passes through without keeping anything, for a provider with no shelf.
    pub fn through(source: S) -> Self {
        Self {
            source,
            pending: None,
        }
    }
}

impl<S: Source> Source for Recording<S> {
    async fn chunk(&mut self) -> Result<Option<Bytes>> {
        let chunk = self.source.chunk().await?;
        if let Some(mut pending) = self.pending.take() {
            let written = match &chunk {
                Some(bytes) => pending.write(bytes).map(|()| Some(pending)),
                None => keep(pending).await.map(|()| None),
            };
            match written {
                Ok(pending) => self.pending = pending,
                Err(error) => log::warn!("vault: cannot keep the track: {error:#}"),
            }
        }
        Ok(chunk)
    }
}

/// Commits `pending` on tokio's blocking pool when there is one, since keeping a cached track may
/// sweep both vault folders. The caller still waits for it, so entries land in the same order.
async fn keep(pending: Pending) -> Result<()> {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => runtime
            .spawn_blocking(move || pending.commit())
            .await
            .context("the vault stopped keeping the track")?,
        Err(_) => pending.commit(),
    }
}

/// An entry being written. Dropping it before [`commit`](Self::commit) removes the file, so
/// a skipped or broken track leaves nothing behind.
struct Pending {
    /// The vault this entry belongs to.
    vault: Arc<Vault>,
    /// Where in the vault the entry lands, which decides whether it counts against the cache
    /// limit once committed.
    place: Place,
    /// The track the entry is for, and the removals it began after, which it lands only while
    /// no other has happened.
    born: Option<Born>,
    /// The purge counts of its root and folder when the entry began. An entry is dropped rather
    /// than kept once either was cleared since.
    purged: (u64, u64),
    /// The folder the entry goes into, whose purges it checks.
    fence: PathBuf,
    /// Where a sealed entry goes, or the folder a plain download goes into.
    path: PathBuf,
    name: String,
    file: NamedTempFile,
    /// Seals every chunk and the facts, or `None` for a plain download.
    key: Option<LessSafeKey>,
    /// What only a plain download needs.
    plain: Option<Plain>,
    /// Answers the provider's facts once the whole track is in. Taken when the entry is kept.
    facts: Option<Describe>,
    /// What has arrived since the last sealed chunk, and the room to seal it in.
    buffer: Vec<u8>,
    index: u64,
    /// The bytes of the track the provider has sent so far, salt included.
    written: u64,
    /// The most one entry may take before it is given up on.
    ceiling: u64,
}

/// The track an entry is written for, as it was when the entry began.
struct Born {
    shelf: Shelf,
    id: String,
    /// The track's [`Vault::generations`] count when the entry began.
    generation: u64,
    /// Whether the entry is a download, which also has to still be the track's.
    pinned: bool,
}

/// What a plain download needs beyond what every entry has.
struct Plain {
    /// The index file that will name the audio file.
    index: PathBuf,
    /// What to call the audio file, or `None` to name it after a hash of the id.
    label: Option<String>,
    /// The first bytes of the track, which tell its format.
    head: Vec<u8>,
}

impl Pending {
    /// Sets what a plain download's file is called. A sealed entry has no name to give.
    fn label(&mut self, label: String) {
        if let Some(plain) = &mut self.plain {
            plain.label = Some(label);
        }
    }

    /// Seals every whole chunk that has built up. One is always held back, so the last chunk
    /// sealed is never empty unless the whole track is. A plain download is written as it comes.
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.written += bytes.len() as u64;
        if self.written > self.ceiling {
            bail!("the track is larger than one entry may be");
        }
        if let Some(plain) = &mut self.plain {
            let room = HEAD.saturating_sub(plain.head.len()).min(bytes.len());
            plain.head.extend_from_slice(&bytes[..room]);
            return self
                .file
                .write_all(bytes)
                .context("cannot write a download");
        }
        let mut bytes = bytes;
        while !bytes.is_empty() {
            let room = CHUNK + 1 - self.buffer.len().min(CHUNK + 1);
            let (head, rest) = bytes.split_at(room.min(bytes.len()));
            self.buffer.extend_from_slice(head);
            bytes = rest;
            if self.buffer.len() > CHUNK {
                let spill = self.buffer.split_off(CHUNK);
                self.seal(Block::Chunk)?;
                self.buffer = spill;
            }
        }
        Ok(())
    }

    /// Seals what is held as the last chunk, then the facts, and moves the entry into place.
    fn commit(mut self) -> Result<()> {
        let told = self
            .facts
            .take()
            .and_then(|facts| facts())
            .context("the provider cannot vouch for the whole track")?;
        let born = self.born.take();
        if let Some(plain) = self.plain.take() {
            return self.commit_plain(plain, told, born);
        }
        let length = self.written - SALT as u64;
        self.seal(Block::Last)?;
        let mut facts = Vec::with_capacity(8 + told.len() + TAG);
        facts.extend_from_slice(&length.to_le_bytes());
        facts.extend_from_slice(&told);
        self.key
            .as_ref()
            .context("a plain download has no key")?
            .seal_in_place_append_tag(
                nonce(Block::Facts, 0),
                Aad::from(self.name.as_bytes()),
                &mut facts,
            )
            .map_err(|_| anyhow!("cannot seal the facts"))?;
        let sealed = u32::try_from(facts.len()).context("the facts are too long")?;
        self.file.write_all(&facts)?;
        self.file.write_all(&sealed.to_le_bytes())?;
        self.file.flush()?;
        let size = self.file.as_file().metadata()?.len();
        let purges = self.vault.purges();
        let current = (
            purges
                .get(self.vault.base(self.place))
                .copied()
                .unwrap_or(0),
            purges.get(&self.fence).copied().unwrap_or(0),
        );
        if current != self.purged {
            bail!(
                "the {} were cleared while the track arrived",
                self.place.label()
            );
        }
        // a download lands only while it is still the track's, and any entry only while its
        // track was not removed since it began; the lock is held until it is in place
        let mut cached = None;
        let landing = match &born {
            Some(born) if born.pinned => Some(
                born.shelf
                    .landing(&born.id, born.generation)
                    .context("the download was removed while it arrived")?,
            ),
            Some(born) => {
                let generations = born.shelf.vault.generations();
                if generations
                    .get(&born.shelf.track_key(&born.id))
                    .copied()
                    .unwrap_or(0)
                    != born.generation
                {
                    bail!("the track was removed while it arrived");
                }
                cached = Some(generations);
                None
            }
            None => None,
        };
        self.file
            .persist(&self.path)
            .map_err(io::Error::from)
            .context("cannot move the entry into place")?;
        drop(landing);
        drop(cached);
        drop(purges);
        log::debug!(
            "vault: kept a track, {:.1} MiB",
            size as f64 / (1024.0 * 1024.0)
        );
        if self.place == Place::Cache {
            self.vault.settle(size);
        }
        Ok(())
    }

    /// Moves a plain download into place under a free name after its label, then writes the
    /// index that finds it, and removes any older file the index named.
    fn commit_plain(mut self, plain: Plain, told: Vec<u8>, born: Option<Born>) -> Result<()> {
        self.file.flush()?;
        let purges = self.vault.purges();
        let current = (
            purges
                .get(self.vault.base(Place::Pinned))
                .copied()
                .unwrap_or(0),
            purges.get(&self.fence).copied().unwrap_or(0),
        );
        if current != self.purged {
            bail!("the downloads were cleared while the track arrived");
        }
        // the download lands only while it is still the track's, held until its index names it
        let landing = match &born {
            Some(born) => Some(
                born.shelf
                    .landing(&born.id, born.generation)
                    .context("the download was removed while it arrived")?,
            ),
            None => None,
        };
        let stem = plain
            .label
            .map(|label| file_stem(&label))
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| self.name.clone());
        let extension = extension(&plain.head);
        let older = fs::read(&plain.index).ok().and_then(|read| {
            let at = read.iter().position(|byte| *byte == b'\n')?;
            String::from_utf8(read[..at].to_vec()).ok()
        });
        let mut file = self.file;
        let mut names = (1..).map(|count| match count {
            1 => self.path.join(format!("{stem}.{extension}")),
            _ => self.path.join(format!("{stem} ({count}).{extension}")),
        });
        let path = loop {
            let candidate = names
                .find(|path| !path.exists())
                .context("there is no free name for the download")?;
            match file.persist_noclobber(&candidate) {
                Ok(_) => break candidate,
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                    file = error.file
                }
                Err(error) => {
                    return Err(io::Error::from(error))
                        .context("cannot move the download into place");
                }
            }
        };
        let path = DropGuard::new(path, |path| {
            fs::remove_file(path).ok();
        });
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut index = Vec::with_capacity(file_name.len() + 1 + told.len());
        index.extend_from_slice(file_name.as_bytes());
        index.push(b'\n');
        index.extend_from_slice(&told);
        let directory = plain.index.parent().context("the index has no folder")?;
        let mut file = NamedTempFile::new_in(directory).context("cannot stage the index")?;
        file.write_all(&index).context("cannot write the index")?;
        file.persist(&plain.index)
            .map_err(io::Error::from)
            .context("cannot move the index into place")?;
        DropGuard::dismiss(path);
        if let Some(older) = older.filter(|older| *older != file_name && !older.contains('/')) {
            fs::remove_file(self.path.join(older)).ok();
        }
        drop(landing);
        drop(purges);
        log::debug!(
            "vault: kept a plain download, {:.1} MiB",
            self.written as f64 / (1024.0 * 1024.0)
        );
        Ok(())
    }

    fn seal(&mut self, block: Block) -> Result<()> {
        self.key
            .as_ref()
            .context("a plain download has no key")?
            .seal_in_place_append_tag(
                nonce(block, self.index),
                Aad::from(self.name.as_bytes()),
                &mut self.buffer,
            )
            .map_err(|_| anyhow!("cannot seal a chunk"))?;
        self.file
            .write_all(&self.buffer)
            .context("cannot write a chunk")?;
        self.buffer.clear();
        self.index += 1;
        Ok(())
    }
}

/// The nonce of one sealed block. Every entry has its own key, so the index alone keeps a
/// nonce from repeating.
fn nonce(block: Block, index: u64) -> Nonce {
    let mut nonce = [0; NONCE_LEN];
    nonce[..8].copy_from_slice(&index.to_be_bytes());
    nonce[8] = block as u8;
    Nonce::assume_unique_for_key(nonce)
}

/// Opens one sealed block in place and answers the plain bytes inside it.
fn open<'a>(
    key: &LessSafeKey,
    name: &str,
    block: Block,
    index: u64,
    sealed: &'a mut [u8],
) -> Result<&'a mut [u8]> {
    key.open_in_place(nonce(block, index), Aad::from(name.as_bytes()), sealed)
        .map_err(|_| anyhow!("a sealed block does not open"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether a name in a shelf folder is a sealed entry, whose name is 32 hex digits, rather than
/// a plain download, an index or a half-written file.
fn sealed_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Copies a kept track into a new entry and keeps it.
fn copy(mut kept: Kept, mut pending: Pending) -> Result<()> {
    while let Some(bytes) = kept.source.open_next()? {
        pending.write(&bytes)?;
    }
    pending.commit()
}

/// A label as a file name every desktop accepts: no path separators, no characters Windows
/// refuses, no leading dot and at most [`NAME_BYTES`] bytes.
fn file_stem(label: &str) -> String {
    let cleaned = label
        .chars()
        .map(|letter| match letter {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            letter if letter.is_control() => ' ',
            letter => letter,
        })
        .collect::<String>();
    let mut stem = cleaned
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_owned();
    if stem.len() > NAME_BYTES {
        let mut cut = NAME_BYTES;
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        stem.truncate(cut);
        stem = stem.trim_end_matches(['.', ' ']).to_owned();
    }
    stem
}

/// The file extension the start of an audio file calls for, by the signature it opens with.
fn extension(head: &[u8]) -> &'static str {
    let at = |offset: usize, signature: &[u8]| {
        head.get(offset..offset + signature.len()) == Some(signature)
    };
    let sync = |mask: u8, value: u8| head.len() >= 2 && head[0] == 0xff && head[1] & mask == value;
    if at(0, b"fLaC") {
        "flac"
    } else if at(0, b"OggS") && at(28, b"OpusHead") {
        "opus"
    } else if at(0, b"OggS") {
        "ogg"
    } else if at(4, b"ftyp") {
        "m4a"
    } else if at(0, b"RIFF") && at(8, b"WAVE") {
        "wav"
    } else if at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        "aiff"
    } else if at(0, &[0x1a, 0x45, 0xdf, 0xa3]) {
        "mka"
    } else if at(0, b"MAC ") {
        "ape"
    } else if at(0, b"wvpk") {
        "wv"
    } else if at(0, b"ID3") {
        "mp3"
    } else if sync(0xf6, 0xf0) {
        // An ADTS header has layer bits of zero, where MPEG audio has one, two or three.
        "aac"
    } else if sync(0xe0, 0xe0) {
        "mp3"
    } else {
        "audio"
    }
}

/// Creates `path` readable by the owner alone, or makes it so when another program created it
/// open to everyone.
fn create_private(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(path)
            .with_context(|| format!("cannot read {}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("cannot make {} private", path.display()))?;
        }
    }
    Ok(())
}

/// The folder of `provider` for `scope` under `root`. A scoped one is named by a keyed hash
/// of the scope, so the folder names no account.
fn scoped_folder_in(root: &Path, prk: &hkdf::Prk, provider: &str, scope: &str) -> Option<PathBuf> {
    if scope.is_empty() {
        return Some(root.join(provider));
    }
    let key: hmac::Key = prk
        .expand(&[b"folder", provider.as_bytes()], hmac::HMAC_SHA256)
        .ok()?
        .into();
    let tag = hmac::sign(&key, scope.as_bytes());
    Some(root.join(format!("{provider}-{}", hex(&tag.as_ref()[..8]))))
}

/// A missing vault has no directory entries to flush. Propagate all other failures for retry.
#[cfg(unix)]
fn sync_existing_directory(path: &Path) -> io::Result<()> {
    match File::open(path) {
        Ok(dir) => dir.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Removes a cache or downloads folder, retrying briefly when a file inside is
/// still closing on Windows.
fn forget_folder(folder: &Path) -> io::Result<()> {
    for attempt in 1..=FORGET_ATTEMPTS {
        match remove(folder) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if attempt == FORGET_ATTEMPTS => return Err(error),
            Err(_) => std::thread::sleep(FORGET_RETRY),
        }
    }
    unreachable!()
}

/// Whether an entry directly under a vault root is internal bookkeeping rather than a shelf.
fn bookkeeping(name: &str) -> bool {
    matches!(name, OWED | OWED_V2) || name.starts_with(".forgotten-")
}

/// Removes a file or a whole folder.
fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path)?.is_dir() {
        true => fs::remove_dir_all(path),
        false => fs::remove_file(path),
    }
}

/// Evicts the least recently played entries under `root` until they take `room` bytes or
/// fewer, and answers what they take after. Half-written entries a crash left are dropped on
/// the way.
fn evict(root: &Path, room: u64) -> u64 {
    let mut entries = abandoned(root);
    entries.sort_unstable_by_key(|(_, used, _)| *used);
    let mut total = entries.iter().map(|(_, _, size)| size).sum::<u64>();
    for (path, _, size) in entries {
        if total <= room {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
    total
}

/// Musicat's vault folder, `$XDG_CACHE_HOME/musicat-prototype/vault`.
pub(crate) fn standard_root() -> PathBuf {
    crate::credentials::root().join("vault")
}

/// What everything under `path` takes on disk, in bytes. A folder that cannot be read counts as
/// empty, and internal bookkeeping or folders already moved aside to delete are skipped.
fn footprint(path: &Path) -> u64 {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|item| !bookkeeping(&item.file_name().to_string_lossy()))
        .map(|item| match item.file_type() {
            Ok(kind) if kind.is_dir() => footprint(&item.path()),
            Ok(_) => item.metadata().map_or(0, |metadata| metadata.len()),
            Err(_) => 0,
        })
        .sum()
}

/// Musicat's downloads folder, `$XDG_DATA_HOME/musicat-prototype/downloads`.
pub(crate) fn pinned_root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(instance::Instance::current().folder())
        .join("downloads")
}

/// Removes what a crash left half-written under `root` a while ago, and answers every whole
/// entry there with when it last played and its size.
fn abandoned(root: &Path) -> Vec<(PathBuf, SystemTime, u64)> {
    let now = SystemTime::now();
    let mut entries = Vec::new();
    for shelf in fs::read_dir(root).into_iter().flatten().flatten() {
        // a cache folder moved aside to be forgotten, which a crash left behind
        if shelf
            .file_name()
            .to_string_lossy()
            .starts_with(".forgotten-")
        {
            remove(&shelf.path()).ok();
            continue;
        }
        for item in fs::read_dir(shelf.path()).into_iter().flatten().flatten() {
            let Ok(metadata) = item.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                continue;
            }
            let used = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let partial = item.file_name().to_string_lossy().starts_with('.');
            if partial {
                if now.duration_since(used).is_ok_and(|age| age > ABANDONED) {
                    fs::remove_file(item.path()).ok();
                }
                continue;
            }
            entries.push((item.path(), used, metadata.len()));
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use tempfile::TempDir;

    use super::*;

    const KEY: [u8; MASTER] = [0x42; MASTER];
    const LIMIT: u64 = 16 * 1024 * 1024;
    const PROVIDER: &str = "musicat";

    /// A chunked in-memory source so tests can pause mid-stream and inspect pass-through bytes.
    struct Chunks(VecDeque<Bytes>);

    impl Chunks {
        fn new(parts: &[&[u8]]) -> Self {
            Self(parts.iter().copied().map(Bytes::copy_from_slice).collect())
        }
    }

    impl Source for Chunks {
        async fn chunk(&mut self) -> Result<Option<Bytes>> {
            Ok(self.0.pop_front())
        }
    }

    fn open_vault(dir: &TempDir) -> Arc<Vault> {
        Arc::new(Vault::new(
            dir.path().join("cache"),
            dir.path().join("pinned"),
            LIMIT,
        ))
    }

    fn unlocked_vault() -> (TempDir, Arc<Vault>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault = open_vault(&dir);
        vault.unlock(&KEY);
        (dir, vault)
    }

    async fn drain<S: Source>(source: &mut S) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(chunk) = source.chunk().await.expect("chunk") {
            out.extend_from_slice(&chunk);
        }
        out
    }

    async fn keep_cached(shelf: &Shelf, id: &str, variant: &str, facts: &[u8], body: &[u8]) {
        let facts = facts.to_vec();
        let mut rec = shelf.keep(id, variant, move || Some(facts), Chunks::new(&[body]));
        assert_eq!(drain(&mut rec).await, body);
    }

    async fn keep_download(shelf: &Shelf, id: &str, variant: &str, facts: &[u8], body: &[u8]) {
        shelf.want(id, None);
        keep_cached(shelf, id, variant, facts, body).await;
        shelf.unwant(id);
    }

    async fn read_kept(mut kept: Kept) -> (Vec<u8>, Vec<u8>) {
        let body = drain(&mut kept.source).await;
        (kept.facts, body)
    }

    #[tokio::test]
    async fn scoped_playback_and_cleanup_leave_unowned_downloads_in_place() {
        let (dir, vault) = unlocked_vault();
        let legacy = vault.shelf(PROVIDER);
        keep_download(&legacy, "same", "best", b"old", b"unowned").await;
        assert!(legacy.clone().for_account("").is_none());
        let account = vault.shelf(PROVIDER).for_account("a").unwrap();
        assert!(!account.holds("same"));
        assert!(account.find("same", "best").await.is_none());
        keep_download(&account, "same", "best", b"new", b"owned").await;
        account.forget_downloads();
        assert!(!account.holds("same"));
        let reopened = open_vault(&dir);
        reopened.unlock(&KEY);
        let kept = reopened.shelf(PROVIDER).find("same", "best").await.unwrap();
        assert_eq!(
            read_kept(kept).await,
            (b"old".to_vec(), b"unowned".to_vec())
        );
    }

    #[tokio::test]
    async fn two_accounts_isolate_same_id_and_survive_cached_and_downloaded_purge() {
        let (_dir, vault) = unlocked_vault();
        let a = vault.shelf(PROVIDER).within("acct-a");
        let b = vault.shelf(PROVIDER).within("acct-b");

        keep_cached(&a, "trk1", "best", b"a-cache-facts", b"a-cache-body").await;
        keep_download(&a, "trk1", "best", b"a-pin-facts", b"a-pin-body").await;
        keep_cached(&b, "trk1", "best", b"b-cache-facts", b"b-cache-body").await;
        keep_download(&b, "trk1", "best", b"b-pin-facts", b"b-pin-body").await;

        let usage_a = a.usage();
        let usage_b = b.usage();
        assert!(usage_a.0 > 0 && usage_a.1 > 0);
        assert!(usage_b.0 > 0 && usage_b.1 > 0);
        assert_eq!(
            vault.usage(),
            (usage_a.0 + usage_b.0, usage_a.1 + usage_b.1)
        );
        assert!(vault.holds_downloads());
        assert_eq!(
            read_kept(a.find("trk1", "other").await.expect("a download")).await,
            (b"a-pin-facts".to_vec(), b"a-pin-body".to_vec())
        );
        assert_eq!(
            read_kept(b.find("trk1", "other").await.expect("b download")).await,
            (b"b-pin-facts".to_vec(), b"b-pin-body".to_vec())
        );

        a.forget_cache();
        assert!(!a.caches("trk1", "best"));
        assert!(a.holds("trk1"));
        assert_eq!(a.usage(), (0, usage_a.1));
        assert!(b.caches("trk1", "best") && b.holds("trk1"));
        assert_eq!(b.usage(), usage_b);

        a.forget_downloads();
        assert!(!a.holds("trk1"));
        assert!(a.find("trk1", "best").await.is_none());
        assert_eq!(a.usage(), (0, 0));
        assert_eq!(vault.usage(), usage_b);
        assert!(vault.holds_downloads());

        assert!(b.holds("trk1") && b.caches("trk1", "best"));
        assert_eq!(
            read_kept(b.find("trk1", "other").await.expect("b download survives")).await,
            (b"b-pin-facts".to_vec(), b"b-pin-body".to_vec())
        );
        b.discard("trk1");
        assert!(!b.holds("trk1") && b.caches("trk1", "best"));
        assert_eq!(
            read_kept(b.find("trk1", "best").await.expect("b cache survives")).await,
            (b"b-cache-facts".to_vec(), b"b-cache-body".to_vec())
        );
        assert!(!vault.holds_downloads());
    }

    #[test]
    fn a_slow_move_keeps_its_ticket_and_a_failed_spawn_releases_it() {
        let (_dir, vault) = unlocked_vault();
        let shelf = vault.shelf(PROVIDER).within("owner");
        let first = shelf.demotion("song").unwrap();
        assert!(shelf.demotion("song").is_none());
        drop(first);
        let retry = shelf.demotion("song").unwrap();
        shelf.claim("song");
        let newer = shelf.demotion("song").unwrap();
        drop(retry);
        assert!(shelf.demotion("song").is_none());
        drop(newer);
        assert!(!shelf.demoting("song"));
    }

    #[tokio::test]
    async fn scoped_purges_fence_late_writes_and_demotions_without_affecting_other_account() {
        let (_dir, vault) = unlocked_vault();
        let a = vault.shelf(PROVIDER).within("acct-a");
        let b = vault.shelf(PROVIDER).within("acct-b");

        keep_download(&a, "demote-me", "best", b"a-demote", b"a-demote-body").await;
        keep_download(&b, "demote-me", "best", b"b-demote", b"b-demote-body").await;
        let demotion_a = a.demotion("demote-me").unwrap();
        let demotion_b = b.demotion("demote-me").unwrap();

        let mut cache_a = a.keep(
            "late-cache",
            "best",
            || Some(b"a-c".to_vec()),
            Chunks::new(&[b"a1", b"a2"]),
        );
        let mut cache_b = b.keep(
            "late-cache",
            "best",
            || Some(b"b-c".to_vec()),
            Chunks::new(&[b"b1", b"b2"]),
        );
        assert_eq!(
            cache_a.chunk().await.expect("a1"),
            Some(Bytes::from_static(b"a1"))
        );
        assert_eq!(
            cache_b.chunk().await.expect("b1"),
            Some(Bytes::from_static(b"b1"))
        );

        a.want("late-pin", None);
        b.want("late-pin", None);
        let mut pin_a = a.keep(
            "late-pin",
            "best",
            || Some(b"a-p".to_vec()),
            Chunks::new(&[b"a3", b"a4"]),
        );
        let mut pin_b = b.keep(
            "late-pin",
            "best",
            || Some(b"b-p".to_vec()),
            Chunks::new(&[b"b3", b"b4"]),
        );
        assert_eq!(
            pin_a.chunk().await.expect("a3"),
            Some(Bytes::from_static(b"a3"))
        );
        assert_eq!(
            pin_b.chunk().await.expect("b3"),
            Some(Bytes::from_static(b"b3"))
        );

        a.forget_cache();
        a.forget_downloads();
        assert!(!a.demoting("demote-me"));
        assert!(b.demoting("demote-me"));
        a.want("late-pin", None);

        assert_eq!(drain(&mut cache_a).await, b"a2");
        assert_eq!(drain(&mut cache_b).await, b"b2");
        assert_eq!(drain(&mut pin_a).await, b"a4");
        assert_eq!(drain(&mut pin_b).await, b"b4");
        a.unwant("late-pin");
        b.unwant("late-pin");
        a.demote(demotion_a, |_| Some("best".to_owned()));
        b.demote(demotion_b, |_| Some("best".to_owned()));

        assert!(!a.caches("late-cache", "best"));
        assert!(!a.holds("late-pin"));
        assert!(!a.holds("demote-me") && !a.caches("demote-me", "best"));
        assert_eq!(a.usage(), (0, 0));

        assert!(b.caches("late-cache", "best"));
        assert_eq!(
            read_kept(b.find("late-cache", "best").await.expect("b late cache")).await,
            (b"b-c".to_vec(), b"b1b2".to_vec())
        );
        assert!(b.holds("late-pin"));
        assert_eq!(
            read_kept(b.find("late-pin", "any").await.expect("b late pin")).await,
            (b"b-p".to_vec(), b"b3b4".to_vec())
        );
        assert!(!b.holds("demote-me") && b.caches("demote-me", "best"));
        assert_eq!(
            read_kept(b.find("demote-me", "best").await.expect("b demoted")).await,
            (b"b-demote".to_vec(), b"b-demote-body".to_vec())
        );
    }

    #[test]
    fn a_failed_clear_keeps_the_list_and_the_key_private_until_retry() {
        let dir = tempfile::tempdir().unwrap();
        let vault = open_vault(&dir);
        let shelf = vault.shelf(PROVIDER).within("acct-a");
        shelf.forget_downloads();
        let owed = dir.path().join("pinned").join(OWED);
        let recorded = fs::read(&owed).unwrap();
        // An unreadable list cannot be treated as an empty one.
        fs::write(&owed, [0xff]).unwrap();
        assert!(!vault.unlock(&KEY));
        assert!(!vault.unlocked());
        assert!(vault.unlocking());
        assert!(owed.exists());
        fs::write(&owed, recorded).unwrap();
        assert!(vault.unlock(&KEY));
        assert!(vault.unlocked());
        assert!(!vault.unlocking());
        assert!(!owed.exists());
    }

    #[test]
    fn interrupted_append_keeps_the_last_complete_clear_list() {
        let dir = tempfile::tempdir().unwrap();
        let vault = open_vault(&dir);
        vault.owe_clear(Place::Cache, PROVIDER, "first").unwrap();
        let base = vault.base(Place::Cache);
        let before = fs::read(base.join(OWED)).unwrap();
        assert!(
            Vault::append_clear(base, OWED, |file| {
                file.write_all(b"musicat\t\t\"partial")?;
                bail!("simulated short write")
            })
            .is_err()
        );
        assert_eq!(fs::read(base.join(OWED)).unwrap(), before);
        vault.owe_clear(Place::Cache, PROVIDER, "second").unwrap();
        assert!(vault.unlock(&KEY));
    }

    #[tokio::test]
    async fn release_requires_a_readable_unpaused_shelf() {
        let (_dir, vault) = unlocked_vault();
        let shelf = vault.shelf(PROVIDER).within("owner");
        assert!(!shelf.download_present("track").unwrap());
        shelf.want("track", None);
        assert!(shelf.download_present("track").is_err());
        shelf.unwant("track");
        keep_download(&shelf, "track", "best", b"facts", b"audio").await;
        let request = Path::new("clear");
        vault.pause_audio(request, PROVIDER, &["owner".into()], false);
        assert!(shelf.download_present("track").is_err());
        vault.resume_downloads(request);
        assert!(shelf.download_present("track").unwrap());
        shelf.discard("track");
        assert!(!shelf.download_present("track").unwrap());
        let plain = shelf.plain();
        let index = plain.index_path("track");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(&index, b"damaged").unwrap();
        assert!(plain.download_present("track").is_err());
        assert!(index.exists());
    }

    #[tokio::test]
    async fn queued_cache_clears_hide_only_the_selected_cache() {
        let (_dir, vault) = unlocked_vault();
        let a = vault.shelf(PROVIDER).within("a");
        let b = vault.shelf(PROVIDER).within("b");
        for shelf in [&a, &b] {
            keep_cached(shelf, "cached", "best", b"facts", b"cached").await;
        }
        keep_download(&a, "pinned", "best", b"facts", b"pinned").await;
        let first = a.clone().defer_cache_clear();
        let second = a.clone().defer_cache_clear();
        assert!(a.find("cached", "best").await.is_none());
        assert!(b.find("cached", "best").await.is_some());
        assert!(a.open_pinned("pinned").is_some());
        first();
        assert!(a.cache_paused());
        second();
        assert!(!a.cache_paused());
        assert!(a.find("cached", "best").await.is_none());
    }

    #[tokio::test]
    async fn returning_owner_cannot_open_attached_audio_while_sign_out_waits() {
        let (_dir, vault) = unlocked_vault();
        for owner in ["a", "b"] {
            let shelf = vault.shelf(PROVIDER).within(owner);
            keep_cached(&shelf, "cached", "best", b"facts", b"cached").await;
            keep_download(&shelf, "pinned", "best", b"facts", b"pinned").await;
        }
        let request = Path::new("logout");
        vault.pause_audio(request, PROVIDER, &["a".into()], true);
        let a = vault.shelf(PROVIDER).within("a");
        let b = vault.shelf(PROVIDER).within("b");
        assert!(!a.caches("cached", "best") && !a.may_hold("pinned"));
        assert!(a.find("cached", "best").await.is_none());
        assert!(a.find("pinned", "best").await.is_none());
        assert!(a.open_pinned("pinned").is_none());
        assert!(b.find("cached", "best").await.is_some());
        assert!(b.open_pinned("pinned").is_some());

        a.try_forget_cache().unwrap();
        vault.resume_caches(request);
        vault.pause_audio(request, PROVIDER, &["a".into()], true);
        keep_cached(&a, "fresh", "best", b"facts", b"new").await;
        assert!(a.find("fresh", "best").await.is_some());
        assert!(a.open_pinned("pinned").is_none());
        a.try_forget_downloads().unwrap();
        vault.resume_downloads(request);
        assert!(!a.holds("pinned"));
        keep_download(&a, "pinned", "best", b"facts", b"new").await;
        assert!(a.open_pinned("pinned").is_some());
    }

    #[test]
    fn overlapping_cache_retries_only_pause_their_own_account() {
        let dir = tempfile::tempdir().unwrap();
        let vault = open_vault(&dir);
        vault.unlock(&KEY);
        let a = vault.shelf(PROVIDER).within("a");
        let b = vault.shelf(PROVIDER).within("b");
        let can_cache = |shelf: &Shelf| {
            shelf
                .begin(Place::Cache, "id", "best", Box::new(|| None))
                .unwrap()
                .is_some()
        };
        for request in ["first", "second"] {
            vault.pause_audio(Path::new(request), PROVIDER, &["a".into()], true);
        }
        vault.resume_caches(Path::new("first"));
        assert!(!can_cache(&a));
        assert!(can_cache(&b));
        vault.resume_caches(Path::new("second"));
        assert!(can_cache(&a));
    }

    #[tokio::test]
    async fn a_legacy_leading_tab_is_part_of_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let vault = open_vault(&dir);
        vault.unlock(&KEY);
        for owner in ["\towner", "owner"] {
            keep_download(
                &vault.shelf(PROVIDER).within(owner),
                "id",
                "best",
                b"a",
                b"bytes",
            )
            .await;
        }
        let base = dir.path().join("pinned");
        fs::write(base.join(OWED), format!("{PROVIDER}\t\towner\n")).unwrap();
        let reopened = open_vault(&dir);
        assert!(reopened.unlock(&KEY));
        assert!(!reopened.shelf(PROVIDER).within("\towner").holds("id"));
        assert!(reopened.shelf(PROVIDER).within("owner").holds("id"));
    }

    #[tokio::test]
    async fn deferred_clear_round_trips_scope_delimiters_without_injecting_an_owner() {
        let dir = tempfile::tempdir().unwrap();
        let scope = format!("a\r\n{PROVIDER}\tb");
        let vault = open_vault(&dir);
        vault.unlock(&KEY);
        for owner in [scope.as_str(), "b"] {
            keep_download(
                &vault.shelf(PROVIDER).within(owner),
                "trk1",
                "best",
                b"a",
                b"bytes",
            )
            .await;
        }
        let locked = open_vault(&dir);
        locked
            .shelf(PROVIDER)
            .within(&scope)
            .try_forget_downloads()
            .unwrap();
        assert!(dir.path().join("pinned").join(OWED_V2).exists());
        assert!(!dir.path().join("pinned").join(OWED).exists());
        assert!(locked.unlock(&KEY));
        assert!(!locked.shelf(PROVIDER).within(scope).holds("trk1"));
        assert!(locked.shelf(PROVIDER).within("b").holds("trk1"));
    }

    #[test]
    fn a_locked_clear_must_identify_the_folder_it_will_remove() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(Vault::new(
            dir.path().join("cache"),
            dir.path().join("pinned"),
            0,
        ));
        let shelf = vault.shelf(PROVIDER);
        assert!(shelf.try_forget_cache().is_err());
        assert!(shelf.try_forget_downloads().is_err());
        assert!(
            shelf
                .clone()
                .within("owner")
                .plain()
                .try_forget_downloads()
                .is_err()
        );
        let scoped = shelf.within("owner");
        scoped.try_forget_cache().unwrap();
        scoped.try_forget_downloads().unwrap();
        for place in [Place::Cache, Place::Pinned] {
            assert!(vault.base(place).join(OWED).is_file());
        }
    }

    #[tokio::test]
    async fn locked_scoped_purges_settle_before_waiters_wake_on_unlock() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let vault = open_vault(&dir);
            vault.unlock(&KEY);
            let a = vault.shelf(PROVIDER).within("acct-a");
            let b = vault.shelf(PROVIDER).within("acct-b");
            keep_cached(&a, "trk1", "best", b"a-c", b"a-cache-bytes").await;
            keep_download(&a, "trk1", "best", b"a-p", b"a-pin-bytes").await;
            keep_cached(&b, "trk1", "best", b"b-c", b"b-cache-bytes").await;
            keep_download(&b, "trk1", "best", b"b-p", b"b-pin-bytes").await;
        }

        {
            let locked = open_vault(&dir);
            let a = locked.shelf(PROVIDER).within("acct-a");
            assert!(!locked.unlocked() && locked.unlocking());
            assert_eq!(a.usage(), (0, 0));
            assert!(!a.holds("trk1") && a.may_hold("trk1"));
            a.forget_cache();
            a.forget_downloads();
            assert!(dir.path().join("cache").join(OWED).is_file());
            assert!(dir.path().join("pinned").join(OWED).is_file());
            locked.stay_locked();
            assert!(!locked.unlocking());
        }

        let reopened = open_vault(&dir);
        let a = reopened.shelf(PROVIDER).within("acct-a");
        let b = reopened.shelf(PROVIDER).within("acct-b");
        let waiting = {
            let a = a.clone();
            tokio::spawn(async move { a.find("trk1", "best").await })
        };
        tokio::task::yield_now().await;
        reopened.unlock(&KEY);

        assert!(waiting.await.expect("waiter").is_none());
        assert!(!a.holds("trk1") && !a.caches("trk1", "best"));
        assert_eq!(a.usage(), (0, 0));
        assert!(!dir.path().join("cache").join(OWED).exists());
        assert!(!dir.path().join("pinned").join(OWED).exists());

        assert!(b.holds("trk1") && b.caches("trk1", "best"));
        assert_eq!(
            read_kept(b.find("trk1", "other").await.expect("b download")).await,
            (b"b-p".to_vec(), b"b-pin-bytes".to_vec())
        );
        b.discard("trk1");
        assert_eq!(
            read_kept(b.find("trk1", "best").await.expect("b cache")).await,
            (b"b-c".to_vec(), b"b-cache-bytes".to_vec())
        );
    }
}
