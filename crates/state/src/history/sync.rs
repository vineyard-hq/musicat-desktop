//! Cross-device listening history sync runner over [`music::features::HistorySync`].
//!
//! Drains one account's durable pending outbox in order, reconciles server snapshots and
//! generation conflicts, and returns the updated merged Recents list for that account.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result};
use music::features::HistorySync;
use music::sync::{HISTORY_BATCH_LIMIT, HistorySnapshot, StaleHistory};

use super::store::{Entry, LoadMode, PendingOp, Store};

/// Maximum consecutive stale-generation conflict retries per sync pass before falling back to
/// the normal retry backoff.
const MAX_STALE_RETRIES: usize = 3;

/// Result of one completed sync pass for an account scope.
pub(super) struct SyncOutcome {
    pub(super) entries: Vec<Entry>,
    pub(super) has_pending: bool,
    pub(super) cancelled: bool,
}

impl SyncOutcome {
    fn cancelled() -> Self {
        Self {
            entries: Vec::new(),
            has_pending: false,
            cancelled: true,
        }
    }
}

/// Drains pending history mutations for `scope` against `api` and, when `pull_remote` is true,
/// reconciles the remote snapshot into local storage. Stops cleanly between steps if `cancelled`
/// is set.
pub(super) async fn sync_scope(
    store: Store,
    scope: String,
    api: Arc<dyn HistorySync>,
    pull_remote: bool,
    cancelled: Arc<AtomicBool>,
) -> Result<SyncOutcome> {
    let is_cancelled = || cancelled.load(Ordering::Acquire);
    if is_cancelled() {
        return Ok(SyncOutcome::cancelled());
    }

    blocking(&store, &scope, |store, scope| {
        store.set_supported(scope, true)
    })
    .await?;

    let mut already_pulled = false;
    let mut stale_retries = 0usize;

    loop {
        if is_cancelled() {
            return Ok(SyncOutcome::cancelled());
        }
        let ops = blocking(&store, &scope, |store, scope| {
            store.next_pending(scope, HISTORY_BATCH_LIMIT)
        })
        .await?;
        if is_cancelled() {
            return Ok(SyncOutcome::cancelled());
        }
        let Some(first) = ops.first() else {
            break;
        };
        match first {
            PendingOp::Clear { seq } => {
                let seq = *seq;
                let generation = api.clear_history().await?;
                blocking(&store, &scope, move |store, scope| {
                    store.ack_pending(scope, &[seq], Some(generation))
                })
                .await?;
                stale_retries = 0;
            }
            PendingOp::Delete { seq, id } => {
                let seq = *seq;
                let id = id.clone();
                let claim_id = id.clone();
                if !blocking(&store, &scope, move |store, scope| {
                    store.claim_delete(scope, seq, &claim_id)
                })
                .await?
                {
                    continue;
                }
                if is_cancelled() {
                    return Ok(SyncOutcome::cancelled());
                }
                let generation = api.delete_history_entry(&id).await?;
                blocking(&store, &scope, move |store, scope| {
                    store.ack_pending(scope, &[seq], Some(generation))
                })
                .await?;
                stale_retries = 0;
            }
            PendingOp::Push { .. } => {
                let mut candidates = Vec::new();
                let mut ineligible = Vec::new();
                for op in ops {
                    let PendingOp::Push { seq, entry } = op else {
                        break;
                    };
                    if api.syncs_track(&entry.track) {
                        candidates.push((seq, *entry));
                    } else {
                        ineligible.push((seq, entry.id));
                    }
                }
                if !ineligible.is_empty() {
                    blocking(&store, &scope, move |store, scope| {
                        for (seq, id) in ineligible {
                            store.drop_ineligible_push(scope, seq, &id)?;
                        }
                        Ok(())
                    })
                    .await?;
                }
                if candidates.is_empty() {
                    continue;
                }
                let generation =
                    blocking(&store, &scope, |store, scope| store.generation(scope)).await?;
                if is_cancelled() {
                    return Ok(SyncOutcome::cancelled());
                }
                let Some(generation) = generation else {
                    let snapshot = api.history().await?;
                    if !reconcile_snapshot_if_active(&store, &scope, snapshot, &cancelled).await? {
                        return Ok(SyncOutcome::cancelled());
                    }
                    already_pulled = true;
                    continue;
                };
                let Some(claimed) = blocking(&store, &scope, move |store, scope| {
                    store.claim_pushes(scope, candidates)
                })
                .await?
                else {
                    continue;
                };
                if is_cancelled() {
                    return Ok(SyncOutcome::cancelled());
                }
                match api.push_history(generation, &claimed.entries).await {
                    Ok(new_generation) => {
                        blocking(&store, &scope, move |store, scope| {
                            store.ack_pending(scope, &claimed.seqs, Some(new_generation))
                        })
                        .await?;
                        stale_retries = 0;
                    }
                    Err(error) if StaleHistory::of(&error) => {
                        if is_cancelled() {
                            return Ok(SyncOutcome::cancelled());
                        }
                        stale_retries += 1;
                        if stale_retries > MAX_STALE_RETRIES {
                            return Err(error);
                        }
                        let snapshot = api.history().await?;
                        if !reconcile_snapshot_if_active(&store, &scope, snapshot, &cancelled)
                            .await?
                        {
                            return Ok(SyncOutcome::cancelled());
                        }
                        already_pulled = true;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }

    if pull_remote && !already_pulled && !is_cancelled() {
        let snapshot = api.history().await?;
        if !reconcile_snapshot_if_active(&store, &scope, snapshot, &cancelled).await? {
            return Ok(SyncOutcome::cancelled());
        }
    }
    if is_cancelled() {
        return Ok(SyncOutcome::cancelled());
    }

    let (loaded, has_pending) = blocking(&store, &scope, |store, scope| {
        let loaded = store.load(scope, LoadMode::Synced)?;
        let has_pending = store.has_pending(scope)?;
        Ok((loaded, has_pending))
    })
    .await?;

    Ok(SyncOutcome {
        entries: loaded.entries,
        has_pending,
        cancelled: false,
    })
}

/// Reconciles `snapshot` into SQLite unless `cancelled` was set while the remote read was in
/// flight, preventing a cancelled sync from writing stale rows back over a newer delete or clear.
async fn reconcile_snapshot_if_active(
    store: &Store,
    scope: &str,
    snapshot: HistorySnapshot,
    cancelled: &Arc<AtomicBool>,
) -> Result<bool> {
    if cancelled.load(Ordering::Acquire) {
        return Ok(false);
    }
    let cancelled_check = cancelled.clone();
    blocking(store, scope, move |store, scope| {
        if cancelled_check.load(Ordering::Acquire) {
            return Ok(false);
        }
        // A concurrent clear may have advanced the generation. In that case the newer
        // local snapshot is still a valid result and queued refreshes must run normally.
        store.reconcile_snapshot(scope, &snapshot)?;
        Ok(!cancelled_check.load(Ordering::Acquire))
    })
    .await
}

async fn blocking<T, F>(store: &Store, scope: &str, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Store, &str) -> Result<T> + Send + 'static,
{
    let store = store.clone();
    let scope = scope.to_owned();
    tokio::task::spawn_blocking(move || work(&store, &scope))
        .await
        .context("history sync storage task failed")?
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::{Result, anyhow};
    use async_trait::async_trait;
    use music::features::HistorySync;
    use music::sync::{HISTORY_LIMIT, HistoryEntry, HistorySnapshot, StaleHistory, new_uuid};
    use music::{Track, TrackId};
    use storage::Database;

    use super::*;
    use crate::history::store::RemovedSynced;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        History,
        Push { generation: u64, ids: Vec<String> },
        Delete(String),
        Clear,
    }

    #[derive(Default)]
    struct MockState {
        generation: u64,
        items: Vec<HistoryEntry>,
        calls: Vec<Call>,
        push_failures: VecDeque<anyhow::Error>,
        /// When true, the next failed push still commits its entries on the server first,
        /// simulating a network timeout after the server accepted the write.
        commit_before_fail: bool,
        delete_failures: VecDeque<anyhow::Error>,
        /// When true, the next failed delete still removes the entry on the server first,
        /// simulating a network timeout after the server accepted the delete.
        commit_delete_before_fail: bool,
        cancel_on_syncs_track: Option<Arc<AtomicBool>>,
        cancel_on_push: Option<Arc<AtomicBool>>,
        cancel_on_history: Option<Arc<AtomicBool>>,
    }

    struct MockHistorySync {
        state: Mutex<MockState>,
    }

    impl MockHistorySync {
        fn new(generation: u64, items: Vec<HistoryEntry>) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MockState {
                    generation,
                    items,
                    ..MockState::default()
                }),
            })
        }

        fn calls(&self) -> Vec<Call> {
            self.state.lock().unwrap().calls.clone()
        }

        fn server_items(&self) -> Vec<HistoryEntry> {
            self.state.lock().unwrap().items.clone()
        }

        fn fail_next_push(&self, error: anyhow::Error, commit_first: bool) {
            let mut state = self.state.lock().unwrap();
            state.push_failures.push_back(error);
            state.commit_before_fail = commit_first;
        }

        fn fail_next_delete(&self, error: anyhow::Error, commit_first: bool) {
            let mut state = self.state.lock().unwrap();
            state.delete_failures.push_back(error);
            state.commit_delete_before_fail = commit_first;
        }

        fn remote_clear(&self) {
            let mut state = self.state.lock().unwrap();
            state.generation += 1;
            state.items.clear();
        }

        fn cancel_on_syncs_track(&self, cancelled: Arc<AtomicBool>) {
            self.state.lock().unwrap().cancel_on_syncs_track = Some(cancelled);
        }

        fn cancel_on_next_push(&self, cancelled: Arc<AtomicBool>) {
            self.state.lock().unwrap().cancel_on_push = Some(cancelled);
        }

        fn cancel_on_next_history(&self, cancelled: Arc<AtomicBool>) {
            self.state.lock().unwrap().cancel_on_history = Some(cancelled);
        }
    }

    #[async_trait]
    impl HistorySync for MockHistorySync {
        fn syncs_track(&self, track: &Track) -> bool {
            if let Some(cancelled) = self.state.lock().unwrap().cancel_on_syncs_track.take() {
                cancelled.store(true, Ordering::Release);
            }
            matches!(track.id, Some(TrackId::Provider(ref id)) if id.len() == 11)
                && !track.name.trim().is_empty()
        }

        async fn history(&self) -> Result<HistorySnapshot> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::History);
            if let Some(cancelled) = state.cancel_on_history.take() {
                cancelled.store(true, Ordering::Release);
            }
            let mut items = state.items.clone();
            items.sort_by_key(|a| std::cmp::Reverse(a.played_at_ms));
            items.truncate(HISTORY_LIMIT);
            Ok(HistorySnapshot {
                generation: state.generation,
                items,
            })
        }

        async fn push_history(&self, generation: u64, items: &[HistoryEntry]) -> Result<u64> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::Push {
                generation,
                ids: items.iter().map(|entry| entry.id.clone()).collect(),
            });
            if let Some(cancelled) = state.cancel_on_push.take() {
                cancelled.store(true, Ordering::Release);
            }
            if let Some(error) = state.push_failures.pop_front() {
                if state.commit_before_fail {
                    state.commit_before_fail = false;
                    insert_unique(&mut state.items, items);
                }
                return Err(error);
            }
            if generation != state.generation {
                return Err(anyhow!("409").context(StaleHistory));
            }
            insert_unique(&mut state.items, items);
            Ok(state.generation)
        }

        async fn delete_history_entry(&self, id: &str) -> Result<u64> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::Delete(id.to_owned()));
            if let Some(error) = state.delete_failures.pop_front() {
                if state.commit_delete_before_fail {
                    state.commit_delete_before_fail = false;
                    state.items.retain(|entry| entry.id != id);
                    state.generation += 1;
                }
                return Err(error);
            }
            state.items.retain(|entry| entry.id != id);
            state.generation += 1;
            Ok(state.generation)
        }

        async fn clear_history(&self) -> Result<u64> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::Clear);
            state.items.clear();
            state.generation += 1;
            Ok(state.generation)
        }
    }

    fn insert_unique(target: &mut Vec<HistoryEntry>, incoming: &[HistoryEntry]) {
        for entry in incoming {
            if !target.iter().any(|held| held.id == entry.id) {
                target.push(entry.clone());
            }
        }
    }

    fn catalog_track(id: &str, name: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: name.to_owned(),
            playable: true,
            artists: "Artist".into(),
            duration: Duration::from_secs(180),
            ..Track::default()
        }
    }

    fn synced_entry(id: &str, video: &str, name: &str, played_at_ms: i64) -> HistoryEntry {
        HistoryEntry {
            id: id.to_owned(),
            played_at_ms,
            track: catalog_track(video, name),
        }
    }

    fn claim_push(store: &Store, scope: &str, play: &HistoryEntry) {
        let ops = store.next_pending(scope, 10).unwrap();
        let seq = ops
            .iter()
            .find_map(|op| match op {
                PendingOp::Push { seq, entry } if entry.id == play.id => Some(*seq),
                _ => None,
            })
            .unwrap();
        assert!(
            store
                .claim_pushes(scope, vec![(seq, play.clone())])
                .unwrap()
                .is_some()
        );
    }

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(Database::at(dir.path().join("state.sqlite")));
        (dir, store)
    }

    /// Existing local `plays`, local files, stations, outside songs and invalid catalog ids are
    /// never uploaded when history sync runs.
    #[tokio::test]
    async fn never_uploads_old_local_history_or_ineligible_tracks() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";

        // Pre-existing local history and local/outside plays must stay local-only.
        store
            .save_local(
                scope,
                "musicat-account",
                &catalog_track("oldtrack111", "Old Local"),
                1_000,
            )
            .unwrap();
        store
            .save_local(
                scope,
                "local",
                &Track {
                    id: Some(TrackId::Local("C:/music/file.flac".into())),
                    name: "Local File".to_owned(),
                    ..Track::default()
                },
                2_000,
            )
            .unwrap();

        // Even if ineligible entries somehow sit in pending (e.g. offline), they are dropped
        // before any wire request.
        for bad in [
            Track {
                id: Some(TrackId::Local("C:/music/bad.flac".into())),
                name: "Bad Local".to_owned(),
                ..Track::default()
            },
            Track {
                id: Some(TrackId::Station("https://radio.example/live".to_owned())),
                name: "Bad Station".to_owned(),
                ..Track::default()
            },
            Track {
                id: Some(TrackId::outside("soundcloud", "12345")),
                name: "Bad Outside".to_owned(),
                ..Track::default()
            },
        ] {
            store
                .save_synced(
                    scope,
                    &HistoryEntry {
                        id: new_uuid().unwrap(),
                        played_at_ms: 3_000,
                        track: bad,
                    },
                )
                .unwrap();
        }

        let eligible = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "New Play", 4_000);
        store.save_synced(scope, &eligible).unwrap();

        let api = MockHistorySync::new(1, Vec::new());
        let outcome = sync_scope(
            store,
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(!outcome.has_pending);
        let server = api.server_items();
        assert_eq!(server.len(), 1);
        assert_eq!(server[0].id, eligible.id);
        // Display merges the synced play with the pre-existing local plays without uploading them.
        assert_eq!(outcome.entries.len(), 3);
        assert_eq!(outcome.entries[0].track.name, "New Play");
        assert_eq!(outcome.entries[1].track.name, "Local File");
        assert_eq!(outcome.entries[2].track.name, "Old Local");
    }

    /// Failed pushes survive restart, retry cleanly with the same UUID, preserve distinct repeated
    /// plays, and deduplicate when the server already committed a timed-out push.
    #[tokio::test]
    async fn retries_failed_push_across_restart_without_duplicating_plays() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.sqlite");
        let scope = "musicat-account:acc-1";

        let play_one = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Repeat Song", 10_000);
        let play_two = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Repeat Song", 20_000);
        {
            let store = Store::new(Database::at(db_path.clone()));
            store.save_synced(scope, &play_one).unwrap();
            store.save_synced(scope, &play_two).unwrap();

            // Simulate a network timeout AFTER the server accepted the batch.
            let api = MockHistorySync::new(1, Vec::new());
            api.fail_next_push(anyhow!("connection timed out"), true);
            let err = sync_scope(
                store.clone(),
                scope.to_owned(),
                api.clone(),
                true,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .err()
            .expect("first sync should fail");
            assert!(music::trouble::offline(&format!("{err:#}")));
            assert!(store.has_pending(scope).unwrap());

            // Simulate a restart with a fresh Store pointing at the same SQLite database.
            let restarted = Store::new(Database::at(db_path));
            let outcome = sync_scope(
                restarted,
                scope.to_owned(),
                api.clone(),
                true,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();

            assert!(!outcome.has_pending);
            assert_eq!(api.server_items().len(), 2);
            assert_eq!(outcome.entries.len(), 2);
            assert_eq!(outcome.entries[0].sync_id(), Some(play_two.id.as_str()));
            assert_eq!(outcome.entries[1].sync_id(), Some(play_one.id.as_str()));
        }
    }

    /// Per-account isolation holds across live sync, durable retries, and offline restore.
    #[tokio::test]
    async fn isolates_accounts_across_sync_and_offline_restore() {
        let (_dir, store) = temp_store();
        let scope_a = "musicat-account:alice";
        let scope_b = "musicat-account:bob";
        let scope_c = "musicat-account:unsupported";

        let alice_play = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Alice Song", 10_000);
        let bob_play = synced_entry(&new_uuid().unwrap(), "bbbbbbbbbbb", "Bob Song", 20_000);
        store.set_supported(scope_a, true).unwrap();
        store.set_supported(scope_b, true).unwrap();
        store.set_supported(scope_c, false).unwrap();
        store.save_synced(scope_a, &alice_play).unwrap();
        store.save_synced(scope_b, &bob_play).unwrap();
        store
            .save_local(
                scope_c,
                "musicat-account",
                &catalog_track("ccccccccccc", "Local Only"),
                30_000,
            )
            .unwrap();

        let api_a = MockHistorySync::new(1, Vec::new());
        let outcome_a = sync_scope(
            store.clone(),
            scope_a.to_owned(),
            api_a.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert_eq!(api_a.server_items().len(), 1);
        assert_eq!(api_a.server_items()[0].id, alice_play.id);
        assert_eq!(outcome_a.entries.len(), 1);
        assert_eq!(outcome_a.entries[0].track.name, "Alice Song");
        // Bob's pending push stays untouched for Bob's own account.
        assert!(store.has_pending(scope_b).unwrap());

        // Offline restore loads each account's own history only.
        let offline_a = store.load(scope_a, LoadMode::OfflineIfSupported).unwrap();
        assert!(offline_a.sync_supported);
        assert_eq!(offline_a.entries.len(), 1);
        assert_eq!(offline_a.entries[0].track.name, "Alice Song");

        let offline_b = store.load(scope_b, LoadMode::OfflineIfSupported).unwrap();
        assert!(offline_b.sync_supported);
        assert_eq!(offline_b.entries.len(), 1);
        assert_eq!(offline_b.entries[0].track.name, "Bob Song");

        let offline_c = store.load(scope_c, LoadMode::OfflineIfSupported).unwrap();
        assert!(!offline_c.sync_supported);
        assert_eq!(offline_c.entries.len(), 1);
        assert_eq!(offline_c.entries[0].track.name, "Local Only");
    }

    /// A stale generation conflict (409) re-reads history, drops entries cleared remotely while
    /// keeping local-only files, and retries pending new plays against the new generation.
    #[tokio::test]
    async fn handles_stale_generation_conflict_and_remote_clear() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";

        let old_remote = synced_entry(&new_uuid().unwrap(), "oldtrack111", "Cleared Song", 5_000);
        let api = MockHistorySync::new(4, vec![old_remote]);
        sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        // Add a local file play that should never be touched by a remote clear.
        store
            .save_local(
                scope,
                "local",
                &Track {
                    id: Some(TrackId::Local("C:/music/keep.flac".into())),
                    name: "Local Keep".to_owned(),
                    ..Track::default()
                },
                6_000,
            )
            .unwrap();

        // Another device clears remote history (generation 4 -> 5), then this device plays a song.
        api.remote_clear();
        let fresh = synced_entry(&new_uuid().unwrap(), "newtrack111", "Fresh Song", 10_000);
        store.save_synced(scope, &fresh).unwrap();

        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            false,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(!outcome.has_pending);
        assert_eq!(store.generation(scope).unwrap(), Some(5));
        assert_eq!(api.server_items().len(), 1);
        assert_eq!(api.server_items()[0].id, fresh.id);
        assert_eq!(
            api.calls(),
            vec![
                Call::History,
                Call::Push {
                    generation: 4,
                    ids: vec![fresh.id.clone()],
                },
                Call::History,
                Call::Push {
                    generation: 5,
                    ids: vec![fresh.id],
                },
            ]
        );
        assert_eq!(outcome.entries.len(), 2);
        assert_eq!(outcome.entries[0].track.name, "Fresh Song");
        assert_eq!(outcome.entries[1].track.name, "Local Keep");
    }

    /// Clearing history while offline supersedes earlier unsent plays and lets subsequent plays
    /// sync against the post-clear generation once back online.
    #[tokio::test]
    async fn offline_clear_supersedes_pending_and_syncs_later_plays() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";

        let before = synced_entry(&new_uuid().unwrap(), "before11111", "Before Clear", 1_000);
        let after = synced_entry(&new_uuid().unwrap(), "after111111", "After Clear", 2_000);
        store.save_synced(scope, &before).unwrap();
        store.wipe_synced(scope).unwrap();
        store.save_synced(scope, &after).unwrap();

        let api = MockHistorySync::new(
            2,
            vec![synced_entry(
                &new_uuid().unwrap(),
                "remote11111",
                "Remote Old",
                500,
            )],
        );
        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(!outcome.has_pending);
        assert_eq!(store.generation(scope).unwrap(), Some(3));
        assert_eq!(api.server_items().len(), 1);
        assert_eq!(api.server_items()[0].id, after.id);
        assert_eq!(
            api.calls(),
            vec![
                Call::Clear,
                Call::Push {
                    generation: 3,
                    ids: vec![after.id],
                },
                Call::History,
            ]
        );
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].track.name, "After Clear");
    }

    /// Single removal and Undo handle unsent pushes, queued offline deletes, completed remote
    /// deletes (minting a fresh UUID on Undo), and in-flight pushes/deletes cleanly.
    #[tokio::test]
    async fn single_removal_and_undo_cover_unsent_offline_sent_and_in_flight() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";

        // 1. Unsent offline push: removal cancels pending push without queueing remote delete;
        //    Undo restores the same UUID and re-queues its push.
        let unsent = synced_entry(&new_uuid().unwrap(), "unsent11111", "Unsent", 1_000);
        store.save_synced(scope, &unsent).unwrap();
        assert_eq!(
            store.take_synced(scope, &unsent.id).unwrap(),
            RemovedSynced::CancelledPendingPush
        );
        assert!(!store.has_pending(scope).unwrap());
        let restored = store
            .restore_synced(
                scope,
                Box::new(unsent.clone()),
                RemovedSynced::CancelledPendingPush,
            )
            .unwrap();
        assert!(restored.needs_sync);
        assert_eq!(restored.entry.id, unsent.id);

        // Sync it to the server.
        let api = MockHistorySync::new(1, Vec::new());
        sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert_eq!(api.server_items().len(), 1);

        // 2. Already synced, removed offline then undone before send: cancels queued delete with
        //    no network traffic needed.
        assert_eq!(
            store.take_synced(scope, &unsent.id).unwrap(),
            RemovedSynced::QueuedRemoteDelete
        );
        let cancelled = store
            .restore_synced(
                scope,
                Box::new(unsent.clone()),
                RemovedSynced::QueuedRemoteDelete,
            )
            .unwrap();
        assert!(!cancelled.needs_sync);
        assert_eq!(cancelled.entry.id, unsent.id);
        assert!(!store.has_pending(scope).unwrap());

        // 3. Already synced, delete reaches server, then Undo mints a fresh UUID and pushes back.
        assert_eq!(
            store.take_synced(scope, &unsent.id).unwrap(),
            RemovedSynced::QueuedRemoteDelete
        );
        sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            false,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert!(api.server_items().is_empty());
        assert!(api.calls().contains(&Call::Delete(unsent.id.clone())));

        let repushed = store
            .restore_synced(
                scope,
                Box::new(unsent.clone()),
                RemovedSynced::QueuedRemoteDelete,
            )
            .unwrap();
        assert!(repushed.needs_sync);
        assert_ne!(repushed.entry.id, unsent.id);
        assert_eq!(repushed.entry.played_at_ms, unsent.played_at_ms);

        sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            false,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert_eq!(api.server_items().len(), 1);
        assert_eq!(api.server_items()[0].id, repushed.entry.id);

        // 4. In-flight push removal queues remote delete; in-flight delete Undo mints a new UUID.
        let racing = synced_entry(&new_uuid().unwrap(), "racing11111", "Racing", 2_000);
        store.save_synced(scope, &racing).unwrap();
        claim_push(&store, scope, &racing);
        assert_eq!(
            store.take_synced(scope, &racing.id).unwrap(),
            RemovedSynced::QueuedRemoteDeleteDuringPush
        );

        let ops = store.next_pending(scope, 10).unwrap();
        let PendingOp::Delete { seq, id } = &ops[0] else {
            panic!("expected a delete")
        };
        assert!(store.claim_delete(scope, *seq, id).unwrap());
        let after_in_flight = store
            .restore_synced(
                scope,
                Box::new(racing.clone()),
                RemovedSynced::QueuedRemoteDeleteDuringPush,
            )
            .unwrap();
        assert!(after_in_flight.needs_sync);
        assert_ne!(after_in_flight.entry.id, racing.id);
    }

    /// Removing a play while its push is in flight and undoing before the queued delete starts
    /// re-queues an idempotent push with the same UUID even if the push already failed, and
    /// deduplicates cleanly if the original push had succeeded on the server.
    #[tokio::test]
    async fn undo_after_in_flight_push_removal_requeues_same_uuid_idempotently() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 1,
                    items: Vec::new(),
                },
            )
            .unwrap();

        // 1. Push fails before Undo arrives: cancelling the unsent delete still re-queues the push
        //    with the same UUID so the play is not lost on the next sync pass.
        let failed = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Failed Push", 1_000);
        store.save_synced(scope, &failed).unwrap();
        claim_push(&store, scope, &failed);
        let removed = store.take_synced(scope, &failed.id).unwrap();
        assert_eq!(removed, RemovedSynced::QueuedRemoteDeleteDuringPush);

        let restored = store
            .restore_synced(scope, Box::new(failed.clone()), removed)
            .unwrap();
        assert!(restored.needs_sync);
        assert_eq!(restored.entry.id, failed.id);

        // Removing again before the replay is sent must still cover the original push.
        let again = store.take_synced(scope, &failed.id).unwrap();
        assert_eq!(again, RemovedSynced::QueuedRemoteDeleteDuringPush);
        store
            .restore_synced(scope, Box::new(failed.clone()), again)
            .unwrap();

        let api = MockHistorySync::new(1, Vec::new());
        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert!(!outcome.has_pending);
        assert_eq!(api.server_items().len(), 1);
        assert_eq!(api.server_items()[0].id, failed.id);
        assert!(!api.calls().contains(&Call::Delete(failed.id.clone())));
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].sync_id(), Some(failed.id.as_str()));

        // 2. Push had already committed on the server: re-queuing the same UUID on Undo is
        //    idempotent and leaves a single entry on the server with no delete sent.
        let committed = synced_entry(&new_uuid().unwrap(), "bbbbbbbbbbb", "Committed", 2_000);
        store.save_synced(scope, &committed).unwrap();
        claim_push(&store, scope, &committed);
        let removed = store.take_synced(scope, &committed.id).unwrap();
        assert_eq!(removed, RemovedSynced::QueuedRemoteDeleteDuringPush);
        let restored = store
            .restore_synced(scope, Box::new(committed.clone()), removed)
            .unwrap();
        assert!(restored.needs_sync);
        assert_eq!(restored.entry.id, committed.id);

        let committed_api = MockHistorySync::new(1, vec![failed.clone(), committed.clone()]);
        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            committed_api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert!(!outcome.has_pending);
        assert_eq!(committed_api.server_items().len(), 2);
        assert!(
            committed_api
                .server_items()
                .iter()
                .any(|item| item.id == committed.id)
        );
        assert!(
            !committed_api
                .calls()
                .contains(&Call::Delete(committed.id.clone()))
        );
    }

    /// Synced history keeps only the latest 5000 entries, and disabled/local-only mode reads only
    /// local `plays` without touching synced entries or pending ops.
    #[test]
    fn keeps_latest_5000_and_preserves_local_only_mode() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";

        let total = HISTORY_LIMIT + 10;
        let items: Vec<HistoryEntry> = (0..total)
            .map(|index| {
                synced_entry(
                    &format!("00000000-0000-4000-8000-{index:012}"),
                    "aaaaaaaaaaa",
                    &format!("Track {index}"),
                    (index as i64) * 1_000,
                )
            })
            .collect();
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 1,
                    items,
                },
            )
            .unwrap();
        store
            .save_local(
                scope,
                "local",
                &Track {
                    id: Some(TrackId::Local("C:/music/local.flac".into())),
                    name: "Local Song".to_owned(),
                    ..Track::default()
                },
                (total as i64 + 1) * 1_000,
            )
            .unwrap();

        let synced_view = store.load(scope, LoadMode::Synced).unwrap();
        assert_eq!(synced_view.entries.len(), HISTORY_LIMIT);
        assert_eq!(synced_view.entries[0].track.name, "Local Song");
        assert_eq!(
            synced_view.entries[1].track.name,
            format!("Track {}", total - 1)
        );

        // LocalOnly mode (sync disabled or unsupported) sees only local `plays`.
        let local_view = store.load(scope, LoadMode::LocalOnly).unwrap();
        assert_eq!(local_view.entries.len(), 1);
        assert_eq!(local_view.entries[0].track.name, "Local Song");
    }

    /// A cancelled sync pass stops without making any remote calls.
    #[tokio::test]
    async fn cancelled_sync_makes_no_remote_calls() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";
        let entry = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Pending", 1_000);
        store.save_synced(scope, &entry).unwrap();

        let api = MockHistorySync::new(1, Vec::new());
        let cancelled = Arc::new(AtomicBool::new(true));
        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            cancelled,
        )
        .await
        .unwrap();

        assert!(outcome.entries.is_empty());
        assert!(api.calls().is_empty());
        assert!(store.has_pending(scope).unwrap());
    }

    /// Cancelling after `next_pending` and the generation DB read skips any new HTTP call and
    /// leaves pending ops queued.
    #[tokio::test]
    async fn cancellation_after_generation_await_skips_http_calls() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";
        let entry = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Pending", 1_000);
        store.save_synced(scope, &entry).unwrap();

        let api = MockHistorySync::new(1, Vec::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        api.cancel_on_syncs_track(cancelled.clone());

        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            cancelled,
        )
        .await
        .unwrap();

        assert!(outcome.entries.is_empty());
        assert!(!outcome.has_pending);
        assert!(api.calls().is_empty());
        assert!(store.has_pending(scope).unwrap());
    }

    /// Cancelling during a stale push skips the 409 recovery GET while keeping the entry pending;
    /// cancelling during a completed push still acknowledges it without starting follow-up calls.
    #[tokio::test]
    async fn cancellation_during_push_skips_stale_recovery_and_acks_completed_push() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 4,
                    items: Vec::new(),
                },
            )
            .unwrap();

        let entry = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Pending", 1_000);
        store.save_synced(scope, &entry).unwrap();

        // 1. Stale 409 push cancelled in flight: skips recovery GET and keeps the push queued.
        let stale_api = MockHistorySync::new(5, Vec::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        stale_api.cancel_on_next_push(cancelled.clone());

        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            stale_api.clone(),
            true,
            cancelled,
        )
        .await
        .unwrap();

        assert!(outcome.entries.is_empty());
        assert_eq!(
            stale_api.calls(),
            vec![Call::Push {
                generation: 4,
                ids: vec![entry.id.clone()],
            }]
        );
        assert!(store.has_pending(scope).unwrap());
        assert_eq!(store.generation(scope).unwrap(), Some(4));

        // 2. Successful push cancelled in flight: still acks the completed push, skips final GET.
        let ok_api = MockHistorySync::new(4, Vec::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        ok_api.cancel_on_next_push(cancelled.clone());

        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            ok_api.clone(),
            true,
            cancelled,
        )
        .await
        .unwrap();

        assert!(outcome.entries.is_empty());
        assert!(outcome.cancelled);
        assert_eq!(
            ok_api.calls(),
            vec![Call::Push {
                generation: 4,
                ids: vec![entry.id.clone()],
            }]
        );
        assert!(!store.has_pending(scope).unwrap());
    }

    /// Unique entry keys distinguish rows sharing the same track and timestamp, whether synced
    /// plays at the exact same millisecond, local plays in the same second, or mixed kinds.
    #[test]
    fn entry_keys_distinguish_same_track_and_timestamp() {
        let track = catalog_track("aaaaaaaaaaa", "Same Song");
        let synced_a = Entry::from_synced(HistoryEntry {
            id: new_uuid().unwrap(),
            played_at_ms: 10_500,
            track: track.clone(),
        });
        let synced_b = Entry::from_synced(HistoryEntry {
            id: new_uuid().unwrap(),
            played_at_ms: 10_500,
            track: track.clone(),
        });
        let local_early = Entry::from_local(10_100, track.clone());
        let local_same_ms = Entry::from_local(10_500, track.clone());
        let unaddressable = Entry {
            kind: crate::history::store::EntryKind::Local,
            played_at_ms: 0,
            track: Track {
                added_at: None,
                ..track
            },
        };

        let key_a = synced_a.key().unwrap();
        let key_b = synced_b.key().unwrap();
        let key_early = local_early.key().unwrap();
        let key_same_ms = local_same_ms.key().unwrap();

        assert_ne!(key_a, key_b);
        assert_ne!(key_a.row_key(), key_b.row_key());
        assert_ne!(key_a, key_same_ms);
        assert_ne!(key_early, key_same_ms);
        assert!(synced_a.matches_key(&key_a));
        assert!(!synced_a.matches_key(&key_b));
        assert!(synced_b.matches_key(&key_b));
        assert!(!synced_b.matches_key(&key_same_ms));
        assert!(local_early.matches_key(&key_early));
        assert!(!local_early.matches_key(&key_same_ms));
        assert!(local_same_ms.matches_key(&key_same_ms));
        assert!(!local_same_ms.matches_key(&key_a));
        assert_eq!(unaddressable.key(), None);
    }

    #[tokio::test]
    async fn stale_snapshot_returns_the_newer_cache_without_cancelling() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";
        let current = synced_entry(&new_uuid().unwrap(), "newtrack111", "Current", 2_000);
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 5,
                    items: vec![current.clone()],
                },
            )
            .unwrap();
        let outcome = sync_scope(
            store,
            scope.to_owned(),
            MockHistorySync::new(4, Vec::new()),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert!(!outcome.cancelled);
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(outcome.entries[0].sync_id(), Some(current.id.as_str()));
    }

    /// A sync cancelled while `history()` is in flight skips `reconcile_snapshot` so stale remote
    /// rows are never written back over a newer clear or delete, and generation never regresses.
    #[tokio::test]
    async fn cancellation_during_history_read_does_not_restore_cleared_rows() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";
        let stale_remote = synced_entry(&new_uuid().unwrap(), "oldtrack111", "Stale Row", 1_000);
        // Local DB is already at generation 5 with an empty cache (e.g. after a completed clear).
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 5,
                    items: Vec::new(),
                },
            )
            .unwrap();

        // Even if cancellation races the last flag check, the transaction must reject the
        // earlier generation before replacing any rows.
        assert!(
            !store
                .reconcile_snapshot(
                    scope,
                    &HistorySnapshot {
                        generation: 4,
                        items: vec![stale_remote.clone()],
                    }
                )
                .unwrap()
        );
        let api = MockHistorySync::new(5, vec![stale_remote]);
        let cancelled = Arc::new(AtomicBool::new(false));
        api.cancel_on_next_history(cancelled.clone());

        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            cancelled,
        )
        .await
        .unwrap();

        assert!(outcome.cancelled);
        assert!(outcome.entries.is_empty());
        assert!(
            store
                .load(scope, LoadMode::Synced)
                .unwrap()
                .entries
                .is_empty()
        );
        assert_eq!(store.generation(scope).unwrap(), Some(5));
    }

    /// Atomic outbox claims prevent a cancelled push or an undone delete from being sent after
    /// `next_pending` already read the row.
    #[test]
    fn outbox_claim_skips_cancelled_push_and_undone_delete() {
        let (_dir, store) = temp_store();
        let scope = "musicat-account:acc-1";

        // 1. Pending push removed before claim: claim_pushes drops it.
        let play = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Cancelled Push", 1_000);
        store.save_synced(scope, &play).unwrap();
        let ops = store.next_pending(scope, 10).unwrap();
        let PendingOp::Push { seq, entry } = &ops[0] else {
            panic!("expected pending push");
        };
        assert_eq!(
            store.take_synced(scope, &play.id).unwrap(),
            RemovedSynced::CancelledPendingPush
        );
        assert!(
            store
                .claim_pushes(scope, vec![(*seq, (**entry).clone())])
                .unwrap()
                .is_none()
        );

        // 2. Pending delete undone before claim: claim_delete returns false.
        let synced = synced_entry(&new_uuid().unwrap(), "bbbbbbbbbbb", "Undone Delete", 2_000);
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 2,
                    items: vec![synced.clone()],
                },
            )
            .unwrap();
        assert_eq!(
            store.take_synced(scope, &synced.id).unwrap(),
            RemovedSynced::QueuedRemoteDelete
        );
        let ops = store.next_pending(scope, 10).unwrap();
        let PendingOp::Delete { seq, id } = &ops[0] else {
            panic!("expected pending delete");
        };
        let restored = store
            .restore_synced(scope, Box::new(synced), RemovedSynced::QueuedRemoteDelete)
            .unwrap();
        assert!(!restored.needs_sync);
        assert!(!store.claim_delete(scope, *seq, id).unwrap());
    }

    /// Removing a play after its push timed out (when the server may have already committed it)
    /// queues a remote delete instead of cancelling locally, so the play never reappears.
    #[tokio::test]
    async fn timed_out_push_followed_by_remove_queues_remote_delete() {
        let (dir, store) = temp_store();
        let scope = "musicat-account:acc-1";
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 1,
                    items: Vec::new(),
                },
            )
            .unwrap();

        let play = synced_entry(&new_uuid().unwrap(), "aaaaaaaaaaa", "Timed Out Push", 1_000);
        store.save_synced(scope, &play).unwrap();

        let api = MockHistorySync::new(1, Vec::new());
        api.fail_next_push(anyhow!("connection timed out"), true);
        let err = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .err()
        .expect("timed-out push should fail");
        assert!(music::trouble::offline(&format!("{err:#}")));
        assert_eq!(api.server_items().len(), 1);

        // Reopen offline. No in-memory request state survives the restart.
        drop(store);
        let store = Store::new(Database::at(dir.path().join("state.sqlite")));
        assert_eq!(
            store.take_synced(scope, &play.id).unwrap(),
            RemovedSynced::QueuedRemoteDeleteDuringPush
        );

        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert!(!outcome.has_pending);
        assert!(api.server_items().is_empty());
        assert!(outcome.entries.is_empty());
        assert!(api.calls().contains(&Call::Delete(play.id)));
    }

    /// Undoing a removal after its delete timed out (when the server may have already deleted it)
    /// mints a fresh UUID and keeps the old delete queued ahead of the new push, preserving
    /// exactly one copy on the server.
    #[tokio::test]
    async fn timed_out_delete_followed_by_undo_mints_fresh_uuid() {
        let (dir, store) = temp_store();
        let scope = "musicat-account:acc-1";

        let play = synced_entry(
            &new_uuid().unwrap(),
            "aaaaaaaaaaa",
            "Timed Out Delete",
            1_000,
        );
        let api = MockHistorySync::new(1, vec![play.clone()]);
        store
            .reconcile_snapshot(
                scope,
                &HistorySnapshot {
                    generation: 1,
                    items: vec![play.clone()],
                },
            )
            .unwrap();

        assert_eq!(
            store.take_synced(scope, &play.id).unwrap(),
            RemovedSynced::QueuedRemoteDelete
        );
        api.fail_next_delete(anyhow!("connection timed out"), true);
        let err = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            false,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .err()
        .expect("timed-out delete should fail");
        assert!(music::trouble::offline(&format!("{err:#}")));
        assert!(api.server_items().is_empty());

        // Only the SQLite queue can tell Undo that this delete might have landed.
        drop(store);
        let store = Store::new(Database::at(dir.path().join("state.sqlite")));
        let restored = store
            .restore_synced(
                scope,
                Box::new(play.clone()),
                RemovedSynced::QueuedRemoteDelete,
            )
            .unwrap();
        assert!(restored.needs_sync);
        assert_ne!(restored.entry.id, play.id);

        let outcome = sync_scope(
            store.clone(),
            scope.to_owned(),
            api.clone(),
            true,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        assert!(!outcome.has_pending);
        assert_eq!(api.server_items().len(), 1);
        assert_eq!(api.server_items()[0].id, restored.entry.id);
        assert_eq!(outcome.entries.len(), 1);
        assert_eq!(
            outcome.entries[0].sync_id(),
            Some(restored.entry.id.as_str())
        );
    }
}
