//! Persistent storage for local listening history, per-account synced history caches, and
//! durable cross-device sync outboxes.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use music::sync::{HISTORY_LIMIT, HistoryEntry, HistorySnapshot, new_uuid};
use music::{ArtistRef, ItemId, Track, TrackId};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params, params_from_iter};
use storage::Database;

/// Every column of `plays`, in the order a [`Row`] holds them.
const COLUMNS: &str = "scope, provider, track_id, played_at, name, playable, artists, \
                       artist_refs, album, album_id, cover, duration_ms, explicit";
const COLUMN_COUNT: usize = 13;

/// One `plays` row as stored, column by column, so a removed local play goes back as it was.
pub(super) type Row = Vec<Value>;

/// Stable identity of one row in [`crate::History`], distinguishing plays that share a track
/// and timestamp.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HistoryKey(EntryKey);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum EntryKey {
    Synced(String),
    Local {
        track_id: TrackId,
        played_at_ms: i64,
    },
}

impl HistoryKey {
    /// Stable table identity across refreshes, including repeated plays of one song.
    pub fn row_key(&self) -> String {
        match &self.0 {
            EntryKey::Synced(id) => format!("synced:{id}"),
            EntryKey::Local {
                track_id,
                played_at_ms,
            } => format!("local:{played_at_ms}:{track_id}"),
        }
    }
}

/// Whether a history row comes from the local play log or from cross-device synced history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EntryKind {
    Local,
    Synced { id: String },
}

/// One play entry held in memory and displayed in Recents.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    pub(super) kind: EntryKind,
    pub(super) played_at_ms: i64,
    pub(super) track: Track,
}

impl Entry {
    /// Builds a synced display entry from a [`HistoryEntry`], aligning `track.added_at` with
    /// `played_at_ms` in whole seconds.
    pub(super) fn from_synced(mut entry: HistoryEntry) -> Self {
        entry.track.added_at = Some(entry.played_at_ms.div_euclid(1_000));
        Self {
            kind: EntryKind::Synced { id: entry.id },
            played_at_ms: entry.played_at_ms,
            track: entry.track,
        }
    }

    /// Builds a local-only display entry from a millisecond timestamp and track.
    pub(super) fn from_local(played_at_ms: i64, mut track: Track) -> Self {
        track.added_at = Some(played_at_ms.div_euclid(1_000));
        Self {
            kind: EntryKind::Local,
            played_at_ms,
            track,
        }
    }

    pub(super) fn sync_id(&self) -> Option<&str> {
        match &self.kind {
            EntryKind::Synced { id } => Some(id),
            EntryKind::Local => None,
        }
    }

    pub(super) fn is_synced(&self) -> bool {
        matches!(self.kind, EntryKind::Synced { .. })
    }

    /// Returns this play's unique identity when it can be addressed for removal.
    pub(super) fn key(&self) -> Option<HistoryKey> {
        match &self.kind {
            EntryKind::Synced { id } => Some(HistoryKey(EntryKey::Synced(id.clone()))),
            EntryKind::Local => {
                self.track.added_at?;
                let track_id = self.track.id.clone()?;
                Some(HistoryKey(EntryKey::Local {
                    track_id,
                    played_at_ms: self.played_at_ms,
                }))
            }
        }
    }

    /// Whether this entry matches `key`.
    pub(super) fn matches_key(&self, key: &HistoryKey) -> bool {
        match (&self.kind, &key.0) {
            (EntryKind::Synced { id }, EntryKey::Synced(target)) => id == target,
            (
                EntryKind::Local,
                EntryKey::Local {
                    track_id,
                    played_at_ms,
                },
            ) => {
                self.track.added_at.is_some()
                    && self.track.id.as_ref() == Some(track_id)
                    && self.played_at_ms == *played_at_ms
            }
            _ => false,
        }
    }

    /// Extracts the underlying [`HistoryEntry`] when this entry is synced.
    pub(super) fn to_history_entry(&self) -> Option<HistoryEntry> {
        let EntryKind::Synced { id } = &self.kind else {
            return None;
        };
        Some(HistoryEntry {
            id: id.clone(),
            played_at_ms: self.played_at_ms,
            track: self.track.clone(),
        })
    }
}

/// Which sources [`Store::load`] reads for an account scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadMode {
    /// Local `plays` only (sync disabled or provider unsupported).
    LocalOnly,
    /// Synced cache merged with local `plays`.
    Synced,
    /// Synced cache merged with local `plays` only if this account previously supported sync.
    OfflineIfSupported,
}

/// Result of reading one account's history from SQLite.
pub(super) struct LocalLoad {
    pub(super) entries: Vec<Entry>,
    pub(super) sync_supported: bool,
}

/// One durable pending mutation waiting in `history_sync_pending` for an account scope.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum PendingOp {
    Push { seq: i64, entry: Box<HistoryEntry> },
    Delete { seq: i64, id: String },
    Clear { seq: i64 },
}

/// How removing a synced play updated the pending sync outbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemovedSynced {
    /// The play had never left the device, so its pending push was cancelled locally.
    CancelledPendingPush,
    /// A durable remote delete was queued for an entry already acknowledged by the server.
    QueuedRemoteDelete,
    /// A durable remote delete was queued while an unacknowledged push was in flight.
    QueuedRemoteDeleteDuringPush,
}

impl RemovedSynced {
    /// Whether removing this play queued a remote delete that needs a sync pass.
    pub(super) fn queued_delete(self) -> bool {
        matches!(
            self,
            Self::QueuedRemoteDelete | Self::QueuedRemoteDeleteDuringPush
        )
    }
}

/// How undoing a removed synced play updated local storage and the pending sync outbox.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RestoredSynced {
    pub(super) entry: Box<HistoryEntry>,
    /// Whether a new push was queued and needs a sync pass.
    pub(super) needs_sync: bool,
}

/// A serialized write to local and synced history storage. Edits run in batches, one batch at a
/// time and in order, so an Undo never lands before the removal it reverses.
pub(super) enum Edit {
    RecordLocal {
        scope: String,
        provider: String,
        track: Box<Track>,
        played_at_ms: i64,
    },
    RecordSynced {
        scope: String,
        entry: Box<HistoryEntry>,
    },
    RemoveLocal {
        scope: String,
        track: Box<Track>,
        played_at_ms: i64,
    },
    RemoveSynced {
        scope: String,
        entry: Box<HistoryEntry>,
    },
    RestoreLocal(Vec<Row>),
    RestoreSynced {
        scope: String,
        entry: Box<HistoryEntry>,
        removed: RemovedSynced,
    },
    WipeLocal(String),
    WipeSynced(String),
    MarkSupported {
        scope: String,
        supported: bool,
    },
}

/// Outcome of one [`Edit`].
pub(super) enum Applied {
    RecordedLocal(Result<()>),
    RecordedSynced {
        scope: String,
        result: Result<()>,
    },
    RemovedLocal {
        scope: String,
        track: Box<Track>,
        played_at_ms: i64,
        rows: Result<Vec<Row>>,
    },
    RemovedSynced {
        scope: String,
        entry: Box<HistoryEntry>,
        outcome: Result<RemovedSynced>,
    },
    RestoredLocal(Result<()>),
    RestoredSynced {
        scope: String,
        old_id: String,
        outcome: Result<RestoredSynced>,
    },
    WipedLocal(Result<()>),
    WipedSynced {
        scope: String,
        result: Result<()>,
    },
    MarkedSupported(Result<()>),
}

/// The rows still queued when the transaction marked the batch as attempted.
pub(super) struct ClaimedPushes {
    pub(super) seqs: Vec<i64>,
    pub(super) entries: Vec<HistoryEntry>,
}

/// SQLite persistence for local plays, per-account synced history caches, and pending sync ops.
#[derive(Clone)]
pub(super) struct Store {
    database: Database,
}

impl Store {
    pub(super) fn new(database: Database) -> Self {
        Self { database }
    }

    fn open(&self) -> Result<Connection> {
        self.database
            .open()
            .context("cannot open listening history")
    }

    /// Runs a batch of edits in order, remapping entry ids if an Undo mints a new UUID right
    /// before a subsequent removal in the same batch.
    pub(super) fn apply_batch(&self, edits: Vec<Edit>) -> Vec<Applied> {
        let mut remapped = HashMap::new();
        edits
            .into_iter()
            .map(|edit| self.apply(edit, &mut remapped))
            .collect()
    }

    fn apply(&self, edit: Edit, remapped: &mut HashMap<(String, String), String>) -> Applied {
        match edit {
            Edit::RecordLocal {
                scope,
                provider,
                track,
                played_at_ms,
            } => Applied::RecordedLocal(self.save_local(&scope, &provider, &track, played_at_ms)),
            Edit::RecordSynced { scope, entry } => {
                let result = self.save_synced(&scope, &entry);
                Applied::RecordedSynced { scope, result }
            }
            Edit::RemoveLocal {
                scope,
                track,
                played_at_ms,
            } => {
                let rows = self.take_local(&scope, &track, played_at_ms);
                Applied::RemovedLocal {
                    scope,
                    track,
                    played_at_ms,
                    rows,
                }
            }
            Edit::RemoveSynced { scope, mut entry } => {
                if let Some(current) = remapped.get(&(scope.clone(), entry.id.clone())) {
                    entry.id = current.clone();
                }
                let outcome = self.take_synced(&scope, &entry.id);
                Applied::RemovedSynced {
                    scope,
                    entry,
                    outcome,
                }
            }
            Edit::RestoreLocal(rows) => Applied::RestoredLocal(self.put_local(&rows)),
            Edit::RestoreSynced {
                scope,
                entry,
                removed,
            } => {
                let old_id = entry.id.clone();
                let outcome = self.restore_synced(&scope, entry, removed);
                if let Ok(restored) = &outcome
                    && restored.entry.id != old_id
                {
                    remapped.insert((scope.clone(), old_id.clone()), restored.entry.id.clone());
                }
                Applied::RestoredSynced {
                    scope,
                    old_id,
                    outcome,
                }
            }
            Edit::WipeLocal(scope) => Applied::WipedLocal(self.wipe_local(&scope)),
            Edit::WipeSynced(scope) => {
                let result = self.wipe_synced(&scope);
                Applied::WipedSynced { scope, result }
            }
            Edit::MarkSupported { scope, supported } => {
                Applied::MarkedSupported(self.set_supported(&scope, supported))
            }
        }
    }

    pub(super) fn save_local(
        &self,
        scope: &str,
        provider: &str,
        track: &Track,
        played_at_ms: i64,
    ) -> Result<()> {
        let Some(track_id) = track.id.as_ref().map(TrackId::to_string) else {
            return Ok(());
        };
        let artist_refs = serde_json::to_string(&track.artist_refs)
            .context("cannot encode listening history artists")?;
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start saving listening history")?;
        transaction
            .execute(
                "INSERT OR IGNORE INTO plays (
                    scope, provider, track_id, played_at, name, playable, artists,
                    artist_refs, album, album_id, cover, duration_ms, explicit
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    scope,
                    provider,
                    track_id,
                    played_at_ms,
                    track.name,
                    track.playable,
                    track.artists,
                    artist_refs,
                    track.album,
                    track.album_id.as_ref().map(ItemId::as_str),
                    track.cover,
                    track.duration.as_millis().min(i64::MAX as u128) as i64,
                    track.explicit,
                ],
            )
            .context("cannot save listening history")?;
        prune_local(&transaction, scope)?;
        transaction
            .commit()
            .context("cannot commit listening history")?;
        Ok(())
    }

    /// Saves a new synced play to this account's synced cache and durable push outbox.
    pub(super) fn save_synced(&self, scope: &str, entry: &HistoryEntry) -> Result<()> {
        let track_json =
            serde_json::to_string(&entry.track).context("cannot encode synced history track")?;
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start saving synced listening history")?;
        transaction
            .execute(
                "INSERT OR REPLACE INTO history_sync_entries (scope, id, played_at, track)
                 VALUES (?, ?, ?, ?)",
                params![scope, entry.id, entry.played_at_ms, track_json],
            )
            .context("cannot save synced listening history entry")?;
        prune_synced_entries(&transaction, scope)?;
        transaction
            .execute(
                "INSERT INTO history_sync_pending (scope, kind, entry_id, played_at, track)
                 VALUES (?, 'push', ?, ?, ?)",
                params![scope, entry.id, entry.played_at_ms, track_json],
            )
            .context("cannot queue synced listening history push")?;
        prune_pending_pushes(&transaction, scope)?;
        transaction
            .commit()
            .context("cannot commit synced listening history")?;
        Ok(())
    }

    /// Deletes one local play at `played_at_ms` (falling back to the same second when needed) and
    /// returns the deleted rows so Undo can restore them.
    fn take_local(&self, scope: &str, track: &Track, played_at_ms: i64) -> Result<Vec<Row>> {
        let Some(track_id) = track.id.as_ref().map(TrackId::to_string) else {
            return Ok(Vec::new());
        };
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start removing a play")?;
        let mut rows = select_rows(
            &transaction,
            &format!(
                "SELECT {COLUMNS} FROM plays
                 WHERE scope = ? AND track_id = ? AND played_at = ?"
            ),
            params![scope, track_id, played_at_ms],
        )?;
        if !rows.is_empty() {
            transaction
                .execute(
                    "DELETE FROM plays WHERE scope = ? AND track_id = ? AND played_at = ?",
                    params![scope, track_id, played_at_ms],
                )
                .context("cannot remove a play")?;
        } else if let Some(second) = track.added_at {
            let start = second.saturating_mul(1_000);
            let end = start.saturating_add(1_000);
            rows = select_rows(
                &transaction,
                &format!(
                    "SELECT {COLUMNS} FROM plays
                     WHERE scope = ? AND track_id = ? AND played_at >= ? AND played_at < ?"
                ),
                params![scope, track_id, start, end],
            )?;
            transaction
                .execute(
                    "DELETE FROM plays
                     WHERE scope = ? AND track_id = ? AND played_at >= ? AND played_at < ?",
                    params![scope, track_id, start, end],
                )
                .context("cannot remove a play")?;
        }
        transaction.commit().context("cannot remove a play")?;
        Ok(rows)
    }

    /// Removes one synced entry from the account's cache and either cancels its unsent push or
    /// enqueues a durable remote delete.
    pub(super) fn take_synced(&self, scope: &str, entry_id: &str) -> Result<RemovedSynced> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start removing synced play")?;
        transaction
            .execute(
                "DELETE FROM history_sync_entries WHERE scope = ? AND id = ?",
                params![scope, entry_id],
            )
            .context("cannot remove synced play from cache")?;
        let pending_push: Option<bool> = transaction
            .query_row(
                "SELECT attempted FROM history_sync_pending
                 WHERE scope = ? AND kind = 'push' AND entry_id = ?
                 LIMIT 1",
                params![scope, entry_id],
                |row| row.get(0),
            )
            .optional()
            .context("cannot check pending synced play")?;
        transaction
            .execute(
                "DELETE FROM history_sync_pending
                 WHERE scope = ? AND kind = 'push' AND entry_id = ?",
                params![scope, entry_id],
            )
            .context("cannot cancel pending synced push")?;
        let outcome = if pending_push == Some(false) {
            RemovedSynced::CancelledPendingPush
        } else {
            let already_queued: bool = transaction
                .query_row(
                    "SELECT 1 FROM history_sync_pending
                     WHERE scope = ? AND kind = 'delete' AND entry_id = ?
                     LIMIT 1",
                    params![scope, entry_id],
                    |_| Ok(()),
                )
                .optional()
                .context("cannot check pending synced delete")?
                .is_some();
            if !already_queued {
                transaction
                    .execute(
                        "INSERT INTO history_sync_pending (scope, kind, entry_id)
                         VALUES (?, 'delete', ?)",
                        params![scope, entry_id],
                    )
                    .context("cannot queue synced play delete")?;
            }
            match pending_push.is_some() {
                true => RemovedSynced::QueuedRemoteDeleteDuringPush,
                false => RemovedSynced::QueuedRemoteDelete,
            }
        };
        transaction
            .commit()
            .context("cannot commit synced play removal")?;
        Ok(outcome)
    }

    /// Writes back local rows that [`Self::take_local`] returned.
    fn put_local(&self, rows: &[Row]) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start restoring plays")?;
        let insert = format!(
            "INSERT OR IGNORE INTO plays ({COLUMNS}) VALUES ({})",
            vec!["?"; COLUMN_COUNT].join(", ")
        );
        let mut scopes = HashSet::new();
        for row in rows {
            if let Some(Value::Text(scope)) = row.first() {
                scopes.insert(scope.as_str());
            }
            transaction
                .execute(&insert, params_from_iter(row))
                .context("cannot restore a play")?;
        }
        for scope in scopes {
            prune_local(&transaction, scope)?;
        }
        transaction.commit().context("cannot restore plays")?;
        Ok(())
    }

    /// Restores a previously removed synced entry on Undo. Cancels a queued remote delete if it
    /// has not left the device yet, re-queuing an idempotent push with the same UUID when an
    /// unacknowledged push was in flight at removal; otherwise re-queues a push (with a fresh
    /// UUID if the server already received or is receiving the delete).
    pub(super) fn restore_synced(
        &self,
        scope: &str,
        mut entry: Box<HistoryEntry>,
        removed: RemovedSynced,
    ) -> Result<RestoredSynced> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("cannot start restoring synced play")?;
        let pending_delete: Option<bool> = transaction
            .query_row(
                "SELECT attempted FROM history_sync_pending
                 WHERE scope = ? AND kind = 'delete' AND entry_id = ?
                 LIMIT 1",
                params![scope, entry.id],
                |row| row.get(0),
            )
            .optional()
            .context("cannot check pending synced delete for undo")?;

        let track_json =
            serde_json::to_string(&entry.track).context("cannot encode restored synced track")?;
        let needs_sync = if pending_delete == Some(false) {
            transaction
                .execute(
                    "DELETE FROM history_sync_pending
                     WHERE scope = ? AND kind = 'delete' AND entry_id = ?",
                    params![scope, entry.id],
                )
                .context("cannot cancel pending synced delete")?;
            if removed == RemovedSynced::QueuedRemoteDeleteDuringPush {
                transaction
                    .execute(
                        "INSERT INTO history_sync_pending (scope, kind, entry_id, played_at, track, attempted)
                         VALUES (?, 'push', ?, ?, ?, 1)",
                        params![scope, entry.id, entry.played_at_ms, track_json],
                    )
                    .context("cannot re-queue restored synced play")?;
                prune_pending_pushes(&transaction, scope)?;
                true
            } else {
                false
            }
        } else {
            if removed != RemovedSynced::CancelledPendingPush {
                entry.id = new_uuid().context("cannot generate uuid for restored play")?;
            }
            transaction
                .execute(
                    "INSERT INTO history_sync_pending (scope, kind, entry_id, played_at, track)
                     VALUES (?, 'push', ?, ?, ?)",
                    params![scope, entry.id, entry.played_at_ms, track_json],
                )
                .context("cannot queue restored synced play")?;
            prune_pending_pushes(&transaction, scope)?;
            true
        };

        transaction
            .execute(
                "INSERT OR REPLACE INTO history_sync_entries (scope, id, played_at, track)
                 VALUES (?, ?, ?, ?)",
                params![scope, entry.id, entry.played_at_ms, track_json],
            )
            .context("cannot restore synced play into cache")?;
        prune_synced_entries(&transaction, scope)?;
        transaction
            .commit()
            .context("cannot commit restored synced play")?;
        Ok(RestoredSynced { entry, needs_sync })
    }

    /// Claim before sending. Undo may cancel a delete only until this update commits.
    pub(super) fn claim_delete(&self, scope: &str, seq: i64, id: &str) -> Result<bool> {
        let changed = self
            .open()?
            .execute(
                "UPDATE history_sync_pending SET attempted = 1
             WHERE scope = ? AND seq = ? AND kind = 'delete' AND entry_id = ?",
                params![scope, seq, id],
            )
            .context("cannot claim pending synced delete")?;
        Ok(changed != 0)
    }

    /// Marks the batch in SQLite before sending it. Only rows that survived a concurrent
    /// removal are sent. A crash or a missing acknowledgement leaves the mark intact.
    pub(super) fn claim_pushes(
        &self,
        scope: &str,
        candidates: Vec<(i64, HistoryEntry)>,
    ) -> Result<Option<ClaimedPushes>> {
        let mut connection = self.open()?;
        let tx = connection.transaction()?;
        let mut seqs = Vec::with_capacity(candidates.len());
        let mut entries = Vec::with_capacity(candidates.len());
        {
            let mut claim = tx.prepare(
                "UPDATE history_sync_pending SET attempted = 1
                 WHERE scope = ? AND seq = ? AND kind = 'push' AND entry_id = ?",
            )?;
            for (seq, entry) in candidates {
                if claim.execute(params![scope, seq, entry.id])? != 0 {
                    seqs.push(seq);
                    entries.push(entry);
                }
            }
        }
        tx.commit().context("cannot claim pending synced pushes")?;
        Ok((!entries.is_empty()).then_some(ClaimedPushes { seqs, entries }))
    }

    pub(super) fn wipe_local(&self, scope: &str) -> Result<()> {
        self.open()?
            .execute("DELETE FROM plays WHERE scope = ?", params![scope])
            .context("cannot clear listening history")?;
        Ok(())
    }

    /// Clears both local and cached synced plays for `scope`, discards superseded pending ops,
    /// and queues a durable remote clear.
    pub(super) fn wipe_synced(&self, scope: &str) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start clearing synced listening history")?;
        transaction
            .execute("DELETE FROM plays WHERE scope = ?", params![scope])
            .context("cannot clear local listening history")?;
        transaction
            .execute(
                "DELETE FROM history_sync_entries WHERE scope = ?",
                params![scope],
            )
            .context("cannot clear cached synced listening history")?;
        transaction
            .execute(
                "DELETE FROM history_sync_pending WHERE scope = ?",
                params![scope],
            )
            .context("cannot clear pending listening history sync ops")?;
        transaction
            .execute(
                "INSERT INTO history_sync_pending (scope, kind) VALUES (?, 'clear')",
                params![scope],
            )
            .context("cannot queue synced listening history clear")?;
        transaction
            .commit()
            .context("cannot commit synced listening history clear")?;
        Ok(())
    }

    /// Remembers whether `scope` last signed in with [`music::features::HistorySync`] available.
    pub(super) fn set_supported(&self, scope: &str, supported: bool) -> Result<()> {
        self.open()?
            .execute(
                "INSERT INTO history_sync_state (scope, supported)
                 VALUES (?1, ?2)
                 ON CONFLICT(scope) DO UPDATE SET supported = excluded.supported",
                params![scope, i64::from(supported)],
            )
            .context("cannot save history sync support state")?;
        Ok(())
    }

    /// Reads the last known positive server history generation for `scope`.
    pub(super) fn generation(&self, scope: &str) -> Result<Option<u64>> {
        let raw: Option<Option<i64>> = self
            .open()?
            .query_row(
                "SELECT generation FROM history_sync_state WHERE scope = ?",
                params![scope],
                |row| row.get(0),
            )
            .optional()
            .context("cannot read history sync generation")?;
        Ok(raw
            .flatten()
            .and_then(|value| u64::try_from(value).ok())
            .filter(|&value| value > 0))
    }

    /// Reads the next up to `limit` pending sync operations for `scope`, dropping any corrupt
    /// rows that cannot decode.
    pub(super) fn next_pending(&self, scope: &str, limit: usize) -> Result<Vec<PendingOp>> {
        let mut connection = self.open()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        loop {
            let mut ops = Vec::new();
            let mut broken = Vec::new();
            {
                let mut query = connection
                    .prepare(
                        "SELECT seq, kind, entry_id, played_at, track
                         FROM history_sync_pending
                         WHERE scope = ?
                         ORDER BY seq ASC
                         LIMIT ?",
                    )
                    .context("cannot prepare pending history sync read")?;
                let rows = query
                    .query_map(params![scope, limit], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    })
                    .context("cannot read pending history sync ops")?;
                for row in rows {
                    let (seq, kind, entry_id, played_at, track_json) =
                        row.context("cannot decode pending history sync row")?;
                    match decode_pending(seq, &kind, entry_id, played_at, track_json) {
                        Some(op) => ops.push(op),
                        None => {
                            log::warn!("history: dropping unreadable pending sync row {seq}");
                            broken.push(seq);
                        }
                    }
                }
            }
            if !broken.is_empty() {
                let transaction = connection
                    .transaction()
                    .context("cannot start cleaning unreadable pending sync rows")?;
                delete_pending_seqs(&transaction, scope, &broken)?;
                transaction
                    .commit()
                    .context("cannot clean unreadable pending sync rows")?;
            }
            if broken.is_empty() || !ops.is_empty() {
                return Ok(ops);
            }
        }
    }

    /// Acknowledges completed pending sync rows and records the server's resulting generation.
    pub(super) fn ack_pending(
        &self,
        scope: &str,
        seqs: &[i64],
        generation: Option<u64>,
    ) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start acknowledging history sync ops")?;
        delete_pending_seqs(&transaction, scope, seqs)?;
        if let Some(generation) = generation.filter(|&value| value > 0) {
            upsert_generation(&transaction, scope, generation)?;
        }
        transaction
            .commit()
            .context("cannot acknowledge history sync ops")?;
        Ok(())
    }

    /// Removes an ineligible pending push before it ever reaches the wire.
    pub(super) fn drop_ineligible_push(&self, scope: &str, seq: i64, entry_id: &str) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start dropping ineligible synced play")?;
        transaction
            .execute(
                "DELETE FROM history_sync_pending WHERE scope = ? AND seq = ?",
                params![scope, seq],
            )
            .context("cannot drop ineligible pending push")?;
        transaction
            .execute(
                "DELETE FROM history_sync_entries WHERE scope = ? AND id = ?",
                params![scope, entry_id],
            )
            .context("cannot drop ineligible cached entry")?;
        transaction
            .commit()
            .context("cannot commit ineligible synced play removal")?;
        Ok(())
    }

    /// Reconciles a remote [`HistorySnapshot`] into `scope`'s cached synced entries while
    /// preserving any newer local pending pushes, deletes, or clears that arrived meanwhile.
    /// Returns false if an acknowledged clear already superseded this read.
    pub(super) fn reconcile_snapshot(
        &self,
        scope: &str,
        snapshot: &HistorySnapshot,
    ) -> Result<bool> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start reconciling synced history")?;
        if !upsert_generation(&transaction, scope, snapshot.generation)? {
            return Ok(false);
        }

        let pending = read_all_pending(&transaction, scope)?;
        if let Some(clear_at) = pending
            .iter()
            .rposition(|op| matches!(op, PendingOp::Clear { .. }))
        {
            let tail = &pending[clear_at + 1..];
            let deleted: HashSet<&str> = tail
                .iter()
                .filter_map(|op| match op {
                    PendingOp::Delete { id, .. } => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            transaction
                .execute(
                    "DELETE FROM history_sync_entries WHERE scope = ?",
                    params![scope],
                )
                .context("cannot reset synced history cache during clear")?;
            for op in tail {
                if let PendingOp::Push { entry, .. } = op
                    && !deleted.contains(entry.id.as_str())
                {
                    insert_synced_entry(&transaction, scope, entry)?;
                }
            }
            prune_synced_entries(&transaction, scope)?;
            transaction
                .commit()
                .context("cannot commit synced history reconciliation")?;
            return Ok(true);
        }

        let snapshot_ids: HashSet<&str> = snapshot
            .items
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        let deleted: HashSet<&str> = pending
            .iter()
            .filter_map(|op| match op {
                PendingOp::Delete { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let confirmed_seqs: Vec<i64> = pending
            .iter()
            .filter_map(|op| match op {
                PendingOp::Push { seq, entry } if snapshot_ids.contains(entry.id.as_str()) => {
                    Some(*seq)
                }
                _ => None,
            })
            .collect();
        if !confirmed_seqs.is_empty() {
            delete_pending_seqs(&transaction, scope, &confirmed_seqs)?;
        }

        transaction
            .execute(
                "DELETE FROM history_sync_entries WHERE scope = ?",
                params![scope],
            )
            .context("cannot replace synced history cache")?;
        for entry in &snapshot.items {
            if !deleted.contains(entry.id.as_str()) {
                insert_synced_entry(&transaction, scope, entry)?;
            }
        }
        for op in &pending {
            if let PendingOp::Push { entry, .. } = op
                && !snapshot_ids.contains(entry.id.as_str())
                && !deleted.contains(entry.id.as_str())
            {
                insert_synced_entry(&transaction, scope, entry)?;
            }
        }
        prune_synced_entries(&transaction, scope)?;
        transaction
            .commit()
            .context("cannot commit synced history reconciliation")?;
        Ok(true)
    }

    pub(super) fn has_pending(&self, scope: &str) -> Result<bool> {
        let present = self
            .open()?
            .query_row(
                "SELECT 1 FROM history_sync_pending WHERE scope = ? LIMIT 1",
                params![scope],
                |_| Ok(()),
            )
            .optional()
            .context("cannot check pending history sync ops")?
            .is_some();
        Ok(present)
    }

    /// Loads `scope`'s display entries from SQLite according to `mode`, capped at
    /// [`HISTORY_LIMIT`].
    pub(super) fn load(&self, scope: &str, mode: LoadMode) -> Result<LocalLoad> {
        let connection = self.open()?;
        let sync_supported = connection
            .query_row(
                "SELECT supported FROM history_sync_state WHERE scope = ?",
                params![scope],
                |row| Ok(row.get::<_, i64>(0)? != 0),
            )
            .optional()
            .context("cannot read history sync support state")?
            .unwrap_or(false);

        let local = load_local(&connection, scope)?;
        let include_synced = match mode {
            LoadMode::LocalOnly => false,
            LoadMode::Synced => true,
            LoadMode::OfflineIfSupported => sync_supported,
        };
        let entries = match include_synced {
            true => {
                let synced = load_synced(&connection, scope)?;
                merge_entries(synced, local, HISTORY_LIMIT)
            }
            false => local
                .into_iter()
                .map(|(played_at_ms, track)| Entry::from_local(played_at_ms, track))
                .take(HISTORY_LIMIT)
                .collect(),
        };
        Ok(LocalLoad {
            entries,
            sync_supported,
        })
    }
}

/// Merges synced history entries and local-only plays newest first, deduplicating synced entries
/// by UUID and local plays by `(track_id, played_at_ms)` without collapsing distinct plays of
/// the same song at different timestamps.
pub(super) fn merge_entries(
    synced: Vec<HistoryEntry>,
    local: Vec<(i64, Track)>,
    limit: usize,
) -> Vec<Entry> {
    let mut entries = Vec::with_capacity(synced.len().saturating_add(local.len()).min(limit));
    let mut seen_ids = HashSet::with_capacity(synced.len());
    let mut synced_keys = HashSet::with_capacity(synced.len());
    for entry in synced {
        if !seen_ids.insert(entry.id.clone()) {
            continue;
        }
        if let Some(id) = entry.track.id.clone() {
            synced_keys.insert((id, entry.played_at_ms));
        }
        entries.push(Entry::from_synced(entry));
    }

    let mut seen_local = HashSet::with_capacity(local.len());
    for (played_at_ms, track) in local {
        if let Some(id) = track.id.clone() {
            let key = (id, played_at_ms);
            if synced_keys.contains(&key) || !seen_local.insert(key) {
                continue;
            }
        }
        entries.push(Entry::from_local(played_at_ms, track));
    }

    entries.sort_by(|a, b| {
        b.played_at_ms
            .cmp(&a.played_at_ms)
            .then_with(|| b.is_synced().cmp(&a.is_synced()))
            .then_with(|| b.sync_id().cmp(&a.sync_id()))
    });
    entries.truncate(limit);
    entries
}

fn load_local(connection: &Connection, scope: &str) -> Result<Vec<(i64, Track)>> {
    let mut query = connection
        .prepare(
            "SELECT track_id, played_at, name, playable, artists, artist_refs, album,
                    album_id, cover, duration_ms, explicit
             FROM plays
             WHERE scope = ?
             ORDER BY played_at DESC
             LIMIT ?",
        )
        .context("cannot prepare listening history read")?;
    let rows = query
        .query_map(params![scope, HISTORY_LIMIT as i64], |row| {
            let refs = row.get_ref(5)?.as_str()?;
            let artist_refs: Arc<[ArtistRef]> = serde_json::from_str(refs).unwrap_or_default();
            let played_at_ms: i64 = row.get(1)?;
            let duration: i64 = row.get(9)?;
            Ok((
                played_at_ms,
                Track {
                    id: Some(TrackId::from(row.get::<_, String>(0)?)),
                    name: row.get(2)?,
                    playable: row.get(3)?,
                    artists: row.get(4)?,
                    artist_refs,
                    album: row.get(6)?,
                    album_id: row.get::<_, Option<String>>(7)?.map(|id| ItemId::read(&id)),
                    cover: row.get(8)?,
                    duration: Duration::from_millis(duration.max(0) as u64),
                    added_at: Some(played_at_ms.div_euclid(1_000)),
                    explicit: row.get(10)?,
                    ..Default::default()
                },
            ))
        })
        .context("cannot read listening history")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("cannot decode listening history")
}

fn load_synced(connection: &Connection, scope: &str) -> Result<Vec<HistoryEntry>> {
    let mut query = connection
        .prepare(
            "SELECT id, played_at, track
             FROM history_sync_entries
             WHERE scope = ?
             ORDER BY played_at DESC, id DESC
             LIMIT ?",
        )
        .context("cannot prepare synced listening history read")?;
    let rows = query
        .query_map(params![scope, HISTORY_LIMIT as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .context("cannot read synced listening history")?;
    let mut entries = Vec::new();
    for row in rows {
        let (id, played_at_ms, track_json) =
            row.context("cannot decode synced listening history")?;
        match serde_json::from_str::<Track>(&track_json) {
            Ok(mut track) => {
                track.added_at = Some(played_at_ms.div_euclid(1_000));
                entries.push(HistoryEntry {
                    id,
                    played_at_ms,
                    track,
                });
            }
            Err(error) => {
                log::warn!("history: skipping unreadable cached synced play {id}: {error}");
            }
        }
    }
    Ok(entries)
}

fn select_rows<P: rusqlite::Params>(
    transaction: &Transaction<'_>,
    sql: &str,
    params: P,
) -> Result<Vec<Row>> {
    let mut query = transaction
        .prepare(sql)
        .context("cannot prepare a play read")?;
    query
        .query_map(params, |row| {
            (0..COLUMN_COUNT)
                .map(|column| row.get::<_, Value>(column))
                .collect::<rusqlite::Result<Row>>()
        })
        .context("cannot read a play")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("cannot decode a play")
}

fn prune_local(transaction: &Transaction<'_>, scope: &str) -> Result<()> {
    transaction
        .execute(
            "DELETE FROM plays
             WHERE scope = ?1
               AND rowid NOT IN (
                   SELECT rowid FROM plays
                   WHERE scope = ?1
                   ORDER BY played_at DESC
                   LIMIT ?2
               )",
            params![scope, HISTORY_LIMIT as i64],
        )
        .context("cannot trim listening history")?;
    Ok(())
}

fn prune_synced_entries(transaction: &Transaction<'_>, scope: &str) -> Result<()> {
    transaction
        .execute(
            "DELETE FROM history_sync_entries
             WHERE scope = ?1
               AND id NOT IN (
                   SELECT id FROM history_sync_entries
                   WHERE scope = ?1
                   ORDER BY played_at DESC, id DESC
                   LIMIT ?2
               )",
            params![scope, HISTORY_LIMIT as i64],
        )
        .context("cannot trim synced listening history cache")?;
    Ok(())
}

fn prune_pending_pushes(transaction: &Transaction<'_>, scope: &str) -> Result<()> {
    transaction
        .execute(
            "DELETE FROM history_sync_pending
             WHERE scope = ?1
               AND kind = 'push'
               AND seq NOT IN (
                   SELECT seq FROM history_sync_pending
                   WHERE scope = ?1 AND kind = 'push'
                   ORDER BY played_at DESC, seq DESC
                   LIMIT ?2
               )",
            params![scope, HISTORY_LIMIT as i64],
        )
        .context("cannot trim pending listening history pushes")?;
    Ok(())
}

/// Rejects a response older than the last clear under the same lock as the row changes.
fn upsert_generation(transaction: &Transaction<'_>, scope: &str, generation: u64) -> Result<bool> {
    let generation = i64::try_from(generation).unwrap_or(i64::MAX);
    let changed = transaction
        .execute(
            "INSERT INTO history_sync_state (scope, supported, generation)
             VALUES (?1, 1, ?2)
             ON CONFLICT(scope) DO UPDATE SET
                 supported = 1,
                 generation = excluded.generation
             WHERE COALESCE(generation, 0) <= excluded.generation",
            params![scope, generation],
        )
        .context("cannot update history sync generation")?;
    Ok(changed != 0)
}

fn insert_synced_entry(
    transaction: &Transaction<'_>,
    scope: &str,
    entry: &HistoryEntry,
) -> Result<()> {
    let track_json =
        serde_json::to_string(&entry.track).context("cannot encode synced history track")?;
    transaction
        .execute(
            "INSERT OR IGNORE INTO history_sync_entries (scope, id, played_at, track)
             VALUES (?, ?, ?, ?)",
            params![scope, entry.id, entry.played_at_ms, track_json],
        )
        .context("cannot cache synced history entry")?;
    Ok(())
}

fn delete_pending_seqs(transaction: &Transaction<'_>, scope: &str, seqs: &[i64]) -> Result<()> {
    for &seq in seqs {
        transaction
            .execute(
                "DELETE FROM history_sync_pending WHERE scope = ? AND seq = ?",
                params![scope, seq],
            )
            .context("cannot remove pending history sync op")?;
    }
    Ok(())
}

fn read_all_pending(transaction: &Transaction<'_>, scope: &str) -> Result<Vec<PendingOp>> {
    let mut query = transaction
        .prepare(
            "SELECT seq, kind, entry_id, played_at, track
             FROM history_sync_pending
             WHERE scope = ?
             ORDER BY seq ASC",
        )
        .context("cannot prepare pending history sync scan")?;
    let rows = query
        .query_map(params![scope], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .context("cannot scan pending history sync ops")?;
    let mut ops = Vec::new();
    for row in rows {
        let (seq, kind, entry_id, played_at, track_json) =
            row.context("cannot decode pending history sync row")?;
        if let Some(op) = decode_pending(seq, &kind, entry_id, played_at, track_json) {
            ops.push(op);
        }
    }
    Ok(ops)
}

fn decode_pending(
    seq: i64,
    kind: &str,
    entry_id: Option<String>,
    played_at: Option<i64>,
    track_json: Option<String>,
) -> Option<PendingOp> {
    match kind {
        "push" => {
            let id = entry_id?;
            let played_at_ms = played_at?;
            let mut track: Track = serde_json::from_str(&track_json?).ok()?;
            track.added_at = Some(played_at_ms.div_euclid(1_000));
            Some(PendingOp::Push {
                seq,
                entry: Box::new(HistoryEntry {
                    id,
                    played_at_ms,
                    track,
                }),
            })
        }
        "delete" => Some(PendingOp::Delete { seq, id: entry_id? }),
        "clear" => Some(PendingOp::Clear { seq }),
        _ => None,
    }
}
