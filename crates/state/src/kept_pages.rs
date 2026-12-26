//! Home's feed and complete playlist pages, kept in `cache.sqlite` between runs so a revisit or
//! a restart shows them at once while the provider is asked again behind them. Each is filed
//! under the provider and the signed-in account, so another account never reads them, and a
//! Musicat account's id is its project's own user id, so two projects never share one.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use music::ItemId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use storage::Cache;

use crate::{Session, SessionState};

/// Where Home's feed is kept, ahead of `<provider>/<account>`.
const HOME: &str = "home-feed-v1/";
/// Where complete playlists are kept, ahead of `<provider>/<account>/<playlist>`.
const PLAYLISTS: &str = "playlist-v1/";

/// How long a kept feed may stand in for the provider's, and how long one nobody opened stays.
const HOME_KEEP: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// How many feeds stay on disk at most, one per provider and account.
const HOME_COUNT: usize = 8;
/// How long a playlist nobody opened stays on disk.
const PLAYLIST_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// How many playlists stay on disk at most, the ones opened last.
const PLAYLIST_COUNT: usize = 100;
/// How much text every kept feed together, and every kept playlist together, may take.
const BYTES: usize = 32 * 1024 * 1024;
/// A single page larger than this is not kept: a playlist of several thousand songs is asked
/// for whole every time rather than crowd the others out.
const ENTRY_BYTES: usize = 4 * 1024 * 1024;

/// Moves on every time pages are dropped, so a write asked for before that is turned away.
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// Held across every write and drop, so a write that passed its checks lands before a drop that
/// comes after it. It holds the drops whose rows may still be on disk, so neither an older copy
/// is read nor a newer write is erased by them.
static WRITES: Mutex<Option<Fences>> = Mutex::new(None);
/// Counts handles and single drops, so each can be told to come before or after the other.
static SERIAL: AtomicU64 = AtomicU64::new(0);

/// One kept page: where it is filed and the epoch it was asked for in.
#[derive(Clone)]
pub(crate) struct Kept {
    cache: Cache,
    key: String,
    /// The provider and account the page belongs to, which is what signing out drops.
    scope: String,
    epoch: u64,
    /// When the handle was made, against the serial a drop of its page was made at.
    made: u64,
}

/// What has been dropped this run, as `WRITES` holds it.
#[derive(Default)]
struct Fences {
    /// For each page dropped on its own, when it was dropped, so a write through a handle made
    /// before that is turned away.
    dropped: HashMap<String, Dropped>,
    /// The drops of an account's pages, or of every page, whose rows may still be on disk.
    purges: Vec<Purge>,
}

/// A drop of every page under `prefixes` not yet done on disk. Until it is, no page under them
/// is read, and the first write to one does it first, so the drop that follows never erases it.
struct Purge {
    id: u64,
    prefixes: Vec<String>,
}

/// A page dropped on its own this run: the serial it was dropped at, and whether its row has left
/// sqlite yet. Until it has, no handle reads the page, and the first write through a newer handle
/// removes the row before writing its own, so the removal that follows never erases it.
#[derive(Clone, Copy)]
struct Dropped {
    at: u64,
    removed: bool,
}

/// A page as it is written, with the time it was read from the provider.
#[derive(Serialize, Deserialize)]
struct Stamped<T> {
    saved: i64,
    value: T,
}

impl Kept {
    /// Home's feed for the signed-in account, or the stored one while it signs back in or
    /// carries on offline. `None` signed out or on a local-only run.
    pub(crate) fn home(session: &Session) -> Option<Self> {
        let scope = scope(session)?;
        Some(Self::new(format!("{HOME}{scope}"), scope))
    }

    /// Home's feed for the stored account while it signs back in or carries on offline, which
    /// can go up before the provider answers. `None` once signed in, and for a provider that
    /// cannot tell which account is stored.
    pub(crate) fn stored_home(session: &Session) -> Option<Self> {
        let pending = matches!(
            session.state(),
            SessionState::Restoring | SessionState::Offline(_)
        );
        pending.then(|| Self::home(session)).flatten()
    }

    /// The playlist `id` of the signed-in account. `None` signed out, for a local playlist, or
    /// on a local-only run.
    pub(crate) fn playlist(session: &Session, id: &ItemId) -> Option<Self> {
        if id.is_local() {
            return None;
        }
        let scope = scope(session)?;
        Some(Self::new(
            format!("{PLAYLISTS}{scope}/{}", id.as_str()),
            scope,
        ))
    }

    fn new(key: String, scope: String) -> Self {
        Self {
            cache: Cache::standard(),
            key,
            scope,
            epoch: EPOCH.load(Ordering::SeqCst),
            made: SERIAL.fetch_add(1, Ordering::SeqCst),
        }
    }

    /// The provider and account the page belongs to.
    pub(crate) fn scope(&self) -> &str {
        &self.scope
    }

    /// Whether nothing was dropped since the page was asked for, neither every page nor this
    /// one, so what was read for it may still go on screen.
    pub(crate) fn current(&self) -> bool {
        self.current_in(&writes())
    }

    /// [`current`](Self::current) against the drops of single pages, for a caller that already
    /// holds them.
    fn current_in(&self, fences: &Option<Fences>) -> bool {
        let gone = fences
            .as_ref()
            .and_then(|fences| fences.dropped.get(&self.key))
            .is_some_and(|dropped| dropped.at > self.made);
        EPOCH.load(Ordering::SeqCst) == self.epoch && !gone
    }

    /// The page as it was kept, with the time it was read, unless it is older than its kind
    /// allows or no longer parses. This blocks on sqlite.
    pub(crate) fn read<T: DeserializeOwned>(&self) -> Option<(i64, T)> {
        if self.removing(&writes()) {
            return None;
        }
        let read = self.cache.read(&self.key, |text| {
            serde_json::from_str::<Stamped<T>>(text).ok()
        });
        let stamped = match read {
            Ok(found) => found.flatten()?,
            Err(error) => {
                log::warn!("kept pages: cannot read {}: {error:#}", self.kind());
                return None;
            }
        };
        let keep = match self.key.starts_with(HOME) {
            true => HOME_KEEP,
            false => PLAYLIST_KEEP,
        };
        (now().saturating_sub(stamped.saved) < keep.as_secs() as i64)
            .then_some((stamped.saved, stamped.value))
    }

    /// Keeps `value` as the page, then drops what the limits leave no room for, unless pages
    /// were dropped since this one was asked for. This blocks on sqlite.
    pub(crate) fn keep<T: Serialize>(&self, value: &T) {
        let saved = now();
        let text = match serde_json::to_string(&Stamped { saved, value }) {
            Ok(text) => text,
            Err(error) => {
                log::warn!("kept pages: cannot write {}: {error:#}", self.kind());
                return;
            }
        };
        let mut writing = writes();
        if !self.current_in(&writing) {
            return;
        }
        if !self.run_purges(&mut writing) {
            return;
        }
        self.remove_dropped(&mut writing);
        if text.len() > ENTRY_BYTES {
            self.drop_entry();
            return;
        }
        let (prefix, keep, count) = match self.key.starts_with(HOME) {
            true => (HOME, HOME_KEEP, HOME_COUNT),
            false => (PLAYLISTS, PLAYLIST_KEEP, PLAYLIST_COUNT),
        };
        let written = self.cache.write(&self.key, &text, saved).and_then(|()| {
            self.cache
                .trim(prefix, saved - keep.as_secs() as i64, count, BYTES)
        });
        if let Err(error) = written {
            log::warn!("kept pages: cannot keep {}: {error:#}", self.kind());
        }
    }

    /// Drops the page, which an edit, a deletion or a removal from the library calls for. A read
    /// or write through any handle made before this call is turned away from now on, so an
    /// older copy never comes back, while a handle made after it works. Answers the removal from
    /// sqlite, to run off the main thread.
    pub(crate) fn forget(self) -> impl FnOnce() + Send + 'static {
        {
            let mut writing = writes();
            let at = SERIAL.fetch_add(1, Ordering::SeqCst);
            let dropped = Dropped { at, removed: false };
            writing
                .get_or_insert_with(Fences::default)
                .dropped
                .insert(self.key.clone(), dropped);
        }
        move || self.remove_dropped(&mut writes())
    }

    /// Whether the page was dropped, on its own or with its account, and its row may still be
    /// in sqlite, so reading it now could bring back the copy that was dropped.
    fn removing(&self, fences: &Option<Fences>) -> bool {
        let Some(fences) = fences else {
            return false;
        };
        let alone = fences
            .dropped
            .get(&self.key)
            .is_some_and(|dropped| !dropped.removed);
        alone || fences.purges.iter().any(|purge| purge.covers(&self.key))
    }

    /// Does every pending drop of the page's account or of every page now, ahead of a write,
    /// so the drop never erases what is written after it. A drop that fails stays pending, and
    /// the answer is false then, so the write is left out rather than erased by a later retry.
    fn run_purges(&self, fences: &mut Option<Fences>) -> bool {
        let Some(fences) = fences else {
            return true;
        };
        fences
            .purges
            .retain(|purge| !(purge.covers(&self.key) && purge.run(&self.cache)));
        !fences.purges.iter().any(|purge| purge.covers(&self.key))
    }

    /// Takes the row of a dropped page out of sqlite once, whichever of the drop and a newer
    /// write gets there first, so a row written after it is never erased.
    fn remove_dropped(&self, fences: &mut Option<Fences>) {
        let Some(entry) = fences
            .as_mut()
            .and_then(|fences| fences.dropped.get_mut(&self.key))
        else {
            return;
        };
        if entry.removed {
            return;
        }
        self.drop_entry();
        entry.removed = true;
    }

    fn drop_entry(&self) {
        if let Err(error) = self.cache.forget_exactly(&self.key) {
            log::warn!("kept pages: cannot drop {}: {error:#}", self.kind());
        }
    }

    fn kind(&self) -> &'static str {
        match self.key.starts_with(HOME) {
            true => "a home feed",
            false => "a playlist",
        }
    }
}

/// Turns away every write asked for until now, at once, and answers the drop of the pages of
/// `scope`, or of every page when it is `None`, to run off the main thread. Signing out passes
/// the account's scope and clearing the cache passes `None`.
pub(crate) fn forget(scope: Option<String>) -> impl FnOnce() + Send + 'static {
    forget_in(Cache::standard(), scope)
}

/// Turns away every write asked for until now and answers the drop of the playlist pages of
/// `scope` that were read through the account connected beside it, to run off the main thread.
/// Ending that connection passes the scope of the account that made it: its private playlists
/// must not stay readable on this device once the sign-in that showed them is gone.
pub(crate) fn forget_linked(scope: &str) -> impl FnOnce() + Send + 'static {
    purge(Cache::standard(), linked_prefixes(scope))
}

/// The keys the pages of `scope`'s connected account are filed under. The linked id's own text
/// is asked of the id type, which alone knows it.
fn linked_prefixes(scope: &str) -> Vec<String> {
    let linked = ItemId::linked("");
    vec![format!("{PLAYLISTS}{scope}/{}", linked.as_str())]
}

/// [`forget`] for the pages kept in `cache`.
fn forget_in(cache: Cache, scope: Option<String>) -> impl FnOnce() + Send + 'static {
    let prefixes = match &scope {
        Some(scope) => vec![format!("{HOME}{scope}"), format!("{PLAYLISTS}{scope}/")],
        None => vec![HOME.to_owned(), PLAYLISTS.to_owned()],
    };
    purge(cache, prefixes)
}

/// Fences off every page filed under one of `prefixes` at once and answers their removal from
/// `cache`.
fn purge(cache: Cache, prefixes: Vec<String>) -> impl FnOnce() + Send + 'static {
    let id = SERIAL.fetch_add(1, Ordering::SeqCst);
    {
        let mut writing = writes();
        EPOCH.fetch_add(1, Ordering::SeqCst);
        writing
            .get_or_insert_with(Fences::default)
            .purges
            .push(Purge { id, prefixes });
    }
    move || {
        let mut writing = writes();
        let Some(fences) = writing.as_mut() else {
            return;
        };
        fences
            .purges
            .retain(|purge| !(purge.id == id && purge.run(&cache)));
    }
}

impl Purge {
    /// Whether the page filed under `key` goes with this drop.
    fn covers(&self, key: &str) -> bool {
        self.prefixes.iter().any(|prefix| key.starts_with(prefix))
    }

    /// Drops the pages from `cache`, answering whether every one went.
    fn run(&self, cache: &Cache) -> bool {
        self.prefixes
            .iter()
            .fold(true, |done, prefix| match cache.forget_exactly(prefix) {
                Ok(()) => done,
                Err(error) => {
                    log::warn!("kept pages: cannot drop kept pages: {error:#}");
                    false
                }
            })
    }
}

/// `<provider>/<account>` for one streaming account, shared across kept pages and the caches
/// that scope themselves to the same owner.
pub(crate) fn scope_of(provider: &str, account: &str) -> String {
    format!("{provider}/{account}")
}

/// `<provider>/<account>` for the account of a streaming run: the signed-in one, or the stored
/// one while it signs back in or carries on offline, never one guessed from what was kept.
fn scope(session: &Session) -> Option<String> {
    if session.local_only() {
        return None;
    }
    let provider = session.provider_slug()?;
    let account = session.saved_account()?;
    Some(scope_of(provider, &account))
}

fn writes() -> MutexGuard<'static, Option<Fences>> {
    WRITES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ending_a_connection_drops_only_the_pages_read_through_it() {
        let purge = Purge {
            id: 0,
            prefixes: linked_prefixes("musicat-account/first"),
        };
        let page = |scope: &str, id: ItemId| format!("{PLAYLISTS}{scope}/{}", id.as_str());
        assert!(purge.covers(&page("musicat-account/first", ItemId::linked("PLprivate"))));
        assert!(purge.covers(&page("musicat-account/first", ItemId::linked("LM"))));
        // the same playlist read as a guest, and the account's own playlists, stay
        assert!(!purge.covers(&page(
            "musicat-account/first",
            ItemId::provider("PLprivate")
        )));
        assert!(!purge.covers(&page(
            "musicat-account/first",
            ItemId::provider("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11")
        )));
        // and so do another account's pages
        assert!(!purge.covers(&page("musicat-account/second", ItemId::linked("PLprivate"))));
    }
}
