//! One lock per playlist that a write holds for the length of one read and one write, so an
//! import writing a playlist in short steps and the listener's own edit of it take turns
//! instead of one refusing the other.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use music::ItemId;
use tokio::sync::{Mutex as Lock, OwnedMutexGuard};

/// The locks of the playlists being written now. A lock nobody holds or waits on is dropped.
static GATES: LazyLock<Mutex<HashMap<ItemId, Weak<Lock<()>>>>> = LazyLock::new(Mutex::default);

/// Held while a write to some playlists runs. Dropping it lets the next writer go.
pub(crate) struct Held {
    _guards: Vec<OwnedMutexGuard<()>>,
}

/// Waits until no other write holds any of `playlists`, then holds them all. Playlists are
/// taken in one order so two writers of the same pair never wait on each other.
pub(crate) async fn hold(playlists: &[ItemId]) -> Held {
    let mut ids: Vec<&ItemId> = playlists.iter().collect();
    ids.sort();
    ids.dedup();
    let locks: Vec<Arc<Lock<()>>> = {
        let mut gates = GATES.lock().unwrap_or_else(PoisonError::into_inner);
        gates.retain(|_, lock| lock.strong_count() > 0);
        ids.into_iter()
            .map(|id| {
                if let Some(lock) = gates.get(id).and_then(Weak::upgrade) {
                    return lock;
                }
                let lock = Arc::new(Lock::new(()));
                gates.insert(id.clone(), Arc::downgrade(&lock));
                lock
            })
            .collect()
    };
    let mut held = Vec::with_capacity(locks.len());
    for lock in locks {
        held.push(lock.lock_owned().await);
    }
    Held { _guards: held }
}
