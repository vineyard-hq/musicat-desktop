//! Cross-device playback state sync over [`music::features::PlaybackSync`].
//!
//! Fetches a recent checkpoint from another device on sign-in, reconnect, or toggle-on and
//! offers an actionable toast without modifying local playback until the listener explicitly
//! chooses to continue. Reports intentional active listening, pauses, seeks and periodic
//! progress for provider-eligible catalog tracks using compare-and-swap revisions.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use gpui::{App, Context, Entity, Task};
use logic::live::ListenMode;
use music::features::PlaybackSync;
use music::sync::{
    PLAYBACK_PAST_LIMIT, PLAYBACK_UPCOMING_LIMIT, PlaybackPosition, PlaybackSnapshot,
    PlaybackWrite, StalePlayback, Unread,
};
use music::{ArtistRef, Track, TrackId};
use tokio::task::AbortHandle;

use super::{Intent, Playback, PlaybackState};
use crate::{Io, Network, Outcome, Reconnected, SessionState, Shelf, Toast, Toasts, join};

/// How often active playback reports its position while playing (~20–30s).
const PROGRESS_INTERVAL: Duration = Duration::from_secs(25);
/// Delay before flushing a queue-only edit while actively playing so rapid edits coalesce.
const QUEUE_DEBOUNCE: Duration = Duration::from_millis(1500);
/// Minimum position change before a pause or periodic report sends a position-only patch.
const MIN_POSITION_DELTA: Duration = Duration::from_secs(1);
/// Maximum age of another device's checkpoint to offer "Continue on this device".
const CHECKPOINT_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1_000;

/// Aborts the underlying tokio task when the owning GPUI task is dropped or replaced.
pub(super) struct AbortOnDrop(AbortHandle);

impl AbortOnDrop {
    /// The guard of the tokio task `handle` waits on.
    pub(super) fn of<T>(handle: &tokio::task::JoinHandle<T>) -> Self {
        Self(handle.abort_handle())
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Identifies one remote checkpoint revision from a specific device so the same checkpoint is
/// not offered again once shown or dismissed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CheckpointKey {
    device_id: String,
    revision: u64,
}

impl CheckpointKey {
    fn of(snapshot: &PlaybackSnapshot) -> Self {
        Self {
            device_id: snapshot.device_id.clone(),
            revision: snapshot.revision,
        }
    }
}

/// A remote checkpoint currently offered via toast and awaiting an explicit listener decision.
struct PendingOffer {
    id: u64,
    snapshot: Box<PlaybackSnapshot>,
}

/// Compact identity of the synced queue window (eligible provider ids in order), used to tell
/// whether a queue edit or track switch requires a full `PUT` or a position-only `PATCH`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QueueFingerprint {
    current: String,
    past: Vec<String>,
    upcoming: Vec<String>,
}

impl QueueFingerprint {
    fn of_write(write: &PlaybackWrite) -> Option<Self> {
        Some(Self {
            current: write.current.provider_id()?.to_owned(),
            past: write
                .past
                .iter()
                .filter_map(|track| track.provider_id().map(str::to_owned))
                .collect(),
            upcoming: write
                .upcoming
                .iter()
                .filter_map(|track| track.provider_id().map(str::to_owned))
                .collect(),
        })
    }
}

/// Rows of a continued checkpoint this build could not play, with the playable queue they were
/// read among, so a write that still plays through that queue puts them back for other clients.
#[derive(Clone, Debug, PartialEq)]
struct Carried {
    /// Provider ids of the checkpoint's past, current and upcoming songs, in that order.
    queue: Vec<String>,
    /// The queue's generation once the checkpoint was restored into it. Replacing or clearing
    /// the queue moves it on, so the rows die with the queue they were continued in.
    generation: u64,
    /// The revision of the continued checkpoint.
    revision: u64,
    /// The provider and account the checkpoint was continued under.
    account: (String, String),
    unread: Vec<Unread>,
}

impl Carried {
    /// What a continued checkpoint leaves to carry once restored for `account` into a queue at
    /// `generation`, or `None` when it skipped nothing.
    fn of(
        snapshot: &PlaybackSnapshot,
        generation: u64,
        account: Option<(String, String)>,
    ) -> Option<Self> {
        if snapshot.unread.is_empty() {
            return None;
        }
        Some(Self {
            queue: queue_ids(&snapshot.past, &snapshot.current, &snapshot.upcoming)?,
            generation,
            revision: snapshot.revision,
            account: account?,
            unread: snapshot.unread.clone(),
        })
    }

    /// Whether `account`'s server checkpoint, read as `remote`, still holds these rows: it is
    /// the continued one, or one this device wrote since while still playing through it, so
    /// the rows are this device's to put back.
    /// Another device's newer checkpoint may have meant to drop them.
    fn holds(
        &self,
        remote: Option<&PlaybackSnapshot>,
        device_id: &str,
        account: Option<&(String, String)>,
    ) -> bool {
        account == Some(&self.account)
            && remote.is_some_and(|remote| {
                remote.revision == self.revision
                    || (remote.device_id == device_id && remote.revision > self.revision)
            })
    }

    /// These rows after a repeat-all rewind moved the queue from generation `before` to
    /// `after`. A rewind rebuilds the queue, so they last only when it was still the continued
    /// queue, is not shuffled, and plays exactly the continued songs in the same order.
    fn rewound(self, before: u64, after: u64, shuffled: bool, queue: &[String]) -> Option<Self> {
        (before == self.generation && !shuffled && queue == self.queue.as_slice()).then_some(Self {
            generation: after,
            ..self
        })
    }

    /// The rows to send with `write` for `account` from a queue at `generation` whose songs
    /// that travel are `whole`, with gaps counted over the write's own queue. `None` once the
    /// listener's queue no longer plays exactly the checkpoint's: another account, a new queue,
    /// an edit or a shuffle leaves no place to put them back, so the rows are let go. The write
    /// leaves out its oldest past songs only because the past is full, or its last upcoming
    /// songs only because the upcoming list is. Rows beside songs it leaves out are not sent with
    /// it.
    fn place(
        &self,
        write: &PlaybackWrite,
        whole: &[String],
        generation: u64,
        account: Option<&(String, String)>,
    ) -> Option<Vec<Unread>> {
        if generation != self.generation
            || account != Some(&self.account)
            || whole != self.queue.as_slice()
        {
            return None;
        }
        let sent = queue_ids(&write.past, &write.current, &write.upcoming)?;
        let left_out = self.queue.len().checked_sub(sent.len())?;
        let full_past = write.past.len() >= PLAYBACK_PAST_LIMIT;
        let full_upcoming = write.upcoming.len() >= PLAYBACK_UPCOMING_LIMIT;
        // both lists full send every song a checkpoint holds, so at most one side leaves any out
        let dropped = match (left_out, full_past, full_upcoming) {
            (0, _, _) => 0,
            (_, true, false) => left_out,
            (_, false, true) => 0,
            _ => return None,
        };
        if self.queue[dropped..dropped + sent.len()] != sent[..] {
            return None;
        }
        Some(
            self.unread
                .iter()
                .filter_map(|row| {
                    Some(Unread {
                        gap: row
                            .gap
                            .checked_sub(dropped)
                            .filter(|gap| *gap <= sent.len())?,
                        row: row.row.clone(),
                    })
                })
                .collect(),
        )
    }
}

/// Whether a playback sync write replaces the whole queue window or updates only the position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteKind {
    Position,
    Full,
}

/// Why a playback sync write was requested, which governs CAS conflict retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteReason {
    /// Periodic progress report while playing; never overwrites another device on conflict.
    Periodic,
    /// Pause or seek report; never overwrites another device on conflict.
    Pause,
    /// Intentional active playback start, track switch, or queue edit while playing.
    Explicit,
}

/// A reconnect can retry a transport error but cannot take over another device's checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    Fresh,
    Resume,
    Retried,
}

/// A coalesced playback sync write waiting for an in-flight read or write to finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingWrite {
    kind: WriteKind,
    reason: WriteReason,
    claim: Claim,
}

impl PendingWrite {
    /// A delayed retry cannot schedule another retry or displace another device.
    fn fresh_claim(self) -> bool {
        self.reason == WriteReason::Explicit && self.claim == Claim::Fresh
    }

    /// A missing acknowledgement can be retried once after reading back the server revision.
    fn retryable(self) -> bool {
        self.reason == WriteReason::Explicit && self.claim != Claim::Retried
    }

    fn new(kind: WriteKind, reason: WriteReason) -> Self {
        Self {
            kind,
            reason,
            claim: Claim::Fresh,
        }
    }

    /// Coalesces a newer write request into an already queued one, keeping the wider payload,
    /// stronger intent, and the retry budget of the newest explicit action.
    fn merge(self, newer: Self) -> Self {
        let kind = match (self.kind, newer.kind) {
            (WriteKind::Full, _) | (_, WriteKind::Full) => WriteKind::Full,
            (WriteKind::Position, WriteKind::Position) => WriteKind::Position,
        };
        let reason = match (self.reason, newer.reason) {
            (WriteReason::Explicit, _) | (_, WriteReason::Explicit) => WriteReason::Explicit,
            (WriteReason::Pause, _) | (_, WriteReason::Pause) => WriteReason::Pause,
            (WriteReason::Periodic, WriteReason::Periodic) => WriteReason::Periodic,
        };
        Self {
            kind,
            reason,
            claim: match (self.reason, newer.reason) {
                (_, WriteReason::Explicit) => newer.claim,
                (WriteReason::Explicit, _) => self.claim,
                _ if newer.claim == Claim::Retried => Claim::Retried,
                _ => self.claim,
            },
        }
    }
}

/// Why `GET /playback` is being read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchPurpose {
    /// Initial check on sign-in, reconnect, or toggle-on.
    Bootstrap,
    /// Refresh after a `409 StalePlayback` conflict to learn the server's new revision and owner.
    Conflict { reason: WriteReason, retried: bool },
}

/// Decision taken from the remote snapshot returned by a bootstrap `GET /playback`.
#[derive(Debug, PartialEq)]
enum BootstrapOutcome {
    /// Dispatch a write immediately (either a queued write or a resume write for continuing
    /// buffered playback), optionally restoring active listening and periodic progress.
    Write {
        revision: u64,
        owned_by_self: bool,
        write: PendingWrite,
        resume_active: bool,
    },
    /// Keep the refreshed revision without writing, optionally offering another device's recent
    /// checkpoint.
    Idle {
        revision: u64,
        owned_by_self: bool,
        offer: Option<Box<PlaybackSnapshot>>,
    },
}

/// Decision taken from the remote snapshot returned after a `409 StalePlayback` conflict.
#[derive(Debug, PartialEq)]
enum ConflictOutcome {
    /// Retry the write once against the refreshed revision.
    Retry { revision: u64, owned_by_self: bool },
    /// Yield ownership to the server's current owner, optionally offering its recent checkpoint.
    Yield(Option<Box<PlaybackSnapshot>>),
}

/// What a periodic sync progress tick should do given current ownership and in-flight work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProgressAction {
    /// Stop the periodic progress timer because this device neither owns playback nor has an
    /// active claim or in-flight request.
    Stop,
    /// Keep the timer alive while an in-flight read or write finishes.
    Wait,
    /// Retry a transiently failed initial explicit claim with a bounded `Full` write.
    RetryClaim,
    /// Report normal periodic progress for the owned playback session.
    Report,
}

/// What a single write request sent over the wire, kept until its response lands.
enum SentWrite {
    Full {
        fingerprint: QueueFingerprint,
        position: Duration,
    },
    Position {
        position: Duration,
    },
}

/// Cross-device playback sync state held by [`Playback`].
pub(super) struct SyncState {
    enabled: bool,
    network_lost: bool,
    /// Bumped on every reset (sign-out, offline, toggle-off, account switch) so late network
    /// responses and obsolete toast actions are ignored.
    epoch: u64,
    next_offer_id: u64,
    device_id: Option<String>,
    account: Option<(String, String)>,
    bootstrapped: bool,
    known_revision: Option<u64>,
    owned_by_self: bool,
    /// True only after intentional active playback of an eligible track in the current epoch.
    /// Stays false across paused startup restore and remote checkpoint restore.
    active_listening: bool,
    /// True when an intentional explicit ownership claim failed transiently before gaining
    /// ownership, so periodic progress retries it while playback continues.
    pending_claim: bool,
    last_synced_queue: Option<QueueFingerprint>,
    last_sent_position: Option<Duration>,
    pending_offer: Option<PendingOffer>,
    offer_toast: Option<usize>,
    seen_checkpoint: Option<CheckpointKey>,
    /// Rows of the checkpoint the listener continued here that this build could not play. They
    /// last while the server holds that checkpoint or this device's writes after it, through
    /// the resets of network recovery, and go on sign-out or when sync is turned off.
    carried: Option<Carried>,
    pending_write: Option<PendingWrite>,
    fetch_task: Option<Task<()>>,
    write_task: Option<Task<()>>,
    progress_task: Option<Task<()>>,
    debounce_task: Option<Task<()>>,
}

impl SyncState {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            network_lost: false,
            epoch: 0,
            next_offer_id: 0,
            device_id: None,
            account: None,
            bootstrapped: false,
            known_revision: None,
            owned_by_self: false,
            active_listening: false,
            pending_claim: false,
            last_synced_queue: None,
            last_sent_position: None,
            pending_offer: None,
            offer_toast: None,
            seen_checkpoint: None,
            carried: None,
            pending_write: None,
            fetch_task: None,
            write_task: None,
            progress_task: None,
            debounce_task: None,
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Drops every retained async task without disturbing settings flags, for app shutdown.
    pub(super) fn stop_tasks(&mut self) {
        self.fetch_task = None;
        self.write_task = None;
        self.progress_task = None;
        self.debounce_task = None;
    }

    /// Cancels all in-flight sync work, bumps the epoch to invalidate late responses and toast
    /// callbacks, and clears session sync state. Returns any active offer toast id to close.
    fn reset(&mut self) -> Option<usize> {
        self.epoch = self.epoch.wrapping_add(1);
        self.stop_tasks();
        self.device_id = None;
        self.account = None;
        self.bootstrapped = false;
        self.known_revision = None;
        self.owned_by_self = false;
        self.active_listening = false;
        self.pending_claim = false;
        self.last_synced_queue = None;
        self.last_sent_position = None;
        self.pending_offer = None;
        self.seen_checkpoint = None;
        self.pending_write = None;
        self.offer_toast.take()
    }

    /// Stages a remote checkpoint offer and returns its `(epoch, offer_id)` and any previous
    /// offer toast id that should be closed.
    fn stage_offer(&mut self, snapshot: PlaybackSnapshot) -> (u64, u64, Option<usize>) {
        self.next_offer_id = self.next_offer_id.wrapping_add(1);
        let offer_id = self.next_offer_id;
        self.seen_checkpoint = Some(CheckpointKey::of(&snapshot));
        self.pending_offer = Some(PendingOffer {
            id: offer_id,
            snapshot: Box::new(snapshot),
        });
        (self.epoch, offer_id, self.offer_toast.take())
    }

    /// Claims the offered checkpoint only when `epoch` and `offer_id` still match the active
    /// offer, rejecting obsolete toast actions.
    fn take_offer(
        &mut self,
        epoch: u64,
        offer_id: u64,
    ) -> Option<(Box<PlaybackSnapshot>, Option<usize>)> {
        if self.epoch != epoch
            || self
                .pending_offer
                .as_ref()
                .is_none_or(|offer| offer.id != offer_id)
        {
            return None;
        }
        let offer = self.pending_offer.take()?;
        Some((offer.snapshot, self.offer_toast.take()))
    }

    /// Dismisses the pending offer only when `epoch` and `offer_id` still match it.
    fn dismiss_offer(&mut self, epoch: u64, offer_id: u64) -> bool {
        if self.epoch != epoch
            || self
                .pending_offer
                .as_ref()
                .is_none_or(|offer| offer.id != offer_id)
        {
            return false;
        }
        self.pending_offer = None;
        self.offer_toast = None;
        true
    }

    /// Drops any active offer when the listener starts playing locally instead, returning its
    /// toast id to close.
    fn drop_offer(&mut self) -> Option<usize> {
        self.pending_offer = None;
        self.offer_toast.take()
    }
}

impl Playback {
    /// Subscribes playback sync to [`Network`] connectivity changes once `Musicat` is installed.
    pub(super) fn watch_sync_network(&mut self, network: &Entity<Network>, cx: &mut Context<Self>) {
        self.sync.network_lost = Network::lost(cx);
        cx.observe(network, |this, _, cx| this.on_sync_network_change(cx))
            .detach();
        cx.subscribe(network, |this, _, _: &Reconnected, cx| {
            this.on_sync_network_change(cx);
        })
        .detach();
        if !self.sync.network_lost && !self.sync.bootstrapped && self.sync.fetch_task.is_none() {
            self.on_sync_session_change(cx);
        }
    }

    /// Applies a toggle of [`AppSettings::playback_sync`], cancelling and clearing state when
    /// turned off and bootstrapping when turned back on.
    pub(super) fn set_playback_sync_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.sync.enabled == enabled {
            return;
        }
        self.sync.enabled = enabled;
        match enabled {
            true => self.on_sync_session_change(cx),
            false => self.forget_sync(cx),
        }
    }

    /// Handles `SessionEvent::SignedIn` and `SessionEvent::Reconnected` for playback sync.
    pub(super) fn on_sync_session_change(&mut self, cx: &mut Context<Self>) {
        let Some(sync) = self.sync_feature(cx) else {
            self.clear_sync(cx);
            return;
        };
        let account = self.sync_account(cx);
        if self.sync.account != account {
            self.clear_sync(cx);
            self.sync.account = account;
        }
        if !self.sync.bootstrapped && self.sync.fetch_task.is_none() {
            self.start_sync_fetch(sync, FetchPurpose::Bootstrap, cx);
        }
    }

    /// Handles `SessionEvent::Reconnected` by clearing stale revision state before re-checking.
    pub(super) fn on_sync_reconnected(&mut self, cx: &mut Context<Self>) {
        self.clear_sync(cx);
        self.on_sync_session_change(cx);
    }

    /// Cancels and clears sync state when the network drops, and re-bootstraps when it returns.
    fn on_sync_network_change(&mut self, cx: &mut Context<Self>) {
        let lost = Network::lost(cx);
        if lost == self.sync.network_lost {
            return;
        }
        self.sync.network_lost = lost;
        self.clear_sync(cx);
        if !lost {
            self.on_sync_session_change(cx);
        }
    }

    /// Cancels every sync task, closes any offer toast, and clears all sync session state. The
    /// rows carried for a continued checkpoint stay, tied to its account and queue, so network
    /// recovery can still put them back.
    pub(super) fn clear_sync(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.sync.reset() {
            Toasts::close(id, cx);
        }
    }

    /// Keeps the carried rows through a repeat-all rewind of the queue that was at generation
    /// `before`, or lets them go when the rewound queue is not the continued one.
    pub(super) fn on_sync_rewound(&mut self, before: u64, cx: &mut Context<Self>) {
        let Some(carried) = self.sync.carried.take() else {
            return;
        };
        // which songs travel is the provider's to say, whether or not sync can reach it now
        let Some(sync) = self
            .session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn PlaybackSync>()
        else {
            return;
        };
        let queue = self.queue.read(cx);
        let tracks = queue
            .past()
            .chain(queue.current())
            .chain(queue.chosen_upcoming());
        let ids = eligible_ids(&*sync, tracks);
        self.sync.carried = carried.rewound(before, queue.generation(), queue.shuffle(), &ids);
    }

    /// Clears sync state like [`Self::clear_sync`] and lets go of the carried rows too, for
    /// sign-out and turning sync off.
    pub(super) fn forget_sync(&mut self, cx: &mut Context<Self>) {
        self.clear_sync(cx);
        self.sync.carried = None;
    }

    /// Reports intentional active listening once the engine confirms playback of an eligible
    /// track, dismissing any stale remote checkpoint offer and arming periodic progress.
    pub(super) fn on_sync_playing(&mut self, cx: &mut Context<Self>) {
        if !super::preview::told(self.preview.as_ref()) || self.steered(cx).is_some() {
            return;
        }
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        let Some(track) = self.track.as_ref() else {
            return;
        };
        if !is_eligible_track(&*sync, track) {
            self.on_sync_ineligible();
            return;
        }
        self.sync.active_listening = true;
        self.sync.pending_claim = false;
        if let Some(id) = self.sync.drop_offer() {
            Toasts::close(id, cx);
        }
        let fingerprint = self.sync_queue_fingerprint(&*sync, cx);
        let needs_full = !self.sync.owned_by_self || self.sync.last_synced_queue != fingerprint;
        if needs_full {
            self.request_sync_write(WriteKind::Full, WriteReason::Explicit, cx);
        } else {
            let pos = self.live_position();
            let moved = self
                .sync
                .last_sent_position
                .is_none_or(|sent| pos.abs_diff(sent) >= MIN_POSITION_DELTA);
            if moved || self.sync.progress_task.is_none() {
                self.request_sync_write(WriteKind::Position, WriteReason::Explicit, cx);
            }
        }
        if self.sync.progress_task.is_none() {
            self.arm_sync_progress(cx);
        }
    }

    /// Stops periodic progress and reports the pause position, but only after intentional active
    /// listening on this device — never from a paused startup or restored queue.
    pub(super) fn on_sync_paused(&mut self, cx: &mut Context<Self>) {
        self.sync.progress_task = None;
        self.sync.debounce_task = None;
        self.sync.pending_claim = false;
        if !super::preview::told(self.preview.as_ref())
            || !self.sync.active_listening
            || self.steered(cx).is_some()
        {
            return;
        }
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        let Some(track) = self.track.as_ref() else {
            return;
        };
        if !is_eligible_track(&*sync, track) {
            self.on_sync_ineligible();
            return;
        }
        if !self.sync.owned_by_self && self.sync.write_task.is_none() {
            return;
        }
        let fingerprint = self.sync_queue_fingerprint(&*sync, cx);
        let queue_changed = self.sync.last_synced_queue != fingerprint;
        let pos = self.position;
        let moved = self
            .sync
            .last_sent_position
            .is_none_or(|sent| pos.abs_diff(sent) >= MIN_POSITION_DELTA);
        if queue_changed {
            self.request_sync_write(WriteKind::Full, WriteReason::Pause, cx);
        } else if moved {
            self.request_sync_write(WriteKind::Position, WriteReason::Pause, cx);
        }
    }

    /// Reports a seek position when this device already owns active playback, and resets the
    /// periodic progress timer while playing.
    pub(super) fn on_sync_seeked(&mut self, cx: &mut Context<Self>) {
        if !super::preview::told(self.preview.as_ref())
            || !self.sync.active_listening
            || self.steered(cx).is_some()
        {
            return;
        }
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        let Some(track) = self.track.as_ref() else {
            return;
        };
        if !is_eligible_track(&*sync, track) {
            self.on_sync_ineligible();
            return;
        }
        if !self.sync.owned_by_self && self.sync.write_task.is_none() {
            return;
        }
        let fingerprint = self.sync_queue_fingerprint(&*sync, cx);
        let kind = match self.sync.last_synced_queue == fingerprint {
            true => WriteKind::Position,
            false => WriteKind::Full,
        };
        self.request_sync_write(kind, WriteReason::Pause, cx);
        if self.state == PlaybackState::Playing {
            self.arm_sync_progress(cx);
        }
    }

    /// Stops periodic sync timers when playback ends or fails without writing an ended track.
    pub(super) fn on_sync_stopped(&mut self) {
        self.sync.progress_task = None;
        self.sync.debounce_task = None;
        self.sync.pending_claim = false;
        self.sync.pending_write = None;
        if self.track.is_none() {
            self.sync.active_listening = false;
        }
    }

    /// Debounces queue-only edits while actively playing an eligible track. Ignored while paused
    /// or when only local files, stations, outside tracks, or radio suggestions changed.
    pub(super) fn on_sync_queue_changed(&mut self, cx: &mut Context<Self>) {
        if self.state != PlaybackState::Playing
            || !self.sync.active_listening
            || self.steered(cx).is_some()
        {
            return;
        }
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        let Some(fingerprint) = self.sync_queue_fingerprint(&*sync, cx) else {
            return;
        };
        if self.sync.last_synced_queue.as_ref() == Some(&fingerprint) {
            return;
        }
        let epoch = self.sync.epoch;
        self.sync.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(QUEUE_DEBOUNCE).await;
            this.update(cx, |this, cx| {
                this.sync.debounce_task = None;
                if this.sync.epoch != epoch
                    || this.state != PlaybackState::Playing
                    || !this.sync.active_listening
                    || this.steered(cx).is_some()
                {
                    return;
                }
                this.request_sync_write(WriteKind::Full, WriteReason::Explicit, cx);
            })
            .ok();
        }));
    }

    /// Stops active sync reporting when playback moves onto a local file, station, or outside song.
    fn on_sync_ineligible(&mut self) {
        self.sync.active_listening = false;
        self.sync.pending_claim = false;
        self.sync.progress_task = None;
        self.sync.debounce_task = None;
        self.sync.pending_write = None;
    }

    /// Whether the engine is actively playing a confirmed, provider-eligible track locally.
    fn is_playing_eligible_sync_track(&self, sync: &dyn PlaybackSync, cx: &App) -> bool {
        self.state == PlaybackState::Playing
            && self.steered(cx).is_none()
            && self.track.as_ref().is_some_and(|track| {
                is_eligible_track(sync, track) && self.heard.as_ref() == track.id.as_ref()
            })
    }

    /// Returns the signed-in provider's [`PlaybackSync`] feature when sync is enabled, online,
    /// supported by the active streaming account, and not set aside for listen together.
    fn sync_feature(&self, cx: &App) -> Option<Arc<dyn PlaybackSync>> {
        // a listen together session's songs are not this account's own listening
        if !self.sync.enabled || self.together || Network::lost(cx) {
            return None;
        }
        let session = self.session.read(cx);
        if session.local_only() || !matches!(session.state(), SessionState::SignedIn(_)) {
            return None;
        }
        session
            .features_of(Shelf::Streaming)
            .get::<dyn PlaybackSync>()
    }

    fn sync_account(&self, cx: &App) -> Option<(String, String)> {
        let session = self.session.read(cx);
        session
            .provider_slug()
            .zip(session.account_id())
            .map(|(slug, id)| (slug.to_owned(), id.to_owned()))
    }

    /// Returns this installation's retained anonymous sync device UUID, caching it for the epoch.
    fn sync_device_id(&mut self, cx: &mut Context<Self>) -> String {
        if let Some(id) = &self.sync.device_id {
            return id.clone();
        }
        let id = self
            .settings
            .update(cx, |settings, cx| settings.sync_device_id(cx));
        self.sync.device_id = Some(id.clone());
        id
    }

    fn sync_queue_fingerprint(
        &self,
        sync: &dyn PlaybackSync,
        cx: &App,
    ) -> Option<QueueFingerprint> {
        let current = self
            .track
            .as_ref()
            .filter(|track| is_eligible_track(sync, track))?;
        let current_id = current.provider_id()?.to_owned();
        let queue = self.queue.read(cx);
        let mut past: Vec<String> = queue
            .past()
            .filter(|track| is_eligible_track(sync, track))
            .filter_map(|track| track.provider_id().map(str::to_owned))
            .collect();
        if past.len() > PLAYBACK_PAST_LIMIT {
            past.drain(..past.len() - PLAYBACK_PAST_LIMIT);
        }
        let upcoming = queue
            .chosen_upcoming()
            .filter(|track| is_eligible_track(sync, track))
            .take(PLAYBACK_UPCOMING_LIMIT)
            .filter_map(|track| track.provider_id().map(str::to_owned))
            .collect();
        Some(QueueFingerprint {
            current: current_id,
            past,
            upcoming,
        })
    }

    /// Starts a retained `GET /playback` request on `Io::global`, aborting any prior fetch.
    fn start_sync_fetch(
        &mut self,
        sync: Arc<dyn PlaybackSync>,
        purpose: FetchPurpose,
        cx: &mut Context<Self>,
    ) {
        let epoch = self.sync.epoch;
        let io = Io::global(cx);
        let request = io.spawn(async move {
            // Keep the original fetch purpose and queued intent during a transient outage.
            // In particular a conflict must learn the new revision before another PUT.
            match sync.playback().await {
                Ok(snapshot) => Ok(snapshot),
                Err(_) => {
                    tokio::time::sleep(PROGRESS_INTERVAL).await;
                    sync.playback().await
                }
            }
        });
        let abort = AbortOnDrop(request.abort_handle());
        self.sync.fetch_task = Some(cx.spawn(async move |this, cx| {
            let _abort = abort;
            let result = join(request).await;
            this.update(cx, |this, cx| {
                this.on_sync_fetched(epoch, purpose, result, cx)
            })
            .ok();
        }));
    }

    fn on_sync_fetched(
        &mut self,
        epoch: u64,
        purpose: FetchPurpose,
        result: Result<Option<PlaybackSnapshot>>,
        cx: &mut Context<Self>,
    ) {
        if self.sync.epoch != epoch {
            return;
        }
        self.sync.fetch_task = None;
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        let remote = match result {
            Ok(remote) => {
                Network::reached(cx);
                // Rows carried from the checkpoint continued here outlive a lost reply or a
                // reconnect, but not another device's write.
                let device_id = self.sync_device_id(cx);
                let account = self.sync_account(cx);
                if let Some(carried) = &self.sync.carried
                    && !carried.holds(remote.as_ref(), &device_id, account.as_ref())
                {
                    self.sync.carried = None;
                }
                remote.and_then(|snapshot| sanitize_checkpoint(&*sync, snapshot))
            }
            Err(error) => {
                self.sync.pending_write = None;
                self.sync.known_revision = None;
                self.sync.owned_by_self = false;
                // Like a failed write, an outage while listening here keeps a retried claim
                // pending so progress resumes. The retry reads first and yields to another owner.
                self.sync.pending_claim =
                    self.state == PlaybackState::Playing && self.sync.active_listening;
                if self.sync.pending_claim && self.sync.progress_task.is_none() {
                    self.arm_sync_progress(cx);
                }
                log::warn!("playback sync: cannot read remote playback state: {error:#}");
                crate::noted(&error, cx);
                return;
            }
        };
        let device_id = self.sync_device_id(cx);
        let now_ms = now_utc_ms();

        match purpose {
            FetchPurpose::Bootstrap => {
                self.sync.bootstrapped = true;
                let queued = self.sync.pending_write.take();
                let continuing_playback = self.is_playing_eligible_sync_track(&*sync, cx);
                match decide_bootstrap_refresh(
                    remote,
                    &device_id,
                    now_ms,
                    queued,
                    self.sync.active_listening,
                    continuing_playback,
                    self.sync.seen_checkpoint.as_ref(),
                ) {
                    BootstrapOutcome::Write {
                        revision,
                        owned_by_self,
                        write,
                        resume_active,
                    } => {
                        self.sync.known_revision = Some(revision);
                        self.sync.owned_by_self = owned_by_self;
                        self.sync.pending_claim = false;
                        if resume_active {
                            self.sync.active_listening = true;
                        }
                        self.dispatch_sync_write(write, cx);
                        if resume_active && self.sync.progress_task.is_none() {
                            self.arm_sync_progress(cx);
                        }
                    }
                    BootstrapOutcome::Idle {
                        revision,
                        owned_by_self,
                        offer,
                    } => {
                        self.sync.known_revision = Some(revision);
                        self.sync.owned_by_self = owned_by_self;
                        self.sync.pending_claim = false;
                        if let Some(snapshot) = offer {
                            self.offer_synced_checkpoint(*snapshot, cx);
                        }
                    }
                }
            }
            FetchPurpose::Conflict { reason, retried } => {
                self.sync.bootstrapped = true;
                let remote_revision = remote.as_ref().map_or(0, |snapshot| snapshot.revision);
                self.sync.known_revision = Some(remote_revision);
                let queued = self.sync.pending_write.take();
                let (effective_reason, effective_retried) =
                    conflict_intent(reason, retried, queued);
                let actively_playing =
                    self.state == PlaybackState::Playing && self.sync.active_listening;
                match decide_conflict_refresh(
                    remote,
                    &device_id,
                    now_ms,
                    effective_reason,
                    effective_retried,
                    actively_playing,
                    self.sync.seen_checkpoint.as_ref(),
                ) {
                    ConflictOutcome::Retry {
                        revision,
                        owned_by_self,
                    } => {
                        self.sync.known_revision = Some(revision);
                        self.sync.owned_by_self = owned_by_self;
                        self.sync.pending_claim = false;
                        let retry = PendingWrite {
                            kind: match owned_by_self && effective_reason != WriteReason::Explicit {
                                true => WriteKind::Position,
                                false => WriteKind::Full,
                            },
                            reason: effective_reason,
                            claim: Claim::Retried,
                        };
                        let next = match queued {
                            Some(queued) => queued.merge(retry),
                            None => retry,
                        };
                        self.dispatch_sync_write(next, cx);
                    }
                    ConflictOutcome::Yield(offer) => {
                        self.sync.owned_by_self = false;
                        self.sync.pending_claim = false;
                        self.sync.progress_task = None;
                        self.sync.debounce_task = None;
                        self.sync.pending_write = None;
                        if let Some(snapshot) = offer {
                            self.offer_synced_checkpoint(*snapshot, cx);
                        }
                    }
                }
            }
        }
    }

    /// Posts the actionable localized "Continue on this device" toast without modifying local
    /// playback or queue state.
    fn offer_synced_checkpoint(&mut self, snapshot: PlaybackSnapshot, cx: &mut Context<Self>) {
        let track_name = snapshot.current.name.clone();
        let artists = snapshot.current.artists.as_ref().to_owned();
        let (epoch, offer_id, previous_toast) = self.sync.stage_offer(snapshot);
        if let Some(id) = previous_toast {
            Toasts::close(id, cx);
        }
        let accept = cx.entity().downgrade();
        let decline = accept.clone();
        let dismiss = accept.clone();
        let mut toast = Toast::new(Outcome::Info, "toast-playback-sync-available")
            .name(track_name)
            .action("toast-playback-sync-continue", move |cx| {
                accept
                    .update(cx, |this, cx| {
                        this.apply_synced_checkpoint(epoch, offer_id, cx);
                    })
                    .ok();
            })
            .cancel("common-not-now", move |cx| {
                decline
                    .update(cx, |this, _| {
                        this.dismiss_synced_checkpoint(epoch, offer_id);
                    })
                    .ok();
            })
            .on_dismiss(move |cx| {
                dismiss
                    .update(cx, |this, _| {
                        this.dismiss_synced_checkpoint(epoch, offer_id);
                    })
                    .ok();
            })
            .lasting();
        if !artists.is_empty() {
            toast = toast.detail(artists);
        }
        self.sync.offer_toast = Some(Toasts::post(toast, cx));
    }

    /// Restores the offered remote checkpoint's exact queue and seek position paused on this
    /// device when the listener clicks "Continue on this device". Rejects obsolete offers.
    fn apply_synced_checkpoint(&mut self, epoch: u64, offer_id: u64, cx: &mut Context<Self>) {
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        let Some((snapshot, toast_id)) = self.sync.take_offer(epoch, offer_id) else {
            return;
        };
        if let Some(id) = toast_id {
            Toasts::close(id, cx);
        }
        let Some(clean) = sanitize_checkpoint(&*sync, *snapshot) else {
            return;
        };
        // continuing there is the listener's choice, so what a preview put aside is let go
        self.preview = None;
        self.halt();
        self.fetch = None;
        self.sought = None;
        self.vetting = None;
        self.unvetted = false;
        self.leave_station();
        self.preloaded = None;
        self.seek_in_flight = None;
        self.seek_next = None;
        self.seek_target = None;
        self.failures = 0;
        self.throttles = 0;

        let at = clean.position;
        let revision = clean.revision;
        let (revived, generation) = self.queue.update(cx, |queue, cx| {
            let revived = queue.restore_synced(
                clean.past.clone(),
                clean.current.clone(),
                clean.upcoming.clone(),
                cx,
            );
            (revived, queue.generation())
        });
        let Some(track) = revived else {
            return;
        };
        let carried = Carried::of(&clean, generation, self.sync_account(cx));
        // Restoring a checkpoint holds it paused at the remote seek position without auto-play
        // or writing back to the server until the listener intentionally plays here.
        self.sync.active_listening = false;
        self.sync.owned_by_self = false;
        self.sync.pending_claim = false;
        self.sync.known_revision = Some(revision);
        self.sync.carried = carried;
        self.sync.last_synced_queue = None;
        self.sync.last_sent_position = None;
        self.sync.pending_write = None;
        self.sync.write_task = None;
        self.sync.progress_task = None;
        self.sync.debounce_task = None;

        self.take_up_occurrence(&track, cx);
        self.track = Some(track);
        self.intent = Intent::Pause;
        self.pressed = None;
        self.state = PlaybackState::Paused;
        self.position = at;
        self.clock.reset(at, false);
        self.stored = at;
        self.resume_at = Some(at);
        self.resume_ready = false;
        self.remember(true, cx);
        self.prepare_resume(cx);
        cx.notify();
    }

    fn dismiss_synced_checkpoint(&mut self, epoch: u64, offer_id: u64) {
        self.sync.dismiss_offer(epoch, offer_id);
    }

    /// Queues or immediately dispatches a single-flight playback sync write.
    fn request_sync_write(&mut self, kind: WriteKind, reason: WriteReason, cx: &mut Context<Self>) {
        self.request_sync_write_with(PendingWrite::new(kind, reason), cx);
    }

    /// Queues or immediately dispatches a single-flight playback sync write with explicit retry state.
    fn request_sync_write_with(&mut self, requested: PendingWrite, cx: &mut Context<Self>) {
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        if self.sync.write_task.is_some() || self.sync.fetch_task.is_some() {
            self.sync.pending_write = Some(match self.sync.pending_write {
                Some(existing) => existing.merge(requested),
                None => requested,
            });
            return;
        }
        if self.sync.known_revision.is_none() {
            if requested.reason != WriteReason::Explicit {
                return;
            }
            self.sync.pending_write = Some(match self.sync.pending_write {
                Some(existing) => existing.merge(requested),
                None => requested,
            });
            self.start_sync_fetch(sync, FetchPurpose::Bootstrap, cx);
            return;
        }
        self.dispatch_sync_write(requested, cx);
    }

    /// Sends one `PUT /playback` or `PATCH /playback` built from live playback and queue state.
    fn dispatch_sync_write(&mut self, request: PendingWrite, cx: &mut Context<Self>) {
        // a preview is no listen, and the listener's own track reports again once it is back
        if !super::preview::told(self.preview.as_ref()) || self.steered(cx).is_some() {
            return;
        }
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        let Some(base_revision) = self.sync.known_revision else {
            return;
        };
        let Some(current) = self.track.clone() else {
            return;
        };
        if !can_dispatch_sync_write(
            &self.state,
            self.sync.active_listening,
            self.sync.owned_by_self,
            request,
            current.id.as_ref(),
            self.heard.as_ref(),
        ) {
            return;
        }
        if !is_eligible_track(&*sync, &current) {
            self.on_sync_ineligible();
            return;
        }
        let device_id = self.sync_device_id(cx);
        let position = self.live_position();
        let fingerprint = self.sync_queue_fingerprint(&*sync, cx);
        let use_patch = request.kind == WriteKind::Position
            && self.sync.owned_by_self
            && self.sync.last_synced_queue == fingerprint;

        let epoch = self.sync.epoch;
        let io = Io::global(cx);
        let (sent, handle) = match use_patch {
            true => {
                let update = PlaybackPosition {
                    device_id,
                    base_revision,
                    position,
                };
                let handle = io.spawn(async move { sync.patch_playback(&update).await });
                (SentWrite::Position { position }, handle)
            }
            false => {
                let (past, upcoming) = {
                    let queue = self.queue.read(cx);
                    let past: Vec<Track> = queue.past().cloned().collect();
                    let upcoming: Vec<Track> = queue.chosen_upcoming().cloned().collect();
                    (past, upcoming)
                };
                let Some(mut write) = build_playback_write(
                    &*sync,
                    &device_id,
                    base_revision,
                    &current,
                    &past,
                    &upcoming,
                    position,
                ) else {
                    self.on_sync_ineligible();
                    return;
                };
                let Some(fingerprint) = QueueFingerprint::of_write(&write) else {
                    return;
                };
                let generation = self.queue.read(cx).generation();
                let account = self.sync_account(cx);
                if let Some(carried) = &self.sync.carried {
                    let whole =
                        eligible_ids(&*sync, past.iter().chain([&current]).chain(&upcoming));
                    match carried.place(&write, &whole, generation, account.as_ref()) {
                        Some(unread) => write.unread = unread,
                        None => self.sync.carried = None,
                    }
                }
                let handle = io.spawn(async move { sync.put_playback(&write).await });
                (
                    SentWrite::Full {
                        fingerprint,
                        position,
                    },
                    handle,
                )
            }
        };
        let abort = AbortOnDrop(handle.abort_handle());
        self.sync.write_task = Some(cx.spawn(async move |this, cx| {
            let _abort = abort;
            let result = join(handle).await;
            this.update(cx, |this, cx| {
                this.on_sync_write_done(epoch, request, sent, result, cx)
            })
            .ok();
        }));
    }

    fn on_sync_write_done(
        &mut self,
        epoch: u64,
        request: PendingWrite,
        sent: SentWrite,
        result: Result<u64>,
        cx: &mut Context<Self>,
    ) {
        if self.sync.epoch != epoch {
            return;
        }
        self.sync.write_task = None;
        let Some(sync) = self.sync_feature(cx) else {
            return;
        };
        match result {
            Ok(revision) => {
                Network::reached(cx);
                self.sync.known_revision = Some(revision);
                self.sync.owned_by_self = true;
                self.sync.pending_claim = false;
                let position = match sent {
                    SentWrite::Full {
                        fingerprint,
                        position,
                    } => {
                        self.sync.last_synced_queue = Some(fingerprint);
                        position
                    }
                    SentWrite::Position { position } => position,
                };
                self.sync.last_sent_position = Some(position);
                if let Some(next) = self.sync.pending_write.take() {
                    self.dispatch_sync_write(next, cx);
                }
            }
            Err(error) if StalePlayback::of(&error) => {
                log::info!("playback sync: server playback state moved ahead, refreshing");
                self.sync.owned_by_self = false;
                self.sync.pending_claim = false;
                self.start_sync_fetch(
                    sync,
                    FetchPurpose::Conflict {
                        reason: request.reason,
                        retried: request.claim != Claim::Fresh,
                    },
                    cx,
                );
            }
            Err(error) => {
                let queued = self.sync.pending_write.take();
                if let Some(fresh) = queued.filter(|write| write.fresh_claim()) {
                    // The newer action has not been attempted yet. Reconcile the older
                    // response before dispatching it with its own takeover budget.
                    self.sync.known_revision = None;
                    self.sync.pending_claim = false;
                    self.request_sync_write_with(fresh, cx);
                } else if !self.sync.owned_by_self
                    && request.retryable()
                    && self.state == PlaybackState::Playing
                    && self.sync.active_listening
                {
                    // The server may have committed the write despite the missing reply.
                    // Force a GET before retrying, accepting our own revision and yielding
                    // to a different owner unless the listener makes a new explicit claim.
                    self.sync.known_revision = None;
                    self.sync.pending_claim = true;
                    if self.sync.progress_task.is_none() {
                        self.arm_sync_progress(cx);
                    }
                }
                log::warn!("playback sync: cannot save playback state: {error:#}");
                crate::noted(&error, cx);
            }
        }
    }

    /// Starts or restarts the ~25s periodic progress timer while actively playing.
    fn arm_sync_progress(&mut self, cx: &mut Context<Self>) {
        let epoch = self.sync.epoch;
        self.sync.progress_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_INTERVAL).await;
                let keep_going = this
                    .update(cx, |this, cx| this.on_sync_progress_tick(epoch, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn on_sync_progress_tick(&mut self, epoch: u64, cx: &mut Context<Self>) -> bool {
        let keep = self.check_sync_progress(epoch, cx);
        if !keep && self.sync.epoch == epoch {
            self.sync.progress_task = None;
        }
        keep
    }

    fn check_sync_progress(&mut self, epoch: u64, cx: &mut Context<Self>) -> bool {
        if self.sync.epoch != epoch
            || self.state != PlaybackState::Playing
            || !self.sync.active_listening
            || self.steered(cx).is_some()
        {
            return false;
        }
        // nothing is told of a preview, and the ticks wait for the listener's own track
        if !super::preview::told(self.preview.as_ref()) {
            return true;
        }
        let Some(sync) = self.sync_feature(cx) else {
            return false;
        };
        let Some(track) = self.track.as_ref() else {
            return false;
        };
        if !is_eligible_track(&*sync, track) {
            self.on_sync_ineligible();
            return false;
        }
        if self.heard.as_ref() != track.id.as_ref() {
            return false;
        }
        match decide_progress_tick(
            self.sync.owned_by_self,
            self.sync.write_task.is_some() || self.sync.fetch_task.is_some(),
            self.sync.pending_claim,
        ) {
            ProgressAction::Stop => return false,
            ProgressAction::Wait => return true,
            ProgressAction::RetryClaim => {
                self.sync.pending_claim = false;
                self.request_sync_write_with(
                    PendingWrite {
                        kind: WriteKind::Full,
                        reason: WriteReason::Explicit,
                        claim: Claim::Retried,
                    },
                    cx,
                );
                return true;
            }
            ProgressAction::Report => {}
        }
        let fingerprint = self.sync_queue_fingerprint(&*sync, cx);
        if self.sync.last_synced_queue != fingerprint {
            self.request_sync_write(WriteKind::Full, WriteReason::Periodic, cx);
        } else {
            let pos = self.live_position();
            let moved = self
                .sync
                .last_sent_position
                .is_none_or(|sent| pos.abs_diff(sent) >= MIN_POSITION_DELTA);
            if moved {
                self.request_sync_write(WriteKind::Position, WriteReason::Periodic, cx);
            }
        }
        true
    }
}

/// Whether `track` is an eligible catalog song that may travel through [`PlaybackSync`].
/// Local files, radio stations, outside songs and live streams are always excluded.
fn is_eligible_track(sync: &dyn PlaybackSync, track: &Track) -> bool {
    track.provider_id().is_some()
        && ListenMode::of(Some(track)).holds_place()
        && sync.syncs_track(track)
}

/// Provider ids of the songs among `tracks` that may travel through [`PlaybackSync`], in order.
fn eligible_ids<'a>(
    sync: &dyn PlaybackSync,
    tracks: impl IntoIterator<Item = &'a Track>,
) -> Vec<String> {
    tracks
        .into_iter()
        .filter(|track| is_eligible_track(sync, track))
        .filter_map(|track| track.provider_id().map(str::to_owned))
        .collect()
}

/// Strips local-only metadata from `track` before handing it to [`PlaybackSync`], keeping only
/// catalog identity, display text, provider artist credits, duration and public artwork URL.
fn sanitize_track(track: &Track) -> Option<Track> {
    let id = track.provider_id()?;
    let artist_refs: Arc<[ArtistRef]> = track
        .artist_refs
        .iter()
        .map(|credit| ArtistRef {
            name: credit.name.clone(),
            id: credit
                .id
                .as_ref()
                .filter(|id| !id.is_local() && !id.is_empty())
                .cloned(),
            channel: credit.channel,
        })
        .collect();
    let cover = track
        .cover
        .as_ref()
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .cloned();
    Some(Track {
        id: Some(TrackId::Provider(id.to_owned())),
        name: track.name.clone(),
        playable: true,
        artists: track.artists.clone(),
        artist_refs,
        album: track.album.clone(),
        cover,
        duration: track.duration,
        ..Track::default()
    })
}

/// Builds a bounded, sanitized [`PlaybackWrite`] containing only eligible catalog tracks, or
/// `None` when `current` is ineligible.
fn build_playback_write(
    sync: &dyn PlaybackSync,
    device_id: &str,
    base_revision: u64,
    current: &Track,
    past: &[Track],
    upcoming: &[Track],
    position: Duration,
) -> Option<PlaybackWrite> {
    if !is_eligible_track(sync, current) {
        return None;
    }
    let current = sanitize_track(current)?;
    let mut synced_past: Vec<Track> = past
        .iter()
        .filter(|track| is_eligible_track(sync, track))
        .filter_map(sanitize_track)
        .collect();
    if synced_past.len() > PLAYBACK_PAST_LIMIT {
        synced_past.drain(..synced_past.len() - PLAYBACK_PAST_LIMIT);
    }
    let synced_upcoming: Vec<Track> = upcoming
        .iter()
        .filter(|track| is_eligible_track(sync, track))
        .take(PLAYBACK_UPCOMING_LIMIT)
        .filter_map(sanitize_track)
        .collect();
    let clamped_position = match current.duration.is_zero() {
        true => position,
        false => position.min(current.duration),
    };
    Some(PlaybackWrite {
        device_id: device_id.to_owned(),
        base_revision,
        current,
        past: synced_past,
        upcoming: synced_upcoming,
        position: clamped_position,
        unread: Vec::new(),
    })
}

/// Provider ids of `past`, `current` and `upcoming` in play order, or `None` when one has none.
fn queue_ids(past: &[Track], current: &Track, upcoming: &[Track]) -> Option<Vec<String>> {
    past.iter()
        .chain([current])
        .chain(upcoming)
        .map(|track| track.provider_id().map(str::to_owned))
        .collect()
}

/// Validates and bounds a remote [`PlaybackSnapshot`] before offering or restoring it.
fn sanitize_checkpoint(
    sync: &dyn PlaybackSync,
    snapshot: PlaybackSnapshot,
) -> Option<PlaybackSnapshot> {
    if !is_eligible_track(sync, &snapshot.current) {
        return None;
    }
    let current = sanitize_track(&snapshot.current)?;
    let mut past: Vec<Track> = snapshot
        .past
        .iter()
        .filter(|track| is_eligible_track(sync, track))
        .filter_map(sanitize_track)
        .collect();
    if past.len() > PLAYBACK_PAST_LIMIT {
        past.drain(..past.len() - PLAYBACK_PAST_LIMIT);
    }
    let upcoming: Vec<Track> = snapshot
        .upcoming
        .iter()
        .filter(|track| is_eligible_track(sync, track))
        .take(PLAYBACK_UPCOMING_LIMIT)
        .filter_map(sanitize_track)
        .collect();
    let position = match current.duration.is_zero() {
        true => snapshot.position,
        false => snapshot.position.min(current.duration),
    };
    // The unread rows' gaps count the songs as read, so they hold only while none was dropped.
    let unread =
        match past.len() == snapshot.past.len() && upcoming.len() == snapshot.upcoming.len() {
            true => snapshot.unread,
            false => Vec::new(),
        };
    Some(PlaybackSnapshot {
        device_id: snapshot.device_id,
        revision: snapshot.revision,
        updated_at_ms: snapshot.updated_at_ms,
        current,
        past,
        upcoming,
        position,
        unread,
    })
}

/// Whether `snapshot` is a recent, unseen checkpoint from another device.
fn is_offerable_checkpoint(
    snapshot: &PlaybackSnapshot,
    device_id: &str,
    now_ms: i64,
    seen: Option<&CheckpointKey>,
) -> bool {
    if snapshot.device_id == device_id || snapshot.revision == 0 || snapshot.updated_at_ms <= 0 {
        return false;
    }
    let age_ms = now_ms.saturating_sub(snapshot.updated_at_ms);
    if age_ms > CHECKPOINT_MAX_AGE_MS {
        return false;
    }
    seen.is_none_or(|known| {
        known.device_id != snapshot.device_id || known.revision != snapshot.revision
    })
}

/// Whether a bootstrap read should offer `snapshot` via toast. Suppresses offers once the
/// listener has already started active listening on this device.
fn should_offer_checkpoint(
    snapshot: &PlaybackSnapshot,
    device_id: &str,
    now_ms: i64,
    seen: Option<&CheckpointKey>,
    active_listening: bool,
) -> bool {
    !active_listening && is_offerable_checkpoint(snapshot, device_id, now_ms, seen)
}

/// Decides whether a `409 StalePlayback` conflict refresh retries once or yields to another
/// device. Periodic and pause writes never overwrite another device's checkpoint.
fn decide_conflict_refresh(
    remote: Option<PlaybackSnapshot>,
    device_id: &str,
    now_ms: i64,
    reason: WriteReason,
    retried: bool,
    actively_playing: bool,
    seen: Option<&CheckpointKey>,
) -> ConflictOutcome {
    let Some(snapshot) = remote else {
        return match reason == WriteReason::Explicit && !retried && actively_playing {
            true => ConflictOutcome::Retry {
                revision: 0,
                owned_by_self: false,
            },
            false => ConflictOutcome::Yield(None),
        };
    };
    if snapshot.device_id == device_id {
        return match !retried {
            true => ConflictOutcome::Retry {
                revision: snapshot.revision,
                owned_by_self: true,
            },
            false => ConflictOutcome::Yield(None),
        };
    }
    if reason == WriteReason::Explicit && !retried && actively_playing {
        return ConflictOutcome::Retry {
            revision: snapshot.revision,
            owned_by_self: false,
        };
    }
    ConflictOutcome::Yield(
        is_offerable_checkpoint(&snapshot, device_id, now_ms, seen).then(|| Box::new(snapshot)),
    )
}

/// Whether the live player state may dispatch `request` for `current_track_id`.
///
/// Prevents delayed queued writes from publishing a newly selected track before the engine
/// confirms it is playing (`Loading`, `Idle`, `Failed`, or `heard != current`), and prevents
/// unowned writes except explicit writes while actively playing.
fn can_dispatch_sync_write(
    state: &PlaybackState,
    active_listening: bool,
    owned_by_self: bool,
    request: PendingWrite,
    current_track_id: Option<&TrackId>,
    heard_track_id: Option<&TrackId>,
) -> bool {
    if !active_listening {
        return false;
    }
    let Some(current_id) = current_track_id else {
        return false;
    };
    if heard_track_id != Some(current_id) {
        return false;
    }
    match state {
        PlaybackState::Playing => owned_by_self || request.reason == WriteReason::Explicit,
        PlaybackState::Paused => owned_by_self,
        PlaybackState::Idle | PlaybackState::Loading | PlaybackState::Failed(_) => false,
    }
}

/// Resolves the effective conflict intent when a newer write was queued while an older write or
/// its conflict `GET` was in flight. An unretried explicit start is never swallowed by an older
/// periodic or pause conflict.
fn conflict_intent(
    reason: WriteReason,
    retried: bool,
    pending: Option<PendingWrite>,
) -> (WriteReason, bool) {
    match pending {
        Some(queued) if queued.fresh_claim() => (WriteReason::Explicit, false),
        _ => (reason, retried),
    }
}

/// Decides how a bootstrap `GET /playback` reconciles remote state with local playback.
///
/// Resumes active sync after a reconnect or toggle-on when buffered playback is still running
/// and no other device owns the server checkpoint, without ever overwriting another device
/// unless a fresh unretried explicit start is queued.
fn decide_bootstrap_refresh(
    remote: Option<PlaybackSnapshot>,
    device_id: &str,
    now_ms: i64,
    pending: Option<PendingWrite>,
    active_listening: bool,
    continuing_playback: bool,
    seen: Option<&CheckpointKey>,
) -> BootstrapOutcome {
    let Some(snapshot) = remote else {
        if let Some(write) = pending {
            return BootstrapOutcome::Write {
                revision: 0,
                owned_by_self: false,
                write,
                resume_active: continuing_playback,
            };
        }
        if continuing_playback {
            return BootstrapOutcome::Write {
                revision: 0,
                owned_by_self: false,
                write: PendingWrite {
                    kind: WriteKind::Full,
                    reason: WriteReason::Explicit,
                    claim: Claim::Resume,
                },
                resume_active: true,
            };
        }
        return BootstrapOutcome::Idle {
            revision: 0,
            owned_by_self: false,
            offer: None,
        };
    };

    let same_device = snapshot.device_id == device_id;
    let revision = snapshot.revision;
    if same_device {
        if let Some(write) = pending {
            return BootstrapOutcome::Write {
                revision,
                owned_by_self: true,
                write,
                resume_active: continuing_playback,
            };
        }
        if continuing_playback {
            return BootstrapOutcome::Write {
                revision,
                owned_by_self: true,
                write: PendingWrite::new(WriteKind::Full, WriteReason::Periodic),
                resume_active: true,
            };
        }
        return BootstrapOutcome::Idle {
            revision,
            owned_by_self: true,
            offer: None,
        };
    }

    if let Some(write) = pending
        && write.fresh_claim()
        && continuing_playback
        && active_listening
    {
        return BootstrapOutcome::Write {
            revision,
            owned_by_self: false,
            write,
            resume_active: true,
        };
    }

    let offer = should_offer_checkpoint(&snapshot, device_id, now_ms, seen, active_listening)
        .then(|| Box::new(snapshot));
    BootstrapOutcome::Idle {
        revision,
        owned_by_self: false,
        offer,
    }
}

/// Decides whether a periodic progress tick reports, waits, retries a transiently failed initial
/// claim, or stops.
fn decide_progress_tick(
    owned_by_self: bool,
    in_flight: bool,
    pending_claim: bool,
) -> ProgressAction {
    if owned_by_self {
        return ProgressAction::Report;
    }
    if in_flight {
        return ProgressAction::Wait;
    }
    match pending_claim {
        true => ProgressAction::RetryClaim,
        false => ProgressAction::Stop,
    }
}

fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Result;
    use async_trait::async_trait;
    use music::features::PlaybackSync;
    use music::sync::{
        PLAYBACK_PAST_LIMIT, PLAYBACK_UPCOMING_LIMIT, PlaybackPosition, PlaybackSnapshot,
        PlaybackWrite, Unread,
    };
    use music::{ArtistRef, Contributor, ItemId, Track, TrackId};

    use super::super::PlaybackState;
    use super::{
        BootstrapOutcome, CHECKPOINT_MAX_AGE_MS, Carried, CheckpointKey, Claim, ConflictOutcome,
        PendingWrite, ProgressAction, SyncState, WriteKind, WriteReason, build_playback_write,
        can_dispatch_sync_write, conflict_intent, decide_bootstrap_refresh,
        decide_conflict_refresh, decide_progress_tick, is_eligible_track, sanitize_checkpoint,
        sanitize_track, should_offer_checkpoint,
    };

    const THIS_DEVICE: &str = "11111111-1111-4111-8111-111111111111";
    const OTHER_DEVICE: &str = "22222222-2222-4222-8222-222222222222";
    const NOW_MS: i64 = 1_800_000_000_000;

    /// Accepts only 11-character provider video ids with a non-empty title, mirroring Musicat's
    /// YouTube Music eligibility rule.
    struct YoutubeOnlySync;

    #[async_trait]
    impl PlaybackSync for YoutubeOnlySync {
        fn syncs_track(&self, track: &Track) -> bool {
            track
                .provider_id()
                .is_some_and(|id| id.len() == 11 && id.is_ascii())
                && !track.name.trim().is_empty()
        }

        async fn playback(&self) -> Result<Option<PlaybackSnapshot>> {
            Ok(None)
        }

        async fn put_playback(&self, _update: &PlaybackWrite) -> Result<u64> {
            Ok(1)
        }

        async fn patch_playback(&self, _update: &PlaybackPosition) -> Result<u64> {
            Ok(1)
        }
    }

    fn yt_track(id: &str, name: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: name.to_owned(),
            playable: true,
            artists: "Artist".into(),
            artist_refs: vec![ArtistRef {
                name: "Artist".to_owned(),
                id: Some(ItemId::provider("UC1234567890")),
                channel: false,
            }]
            .into(),
            album: "Album".into(),
            cover: Some("https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg".into()),
            duration: Duration::from_secs(200),
            ..Track::default()
        }
    }

    fn snapshot_from(device_id: &str, revision: u64, updated_at_ms: i64) -> PlaybackSnapshot {
        PlaybackSnapshot {
            device_id: device_id.to_owned(),
            revision,
            updated_at_ms,
            current: yt_track("aaaaaaaaaaa", "Current"),
            past: vec![yt_track("bbbbbbbbbbb", "Past")],
            upcoming: vec![yt_track("ccccccccccc", "Upcoming")],
            position: Duration::from_secs(45),
            unread: Vec::new(),
        }
    }

    /// Rows the continued checkpoint skipped travel with every write that still plays through
    /// its queue, shifted past the oldest songs a full past leaves out, and are let go for good
    /// once the listener edits or replaces the queue.
    #[test]
    fn carried_rows_follow_the_continued_queue_until_it_is_edited() {
        let row = |gap: usize| Unread {
            gap,
            row: serde_json::json!({"source": "soundcloud", "provider_id": "1", "title": "x"}),
        };
        let write = |past: &[String], current: &str, upcoming: &[&str]| {
            let track = |id: &str| yt_track(id, id);
            build_playback_write(
                &YoutubeOnlySync,
                THIS_DEVICE,
                3,
                &track(current),
                &past.iter().map(|id| track(id)).collect::<Vec<_>>(),
                &upcoming.iter().map(|id| track(id)).collect::<Vec<_>>(),
                Duration::ZERO,
            )
            .unwrap()
        };
        // what the listener's queue sends, beside every song of it that travels
        let place = |carried: &Carried,
                     past: &[String],
                     current: &str,
                     upcoming: &[&str],
                     generation,
                     account: Option<&(String, String)>| {
            let whole: Vec<String> = past
                .iter()
                .map(String::as_str)
                .chain([current])
                .chain(upcoming.iter().copied())
                .map(str::to_owned)
                .collect();
            carried.place(&write(past, current, upcoming), &whole, generation, account)
        };
        let account = || ("musicat".to_owned(), "listener".to_owned());
        let gaps = |unread: Option<Vec<Unread>>| {
            unread.map(|rows| rows.iter().map(|row| row.gap).collect::<Vec<_>>())
        };
        let (b, a, c) = ("bbbbbbbbbbb", "aaaaaaaaaaa", "ccccccccccc");
        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();

        // read as: x, b (past), x, a (current), x, c (upcoming)
        let snapshot = PlaybackSnapshot {
            unread: vec![row(0), row(1), row(2)],
            ..snapshot_from(OTHER_DEVICE, 3, 1)
        };
        let carried = Carried::of(&snapshot, 5, Some(account())).unwrap();
        assert_eq!(
            gaps(place(&carried, &ids(&[b, a]), c, &[], 5, Some(&account()))),
            Some(vec![0, 1, 2])
        );
        // a new queue that happens to be a suffix, an edit, or another queue generation
        assert_eq!(
            gaps(place(&carried, &ids(&[a]), c, &[], 5, Some(&account()))),
            None
        );
        assert_eq!(
            gaps(place(&carried, &ids(&[b]), c, &[a], 5, Some(&account()))),
            None
        );
        assert_eq!(
            gaps(place(&carried, &ids(&[b, a]), c, &[], 6, Some(&account()))),
            None
        );
        assert_eq!(
            Carried::of(&snapshot_from(OTHER_DEVICE, 3, 1), 5, Some(account())),
            None
        );
        // read back after a lost reply or a reconnect: kept for this device, not for another
        let read = |device: &str, revision| Some(snapshot_from(device, revision, 1));
        assert!(carried.holds(
            read(OTHER_DEVICE, 3).as_ref(),
            THIS_DEVICE,
            Some(&account())
        ));
        assert!(carried.holds(read(THIS_DEVICE, 4).as_ref(), THIS_DEVICE, Some(&account())));
        assert!(!carried.holds(
            read(OTHER_DEVICE, 4).as_ref(),
            THIS_DEVICE,
            Some(&account())
        ));
        assert!(!carried.holds(None, THIS_DEVICE, Some(&account())));
        // never across accounts, nor once signed out
        let other = ("musicat".to_owned(), "someone-else".to_owned());
        assert!(!carried.holds(read(THIS_DEVICE, 4).as_ref(), THIS_DEVICE, Some(&other)));
        assert!(!carried.holds(read(OTHER_DEVICE, 3).as_ref(), THIS_DEVICE, None));
        assert_eq!(
            gaps(place(&carried, &ids(&[b, a]), c, &[], 5, Some(&other))),
            None
        );

        // Repeat all rebuilds the queue: the rows last only through an exact, unshuffled rewind.
        let continued = ids(&[b, a, c]);
        let rewound = carried.clone().rewound(5, 9, false, &continued).unwrap();
        assert_eq!(rewound.generation, 9);
        assert_eq!(
            gaps(place(&rewound, &[], b, &[a, c], 9, Some(&account()))),
            Some(vec![0, 1, 2])
        );
        assert_eq!(carried.clone().rewound(6, 9, false, &continued), None);
        assert_eq!(carried.clone().rewound(5, 9, true, &continued), None);
        assert_eq!(carried.clone().rewound(5, 9, false, &ids(&[b, c, a])), None);
        assert_eq!(carried.rewound(5, 9, false, &ids(&[b, a])), None);

        // A full past drops its oldest song as playback moves on, and the rows shift with it.
        let full: Vec<String> = (0..PLAYBACK_PAST_LIMIT)
            .map(|i| format!("past{i:07}"))
            .collect();
        let snapshot = PlaybackSnapshot {
            past: full.iter().map(|id| yt_track(id, id)).collect(),
            upcoming: vec![yt_track(c, c)],
            unread: vec![row(0), row(1), row(PLAYBACK_PAST_LIMIT + 1)],
            ..snapshot_from(OTHER_DEVICE, 3, 1)
        };
        let carried = Carried::of(&snapshot, 5, Some(account())).unwrap();
        let mut moved = full;
        moved.push(a.to_owned());
        assert_eq!(
            gaps(place(&carried, &moved, c, &[], 5, Some(&account()))),
            Some(vec![0, PLAYBACK_PAST_LIMIT])
        );

        // Previous with a full upcoming list leaves out its last song, and the row after it.
        let full: Vec<String> = (0..PLAYBACK_UPCOMING_LIMIT)
            .map(|i| format!("up{i:09}"))
            .collect();
        let snapshot = PlaybackSnapshot {
            past: vec![yt_track(b, b)],
            current: yt_track(a, a),
            upcoming: full.iter().map(|id| yt_track(id, id)).collect(),
            unread: vec![
                row(0),
                row(PLAYBACK_UPCOMING_LIMIT + 1),
                row(PLAYBACK_UPCOMING_LIMIT + 2),
            ],
            ..snapshot_from(OTHER_DEVICE, 3, 1)
        };
        let carried = Carried::of(&snapshot, 5, Some(account())).unwrap();
        let upcoming: Vec<&str> = [a]
            .into_iter()
            .chain(full.iter().map(String::as_str))
            .collect();
        assert_eq!(
            gaps(place(&carried, &[], b, &upcoming, 5, Some(&account()))),
            Some(vec![0, PLAYBACK_UPCOMING_LIMIT + 1])
        );
        // a song queued past the end the write leaves out is still an edit
        let mut edited = upcoming;
        edited.push("zzzzzzzzzzz");
        assert_eq!(
            gaps(place(&carried, &[], b, &edited, 5, Some(&account()))),
            None
        );
    }

    /// Only provider-eligible YouTube catalog tracks pass eligibility; local files, stations,
    /// outside songs and non-matching ids are excluded, and local metadata is stripped.
    #[test]
    fn eligibility_and_sanitization_strip_local_tracks_and_metadata() {
        let sync = YoutubeOnlySync;
        let mut dirty = yt_track("aaaaaaaaaaa", "Clean Song");
        dirty.cover = Some("file:///home/user/cover.jpg".into());
        dirty.added_at = Some(1234567);
        dirty.album_id = Some(ItemId::local("local:album:1"));
        dirty.genres = vec!["Local Tag".to_owned()];
        dirty.artist_refs = vec![
            ArtistRef {
                name: "Catalog Artist".to_owned(),
                id: Some(ItemId::provider("UC1234567890")),
                channel: false,
            },
            ArtistRef {
                name: "Local Artist".to_owned(),
                id: Some(ItemId::local("local:artist:1")),
                channel: false,
            },
        ]
        .into();
        dirty.meta.edit(|meta| {
            meta.added_by = Some(Arc::new(Contributor::unnamed("friend")));
            meta.playcount = Some(99);
            meta.tags = vec!["private".to_owned()];
        });

        assert!(is_eligible_track(&sync, &dirty));
        let clean = sanitize_track(&dirty).unwrap();
        assert_eq!(clean.cover, None);
        assert_eq!(clean.added_at, None);
        assert_eq!(clean.album_id, None);
        assert!(clean.genres.is_empty());
        assert!(clean.meta.is_empty());
        assert_eq!(
            clean.artist_refs[0].id,
            Some(ItemId::provider("UC1234567890"))
        );
        assert_eq!(clean.artist_refs[1].id, None);

        for bad_id in [
            None,
            Some(TrackId::Local("C:/music/song.flac".into())),
            Some(TrackId::Station("https://radio.example/stream".to_owned())),
            Some(TrackId::outside("youtube", "aaaaaaaaaaa")),
            Some(TrackId::outside("spotify", "4uLU6hMCjMI")),
            Some(TrackId::Provider("spotify_track_id_22ch".to_owned())),
        ] {
            let track = Track {
                id: bad_id,
                ..yt_track("aaaaaaaaaaa", "Blocked")
            };
            assert!(!is_eligible_track(&sync, &track));
        }
    }

    /// Building a playback write omits ineligible tracks, keeps the newest `PLAYBACK_PAST_LIMIT`
    /// past tracks in oldest-first order, caps upcoming at `PLAYBACK_UPCOMING_LIMIT`, clamps
    /// position, and refuses an ineligible current track.
    #[test]
    fn build_write_filters_ineligible_tracks_and_enforces_window_limits() {
        let sync = YoutubeOnlySync;
        let current = yt_track("cur00000000", "Current");
        let mut past = Vec::new();
        for i in 0..(PLAYBACK_PAST_LIMIT + 5) {
            past.push(yt_track(&format!("past{i:07}"), &format!("Past {i}")));
        }
        past.push(Track {
            id: Some(TrackId::Local("file.flac".into())),
            ..yt_track("aaaaaaaaaaa", "Local")
        });

        let mut upcoming = vec![
            Track {
                id: Some(TrackId::Station("https://radio.example/live".to_owned())),
                ..yt_track("aaaaaaaaaaa", "Station")
            },
            Track {
                id: Some(TrackId::outside("youtube", "out00000000")),
                ..yt_track("aaaaaaaaaaa", "Outside")
            },
        ];
        for i in 0..(PLAYBACK_UPCOMING_LIMIT + 10) {
            upcoming.push(yt_track(&format!("next{i:07}"), &format!("Next {i}")));
        }

        let write = build_playback_write(
            &sync,
            THIS_DEVICE,
            4,
            &current,
            &past,
            &upcoming,
            Duration::from_secs(999),
        )
        .unwrap();
        assert_eq!(write.base_revision, 4);
        assert_eq!(write.position, Duration::from_secs(200));
        assert_eq!(write.past.len(), PLAYBACK_PAST_LIMIT);
        assert_eq!(
            write.past.first().unwrap().provider_id(),
            Some("past0000005")
        );
        assert_eq!(
            write.past.last().unwrap().provider_id(),
            Some("past0000024")
        );
        assert_eq!(write.upcoming.len(), PLAYBACK_UPCOMING_LIMIT);
        assert_eq!(
            write.upcoming.first().unwrap().provider_id(),
            Some("next0000000")
        );
        assert_eq!(
            write.upcoming.last().unwrap().provider_id(),
            Some("next0000199")
        );

        let local_current = Track {
            id: Some(TrackId::Local("song.mp3".into())),
            ..current
        };
        assert!(
            build_playback_write(
                &sync,
                THIS_DEVICE,
                4,
                &local_current,
                &past,
                &upcoming,
                Duration::ZERO,
            )
            .is_none()
        );
    }

    /// Checkpoint offers trigger only for recent checkpoints from another device that have not
    /// already been offered/dismissed and while the listener is not already actively playing.
    #[test]
    fn checkpoint_offer_filters_self_stale_seen_and_active_listening() {
        let recent = snapshot_from(OTHER_DEVICE, 5, NOW_MS - 60_000);
        assert!(should_offer_checkpoint(
            &recent,
            THIS_DEVICE,
            NOW_MS,
            None,
            false
        ));

        // Same device is never offered.
        let own = snapshot_from(THIS_DEVICE, 5, NOW_MS - 60_000);
        assert!(!should_offer_checkpoint(
            &own,
            THIS_DEVICE,
            NOW_MS,
            None,
            false
        ));

        // Expired or invalid timestamp is never offered.
        let stale = snapshot_from(OTHER_DEVICE, 5, NOW_MS - CHECKPOINT_MAX_AGE_MS - 1);
        assert!(!should_offer_checkpoint(
            &stale,
            THIS_DEVICE,
            NOW_MS,
            None,
            false
        ));
        let zero_ts = snapshot_from(OTHER_DEVICE, 5, 0);
        assert!(!should_offer_checkpoint(
            &zero_ts,
            THIS_DEVICE,
            NOW_MS,
            None,
            false
        ));

        // Already seen revision from that device is suppressed, while a newer revision is offered.
        let seen = CheckpointKey::of(&recent);
        assert!(!should_offer_checkpoint(
            &recent,
            THIS_DEVICE,
            NOW_MS,
            Some(&seen),
            false
        ));
        let newer = snapshot_from(OTHER_DEVICE, 6, NOW_MS - 10_000);
        assert!(should_offer_checkpoint(
            &newer,
            THIS_DEVICE,
            NOW_MS,
            Some(&seen),
            false
        ));

        // Active listening on this device suppresses bootstrap offers.
        assert!(!should_offer_checkpoint(
            &recent,
            THIS_DEVICE,
            NOW_MS,
            None,
            true
        ));
    }

    /// Sanitized checkpoints reject ineligible current tracks, drop ineligible queue items, and
    /// clamp out-of-range seek positions to track duration.
    #[test]
    fn sanitize_checkpoint_filters_and_clamps_position() {
        let sync = YoutubeOnlySync;
        let mut snap = snapshot_from(OTHER_DEVICE, 3, NOW_MS);
        snap.position = Duration::from_secs(500);
        snap.past.push(Track {
            id: Some(TrackId::Local("secret.wav".into())),
            ..yt_track("aaaaaaaaaaa", "Local")
        });
        snap.upcoming.insert(
            0,
            Track {
                id: Some(TrackId::outside("spotify", "aaaaaaaaaaa")),
                ..yt_track("aaaaaaaaaaa", "Foreign")
            },
        );

        let clean = sanitize_checkpoint(&sync, snap).unwrap();
        assert_eq!(clean.position, Duration::from_secs(200));
        assert_eq!(clean.past.len(), 1);
        assert_eq!(clean.upcoming.len(), 1);
        assert_eq!(clean.upcoming[0].provider_id(), Some("ccccccccccc"));

        let mut bad = snapshot_from(OTHER_DEVICE, 3, NOW_MS);
        bad.current.id = Some(TrackId::Station("https://radio.example/stream".to_owned()));
        assert!(sanitize_checkpoint(&sync, bad).is_none());
    }

    /// Conflict resolution never lets periodic or pause writes overwrite another device, allows
    /// at most one retry for intentional active playback or same-device races, and offers the
    /// other device's recent checkpoint when yielding.
    #[test]
    fn conflict_refresh_protects_other_device_and_bounds_retries() {
        let other = snapshot_from(OTHER_DEVICE, 9, NOW_MS - 5_000);

        // Periodic and pause conflicts yield to the other device and offer their checkpoint.
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                WriteReason::Periodic,
                false,
                true,
                None,
            ),
            ConflictOutcome::Yield(Some(Box::new(other.clone())))
        );
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                WriteReason::Pause,
                false,
                false,
                None,
            ),
            ConflictOutcome::Yield(Some(Box::new(other.clone())))
        );

        // An explicit active play retries once against the refreshed revision, then yields.
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                WriteReason::Explicit,
                false,
                true,
                None,
            ),
            ConflictOutcome::Retry {
                revision: 9,
                owned_by_self: false,
            }
        );
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                WriteReason::Explicit,
                true,
                true,
                None,
            ),
            ConflictOutcome::Yield(Some(Box::new(other)))
        );

        // Same-device conflict may retry once even for a pause report.
        let own = snapshot_from(THIS_DEVICE, 10, NOW_MS - 1_000);
        assert_eq!(
            decide_conflict_refresh(
                Some(own),
                THIS_DEVICE,
                NOW_MS,
                WriteReason::Pause,
                false,
                false,
                None,
            ),
            ConflictOutcome::Retry {
                revision: 10,
                owned_by_self: true,
            }
        );
    }

    /// Only another explicit action renews the retry budget.
    #[test]
    fn pending_writes_coalesce_to_wider_kind_and_stronger_reason() {
        let periodic = PendingWrite::new(WriteKind::Position, WriteReason::Periodic);
        let pause = PendingWrite::new(WriteKind::Position, WriteReason::Pause);
        let explicit_full = PendingWrite::new(WriteKind::Full, WriteReason::Explicit);

        let periodic_retry = PendingWrite {
            claim: Claim::Retried,
            ..periodic
        };
        assert_eq!(periodic.merge(periodic_retry), periodic_retry);
        assert_eq!(periodic_retry.merge(periodic), periodic_retry);
        assert_eq!(periodic.merge(pause), pause);
        assert_eq!(pause.merge(explicit_full), explicit_full);
        assert_eq!(
            explicit_full.merge(periodic),
            PendingWrite::new(WriteKind::Full, WriteReason::Explicit)
        );

        let retried_explicit = PendingWrite {
            kind: WriteKind::Full,
            reason: WriteReason::Explicit,
            claim: Claim::Retried,
        };
        assert_eq!(retried_explicit.merge(periodic), retried_explicit);
        assert!(!retried_explicit.merge(periodic).fresh_claim());
        assert_eq!(periodic.merge(retried_explicit), retried_explicit);
        assert_eq!(retried_explicit.merge(pause), retried_explicit);
        assert_eq!(retried_explicit.merge(explicit_full), explicit_full);
        assert_eq!(explicit_full.merge(retried_explicit), retried_explicit);
    }

    /// A `409` conflict on an older periodic or pause `PATCH` must not swallow a newer queued
    /// explicit start, while a queued pause still yields to another device and retries stay bounded.
    #[test]
    fn conflict_on_older_patch_preserves_queued_explicit_start() {
        let other = snapshot_from(OTHER_DEVICE, 12, NOW_MS - 2_000);
        let queued_explicit = PendingWrite::new(WriteKind::Full, WriteReason::Explicit);
        let queued_pause = PendingWrite::new(WriteKind::Position, WriteReason::Pause);

        let (reason, retried) =
            conflict_intent(WriteReason::Periodic, false, Some(queued_explicit));
        assert_eq!((reason, retried), (WriteReason::Explicit, false));
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                reason,
                retried,
                true,
                None,
            ),
            ConflictOutcome::Retry {
                revision: 12,
                owned_by_self: false,
            }
        );

        // If playback is no longer active when the refresh returns, it yields instead of overwriting.
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                reason,
                retried,
                false,
                None,
            ),
            ConflictOutcome::Yield(Some(Box::new(other.clone())))
        );

        // A queued pause behind a periodic conflict still yields to another device.
        let (reason, retried) = conflict_intent(WriteReason::Periodic, false, Some(queued_pause));
        assert_eq!((reason, retried), (WriteReason::Periodic, false));
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                reason,
                retried,
                true,
                None,
            ),
            ConflictOutcome::Yield(Some(Box::new(other.clone())))
        );

        // Once the promoted retry has been sent (`retried: true`), a second conflict yields.
        let (reason, retried) = conflict_intent(WriteReason::Explicit, true, None);
        assert_eq!(
            decide_conflict_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                reason,
                retried,
                true,
                None,
            ),
            ConflictOutcome::Yield(Some(Box::new(other)))
        );
    }

    /// A transient initial `PUT` failure leaves `pending_claim` set so periodic progress retries
    /// claiming playback instead of stopping permanently without ownership.
    #[test]
    fn progress_tick_retries_pending_claim_and_stops_when_unowned() {
        assert_eq!(
            decide_progress_tick(false, false, true),
            ProgressAction::RetryClaim
        );
        assert_eq!(
            decide_progress_tick(false, false, false),
            ProgressAction::Stop
        );
        assert_eq!(
            decide_progress_tick(false, true, false),
            ProgressAction::Wait
        );
        assert_eq!(
            decide_progress_tick(true, false, false),
            ProgressAction::Report
        );
    }

    #[test]
    fn missing_acknowledgement_recovers_ownership_without_stealing_a_checkpoint() {
        let BootstrapOutcome::Write { write, .. } =
            decide_bootstrap_refresh(None, THIS_DEVICE, NOW_MS, None, false, true, None)
        else {
            panic!("expected a reconnect write")
        };
        assert!(write.retryable());
        assert!(!write.fresh_claim());
        let retry = PendingWrite {
            claim: Claim::Retried,
            ..write
        };
        assert!(!retry.retryable());
        for (device, own) in [(THIS_DEVICE, true), (OTHER_DEVICE, false)] {
            let snapshot = snapshot_from(device, 7, NOW_MS);
            let outcome = decide_bootstrap_refresh(
                Some(snapshot),
                THIS_DEVICE,
                NOW_MS,
                Some(retry),
                true,
                true,
                None,
            );
            if own {
                assert!(matches!(
                    outcome,
                    BootstrapOutcome::Write {
                        revision: 7,
                        owned_by_self: true,
                        ..
                    }
                ));
            } else {
                assert!(matches!(
                    outcome,
                    BootstrapOutcome::Idle {
                        revision: 7,
                        owned_by_self: false,
                        ..
                    }
                ));
            }
        }
    }

    /// Reconnecting while buffered playback continues resumes syncing when this device owns the
    /// remote checkpoint or none exists, without overwriting another device's checkpoint.
    #[test]
    fn bootstrap_reconnect_resumes_buffered_playback_without_stealing_other_device() {
        let own = snapshot_from(THIS_DEVICE, 4, NOW_MS - 30_000);
        assert_eq!(
            decide_bootstrap_refresh(Some(own), THIS_DEVICE, NOW_MS, None, false, true, None),
            BootstrapOutcome::Write {
                revision: 4,
                owned_by_self: true,
                write: PendingWrite::new(WriteKind::Full, WriteReason::Periodic),
                resume_active: true,
            }
        );

        assert_eq!(
            decide_bootstrap_refresh(None, THIS_DEVICE, NOW_MS, None, false, true, None),
            BootstrapOutcome::Write {
                revision: 0,
                owned_by_self: false,
                write: PendingWrite {
                    kind: WriteKind::Full,
                    reason: WriteReason::Explicit,
                    claim: Claim::Resume,
                },
                resume_active: true,
            }
        );

        // Another device took over while offline: do not overwrite it; offer its checkpoint.
        let other = snapshot_from(OTHER_DEVICE, 8, NOW_MS - 10_000);
        assert_eq!(
            decide_bootstrap_refresh(
                Some(other.clone()),
                THIS_DEVICE,
                NOW_MS,
                None,
                false,
                true,
                None,
            ),
            BootstrapOutcome::Idle {
                revision: 8,
                owned_by_self: false,
                offer: Some(Box::new(other.clone())),
            }
        );

        // A delayed retried claim from before reconnect does not steal another device either.
        let delayed_claim = PendingWrite {
            kind: WriteKind::Full,
            reason: WriteReason::Explicit,
            claim: Claim::Retried,
        };
        assert_eq!(
            decide_bootstrap_refresh(
                Some(other),
                THIS_DEVICE,
                NOW_MS,
                Some(delayed_claim),
                true,
                true,
                None,
            ),
            BootstrapOutcome::Idle {
                revision: 8,
                owned_by_self: false,
                offer: None,
            }
        );

        // Paused local state on reconnect never writes back to the server.
        assert_eq!(
            decide_bootstrap_refresh(None, THIS_DEVICE, NOW_MS, None, false, false, None),
            BootstrapOutcome::Idle {
                revision: 0,
                owned_by_self: false,
                offer: None,
            }
        );
    }

    /// Delayed queued writes never publish a newly selected track that has not yet been confirmed
    /// playing by the engine, and preserve explicit ownership boundaries while paused or unowned.
    #[test]
    fn dispatch_guard_blocks_not_yet_playing_tracks_and_unowned_writes() {
        let track_a = TrackId::Provider("aaaaaaaaaaa".to_owned());
        let track_b = TrackId::Provider("bbbbbbbbbbb".to_owned());
        let periodic = PendingWrite::new(WriteKind::Position, WriteReason::Periodic);
        let pause = PendingWrite::new(WriteKind::Position, WriteReason::Pause);
        let explicit = PendingWrite::new(WriteKind::Full, WriteReason::Explicit);

        // Track B is loading while only Track A was heard: block delayed write.
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Loading,
            true,
            true,
            periodic,
            Some(&track_b),
            Some(&track_a),
        ));
        // Track B is held paused without ever playing: block delayed write.
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Paused,
            true,
            true,
            pause,
            Some(&track_b),
            Some(&track_a),
        ));
        // Same track still loading/buffering or stopped: block delayed write.
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Loading,
            true,
            true,
            periodic,
            Some(&track_a),
            Some(&track_a),
        ));
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Idle,
            true,
            true,
            periodic,
            Some(&track_a),
            Some(&track_a),
        ));
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Failed("boom".to_owned()),
            true,
            true,
            periodic,
            Some(&track_a),
            Some(&track_a),
        ));

        // Confirmed playing Track A: explicit allowed without ownership; periodic requires ownership.
        assert!(can_dispatch_sync_write(
            &PlaybackState::Playing,
            true,
            false,
            explicit,
            Some(&track_a),
            Some(&track_a),
        ));
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Playing,
            true,
            false,
            periodic,
            Some(&track_a),
            Some(&track_a),
        ));

        // Confirmed paused Track A: allowed only when owned and actively listening.
        assert!(can_dispatch_sync_write(
            &PlaybackState::Paused,
            true,
            true,
            pause,
            Some(&track_a),
            Some(&track_a),
        ));
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Paused,
            true,
            false,
            explicit,
            Some(&track_a),
            Some(&track_a),
        ));
        assert!(!can_dispatch_sync_write(
            &PlaybackState::Paused,
            false,
            true,
            pause,
            Some(&track_a),
            Some(&track_a),
        ));
    }

    /// Resetting sync state bumps the epoch, clears session state, and rejects obsolete toast
    /// accept/dismiss callbacks from prior epochs or superseded offers.
    #[test]
    fn reset_invalidates_obsolete_offers_and_clears_session_state() {
        let mut state = SyncState::new(true);
        state.bootstrapped = true;
        state.known_revision = Some(7);
        state.owned_by_self = true;
        state.active_listening = true;
        state.pending_claim = true;
        state.pending_write = Some(PendingWrite::new(WriteKind::Full, WriteReason::Explicit));

        let (epoch1, offer1, prev) = state.stage_offer(snapshot_from(OTHER_DEVICE, 7, NOW_MS));
        assert_eq!(prev, None);
        state.offer_toast = Some(42);

        // A newer offer supersedes the previous one; the old offer id is rejected.
        let (epoch2, offer2, prev) = state.stage_offer(snapshot_from(OTHER_DEVICE, 8, NOW_MS));
        assert_eq!(epoch1, epoch2);
        assert_eq!(prev, Some(42));
        state.offer_toast = Some(43);
        assert!(state.take_offer(epoch1, offer1).is_none());
        assert!(!state.dismiss_offer(epoch1, offer1));

        // Reset bumps epoch, returns the active toast id, and rejects the previously staged offer.
        assert_eq!(state.reset(), Some(43));
        assert_ne!(state.epoch, epoch2);
        assert!(!state.bootstrapped);
        assert_eq!(state.known_revision, None);
        assert!(!state.owned_by_self);
        assert!(!state.active_listening);
        assert!(!state.pending_claim);
        assert_eq!(state.pending_write, None);
        assert!(state.take_offer(epoch2, offer2).is_none());
        assert!(!state.dismiss_offer(epoch2, offer2));
    }
}
