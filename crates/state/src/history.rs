mod store;
mod sync;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use gpui::{App, Context, Entity, Task};
use music::features::HistorySync;
use music::sync::{HISTORY_LIMIT, HistoryEntry, new_uuid};
use music::{Track, TrackId};
use storage::Database;

pub use self::store::HistoryKey;
use self::store::{Applied, Edit, Entry, EntryKind, LoadMode, RemovedSynced, Row, Store};
use crate::playback::PlaybackEvent;
use crate::{
    AppSettings, Io, Network, Outcome, Playback, Reconnected, Session, SessionEvent, SessionState,
    Shelf, Toast, Toasts, Whence, join,
};

/// Delay schedule between failed history sync attempts before waiting for reconnect.
pub(crate) const RETRY_BACKOFF: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryState {
    Loading,
    Ready,
    Failed,
}

impl HistoryState {
    /// Where the history stands once a play is added to the list, new or put back by Undo. A
    /// failed load stays failed, since the older plays are still missing, until a load succeeds
    /// or the history is reset.
    fn with_play(&self) -> Self {
        match self {
            Self::Failed => Self::Failed,
            Self::Loading | Self::Ready => Self::Ready,
        }
    }
}

/// The play under way, timed until it has played long enough to count, by the same rule the
/// scrobbler uses. Only then does it reach the history and the provider, so a track skipped
/// early leaves no trace.
struct Listen {
    /// Which play this is, so a resume of it carries on timing it.
    key: PlayKey,
    /// The track as it started, stamped with when.
    track: Track,
    played_at_ms: i64,
    /// How long the track runs, refreshed while it plays in case the provider only knew it late.
    length: Duration,
    /// The playlist it plays from, for the provider's report.
    playlist: Option<String>,
    /// Time listened before the running stretch, seeks left out.
    listened: Duration,
    /// When the running stretch began, while the track plays.
    since: Option<Instant>,
    /// Whether the play is already in the history, so one listen never counts twice.
    recorded: bool,
}

/// Which play a listen times: the provider, the track and the queue occurrence it plays as, so
/// picking another occurrence of the same song starts a new play while a resume of this one does
/// not.
#[derive(Clone, Debug, PartialEq)]
struct PlayKey {
    provider: String,
    track: TrackId,
    occurrence: Option<String>,
}

impl Listen {
    /// A play of `key` starting at `now`, stamped with when it started.
    fn new(key: PlayKey, mut track: Track, playlist: Option<String>, now: Instant) -> Self {
        let played_at_ms = self::now();
        track.added_at = Some(played_at_ms.div_euclid(1_000));
        Self {
            key,
            length: track.duration,
            track,
            played_at_ms,
            playlist,
            listened: Duration::ZERO,
            since: Some(now),
            recorded: false,
        }
    }

    /// Takes up the details of a track that started with no name, restored by id alone, once
    /// playback has them, keeping when the play started.
    fn name(&mut self, track: &Track) {
        if !self.track.name.is_empty() || track.name.is_empty() {
            return;
        }
        self.track = Track {
            added_at: self.track.added_at,
            ..track.clone()
        };
    }

    /// Carries on timing this play when `key` names it, as a resume does, and says whether it
    /// did. Any other play, even of the same song, leaves this one as it stood.
    fn resume(&mut self, key: &PlayKey, now: Instant) -> bool {
        if self.key != *key {
            return false;
        }
        self.listening(true, now);
        true
    }

    /// Opens or closes the running stretch as the sound starts or stops moving.
    fn listening(&mut self, playing: bool, now: Instant) {
        match (playing, self.since) {
            (true, None) => self.since = Some(now),
            (false, Some(since)) => {
                self.listened += now.saturating_duration_since(since);
                self.since = None;
            }
            _ => {}
        }
    }

    /// How long the track has actually played by `now`, the running stretch included.
    fn played(&self, now: Instant) -> Duration {
        self.listened
            + self
                .since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }
}

/// A play removed while the Removed toast is up, kept so its Undo can put the play back.
enum Removal {
    Local {
        scope: String,
        track: Box<Track>,
        played_at_ms: i64,
        rows: Vec<Row>,
    },
    Synced {
        scope: String,
        entry: Box<HistoryEntry>,
        removed: RemovedSynced,
    },
}

/// A local store read deferred until the active SQLite write batch finishes committing.
struct PendingLoad {
    scope: String,
    mode: LoadMode,
    recent_client: Option<Arc<dyn music::MusicApi>>,
}

/// Listening history for the active account, combining the local play log with cross-device
/// [`HistorySync`] when the provider supports it and [`AppSettings::playback_sync`] is enabled.
pub struct History {
    session: Entity<Session>,
    playback: Entity<Playback>,
    settings: Entity<AppSettings>,
    store: Store,
    state: HistoryState,
    /// Why the last load failed, read only while the state is `Failed`.
    error: Option<String>,
    entries: Vec<Entry>,
    tracks: Vec<Track>,
    pending: Vec<Entry>,
    /// The play under way, until it ends or another track starts.
    listen: Option<Listen>,
    loaded_scope: Option<String>,
    loaded_live: bool,
    sync_enabled: bool,
    sync_supported: bool,
    task: Option<Task<()>>,
    sync_task: Option<Task<()>>,
    sync_cancel: Option<Arc<AtomicBool>>,
    sync_again: bool,
    pull_again: bool,
    pending_load: Option<PendingLoad>,
    retry_task: Option<Task<()>>,
    retry_attempt: usize,
    /// Edits waiting for the batch under way to finish.
    edits: Vec<Edit>,
    writing: Option<Task<()>>,
    /// Plays removed since the Removed toast went up, which its Undo puts back.
    removals: Vec<Removal>,
    /// The Removed toast, while it may still be up.
    removal_toast: Option<usize>,
    /// Bumped whenever the list is reset, cleared, or switches sync mode, so late async
    /// completions never mutate a newer account or mode.
    era: u64,
    /// Bumped on every user-driven mutation so an in-flight sync pass never flashes stale state
    /// over a newer local play, removal, undo, or clear.
    mutation_seq: u64,
}

impl History {
    pub fn new(
        session: Entity<Session>,
        playback: Entity<Playback>,
        settings: Entity<AppSettings>,
        network: &Entity<Network>,
        database: Database,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn | SessionEvent::Reconnected => this.on_session_ready(cx),
            SessionEvent::SignedOut => {
                // a play under way belongs to the account that left
                this.listen = None;
                this.reset(cx)
            }
            SessionEvent::WentOffline => this.on_went_offline(cx),
            SessionEvent::LocalChanged => this.refresh(cx),
        })
        .detach();
        // Deferred so a `SignedOut` emitted in the same session update (as on a provider switch
        // that enters offline mode directly) resets the previous scope before this loads the next.
        cx.observe(&session, |_, _, cx| {
            let history = cx.weak_entity();
            cx.defer(move |cx| {
                history
                    .update(cx, |this, cx| this.on_session_changed(cx))
                    .ok();
            });
        })
        .detach();
        cx.observe(&settings, |this, _, cx| this.on_settings_changed(cx))
            .detach();
        cx.subscribe(network, |this, _, _: &Reconnected, cx| {
            this.on_network_reconnected(cx)
        })
        .detach();
        cx.subscribe(&playback, |this, _, event, cx| match event {
            PlaybackEvent::StartedPlayback => this.begin(cx),
            PlaybackEvent::EndedPlayback => this.leave(cx),
            PlaybackEvent::Paused | PlaybackEvent::Seeked => this.tick(cx),
        })
        .detach();
        // whether the play has earned its place is checked on every position report
        cx.observe(&playback, |this, _, cx| this.tick(cx)).detach();
        let ticks = playback.read(cx).ticks().clone();
        cx.observe(&ticks, |this, _, cx| this.tick(cx)).detach();

        let sync_enabled = settings.read(cx).playback_sync();
        let mut history = Self {
            session,
            playback,
            settings,
            store: Store::new(database),
            state: HistoryState::Ready,
            error: None,
            entries: Vec::new(),
            tracks: Vec::new(),
            pending: Vec::new(),
            listen: None,
            loaded_scope: None,
            loaded_live: false,
            sync_enabled,
            sync_supported: false,
            task: None,
            sync_task: None,
            sync_cancel: None,
            sync_again: false,
            pull_again: false,
            pending_load: None,
            retry_task: None,
            retry_attempt: 0,
            edits: Vec::new(),
            writing: None,
            removals: Vec::new(),
            removal_toast: None,
            era: 0,
            mutation_seq: 0,
        };
        history.refresh(cx);
        history
    }

    pub fn state(&self) -> &HistoryState {
        &self.state
    }

    /// Why the plays could not be loaded, while the history stands failed.
    pub fn error(&self) -> Option<&str> {
        match self.state {
            HistoryState::Failed => self.error.as_deref(),
            _ => None,
        }
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// How often the listener played the song `id` as far as the kept history goes, and when
    /// last, as a Unix time. `None` for a song the history does not hold.
    pub fn plays_of(&self, id: &TrackId) -> Option<(usize, i64)> {
        let mut plays = self
            .tracks
            .iter()
            .filter(|track| track.id.as_ref() == Some(id))
            .filter_map(|track| track.added_at);
        let first = plays.next()?;
        Some(plays.fold((1, first), |(count, last), at| (count + 1, last.max(at))))
    }

    /// Returns the unique identity of the play at `index`, distinguishing rows that share a track
    /// and timestamp.
    pub fn entry_key(&self, index: usize) -> Option<HistoryKey> {
        self.entries.get(index).and_then(Entry::key)
    }

    /// Removes the exact play identified by `key` and offers to put it back. A play no longer in
    /// the list, such as one removed a moment ago, is left alone.
    pub fn remove_key(&mut self, key: &HistoryKey, cx: &mut Context<Self>) {
        let Some(scope) = self.scope(cx) else {
            return;
        };
        let Some(at) = self.entries.iter().position(|held| held.matches_key(key)) else {
            return;
        };
        let entry = self.entries.remove(at);
        self.tracks.remove(at);
        self.pending.retain(|held| match (&held.kind, &entry.kind) {
            (EntryKind::Synced { id: a }, EntryKind::Synced { id: b }) => a != b,
            (EntryKind::Local, EntryKind::Local) => {
                !(held.track.id == entry.track.id && held.played_at_ms == entry.played_at_ms)
            }
            _ => true,
        });
        self.mutation_seq += 1;
        cx.notify();

        let edit = match entry.to_history_entry() {
            Some(history_entry) => Edit::RemoveSynced {
                scope,
                entry: Box::new(history_entry),
            },
            None => Edit::RemoveLocal {
                scope,
                track: Box::new(entry.track),
                played_at_ms: entry.played_at_ms,
            },
        };
        self.write(edit, cx);
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.scope(cx) else {
            return;
        };
        let sync_clear = self.sync_active(cx);
        self.clear_list(cx);
        let edit = match sync_clear {
            true => Edit::WipeSynced(scope),
            false => Edit::WipeLocal(scope),
        };
        self.write(edit, cx);
    }

    /// Drops the list and loads it again, so the page shows its skeleton until the plays land.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.entries.clear();
        self.tracks.clear();
        self.state = HistoryState::Loading;
        cx.notify();
        self.refresh(cx);
    }

    /// Loads the plays again and keeps the list on screen until they land, which is how the
    /// history picks up plays from other devices in the background.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.scope(cx) else {
            return self.reset(cx);
        };
        if self.loaded_scope.as_deref() != Some(scope.as_str()) {
            self.reset(cx);
        }
        self.loaded_scope = Some(scope.clone());

        if self.enabled_sync(cx).is_some() {
            // a failed read is tried again even with plays recorded since on screen, which stay
            // there while it runs
            let unread = self.tracks.is_empty() || self.state == HistoryState::Failed;
            if unread && self.task.is_none() && self.pending_load.is_none() {
                if self.tracks.is_empty() {
                    self.state = HistoryState::Loading;
                    cx.notify();
                }
                self.load_local_store(scope, LoadMode::Synced, None, cx);
            }
            self.kick_sync(true, cx);
            return;
        }

        let client = self.session.read(cx).client();
        let is_live = client.is_some();
        if (self.task.is_some() || self.pending_load.is_some()) && self.loaded_live == is_live {
            return;
        }
        if self.tracks.is_empty() {
            self.state = HistoryState::Loading;
            cx.notify();
        }
        let mode = match self.sync_enabled
            && !self.session.read(cx).local_only()
            && matches!(
                self.session.read(cx).state(),
                SessionState::Offline(_) | SessionState::Restoring
            ) {
            true => LoadMode::OfflineIfSupported,
            false => LoadMode::LocalOnly,
        };
        let recent_client = match mode {
            LoadMode::LocalOnly => client,
            LoadMode::Synced | LoadMode::OfflineIfSupported => None,
        };
        self.load_local_store(scope, mode, recent_client, cx);
    }

    fn on_session_changed(&mut self, cx: &mut Context<Self>) {
        let current = self.scope(cx);
        if current == self.loaded_scope {
            return;
        }
        self.reset(cx);
        if current.is_some() {
            self.refresh(cx);
        }
    }

    fn on_session_ready(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.scope(cx) else {
            return self.reset(cx);
        };
        if self.loaded_scope.as_deref() != Some(scope.as_str()) {
            self.reset(cx);
        }
        let has_sync = self.live_sync(cx).is_some();
        if !self.session.read(cx).local_only() {
            self.sync_supported = has_sync;
            self.write(
                Edit::MarkSupported {
                    scope,
                    supported: has_sync,
                },
                cx,
            );
        }
        self.retry_attempt = 0;
        self.retry_task = None;
        self.refresh(cx);
    }

    fn on_went_offline(&mut self, cx: &mut Context<Self>) {
        self.cancel_sync();
        let current = self.scope(cx);
        if current != self.loaded_scope {
            self.reset(cx);
            if current.is_some() {
                self.refresh(cx);
            }
            return;
        }
        if self.loaded_live && (self.task.is_some() || self.pending_load.is_some()) {
            self.pending_load = None;
            self.task = None;
            self.loaded_live = false;
            self.refresh(cx);
            return;
        }
        self.settle_loading(cx);
    }

    fn on_settings_changed(&mut self, cx: &mut Context<Self>) {
        let enabled = self.settings.read(cx).playback_sync();
        if enabled == self.sync_enabled {
            return;
        }
        self.sync_enabled = enabled;
        self.cancel_sync();
        self.era += 1;
        self.task = None;
        self.pending.clear();
        self.retry_attempt = 0;
        self.pending_load = None;
        if !enabled
            && self
                .removals
                .iter()
                .any(|removal| matches!(removal, Removal::Synced { .. }))
        {
            self.removals.clear();
            if let Some(id) = self.removal_toast.take() {
                Toasts::close(id, cx);
            }
        }
        let Some(scope) = self.scope(cx) else {
            self.settle_loading(cx);
            return;
        };
        self.loaded_scope = Some(scope.clone());
        match enabled {
            true => {
                let mode = match self.live_sync(cx).is_some() {
                    true => LoadMode::Synced,
                    false => LoadMode::OfflineIfSupported,
                };
                self.load_local_store(scope, mode, None, cx);
                self.kick_sync(true, cx);
            }
            false => {
                let client = self.session.read(cx).client();
                self.load_local_store(scope, LoadMode::LocalOnly, client, cx);
            }
        }
    }

    fn on_network_reconnected(&mut self, cx: &mut Context<Self>) {
        self.retry_attempt = 0;
        self.retry_task = None;
        if self.enabled_sync(cx).is_some() {
            self.kick_sync(true, cx);
        }
    }

    /// Loads this account's SQLite history (and optionally `client.recently_played()` in legacy
    /// local mode) on tokio, applying the result only if the account, era, and mutation sequence
    /// still match. Defers until any active SQLite write batch commits so a read never races with
    /// an uncommitted delete or clear.
    fn load_local_store(
        &mut self,
        scope: String,
        mode: LoadMode,
        recent_client: Option<Arc<dyn music::MusicApi>>,
        cx: &mut Context<Self>,
    ) {
        self.loaded_live = recent_client.is_some();
        if self.writing.is_some() {
            self.pending_load = Some(PendingLoad {
                scope,
                mode,
                recent_client,
            });
            return;
        }
        let store = self.store.clone();
        let era = self.era;
        let started_mutation = self.mutation_seq;
        let load_scope = scope.clone();
        let retry_client = recent_client.clone();
        let io = Io::global(cx);
        let load_handle = io.spawn(async move {
            tokio::task::spawn_blocking(move || store.load(&load_scope, mode)).await?
        });
        let recent_handle =
            recent_client.map(|client| io.spawn(async move { client.recently_played().await }));

        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(load_handle).await;
            let recent = match recent_handle {
                Some(handle) => join(handle).await,
                None => Ok(Vec::new()),
            };
            this.update(cx, |this, cx| {
                this.task = None;
                if this.era != era || this.scope(cx).as_deref() != Some(scope.as_str()) {
                    return;
                }
                if this.mutation_seq != started_mutation || this.writing.is_some() {
                    if let Ok(loaded) = &loaded
                        && this.live_sync(cx).is_none()
                    {
                        this.sync_supported = loaded.sync_supported;
                    }
                    this.load_local_store(scope, mode, retry_client, cx);
                    return;
                }
                match loaded {
                    Ok(loaded) => {
                        if this.live_sync(cx).is_none() {
                            this.sync_supported = loaded.sync_supported;
                        }
                        let mut plays = std::mem::take(&mut this.pending);
                        if plays.is_empty() {
                            plays = loaded.entries;
                        } else {
                            plays.extend(loaded.entries);
                            plays.sort_by_key(|a| std::cmp::Reverse(a.played_at_ms));
                        }
                        dedupe_entries(&mut plays);
                        let entries = match mode {
                            LoadMode::LocalOnly => merge_recent(recent, plays, HISTORY_LIMIT),
                            LoadMode::Synced | LoadMode::OfflineIfSupported => {
                                plays.truncate(HISTORY_LIMIT);
                                plays
                            }
                        };
                        let still_syncing_empty = entries.is_empty() && this.sync_task.is_some();
                        this.set_entries(entries);
                        if !still_syncing_empty {
                            this.state = HistoryState::Ready;
                        }
                    }
                    Err(error) => {
                        log::warn!("history: cannot load plays: {error:#}");
                        this.error = Some(format!("{error:#}"));
                        this.state = HistoryState::Failed;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Starts or queues one cross-device history sync pass on `Io::global(cx)`.
    fn kick_sync(&mut self, pull_remote: bool, cx: &mut Context<Self>) {
        let Some(api) = self.enabled_sync(cx) else {
            return;
        };
        let Some(scope) = self.scope(cx) else {
            return;
        };
        if self.sync_task.is_some() || self.writing.is_some() {
            self.sync_again = true;
            self.pull_again |= pull_remote;
            return;
        }
        self.retry_task = None;
        self.sync_again = false;
        self.pull_again = false;

        let store = self.store.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.sync_cancel = Some(cancelled.clone());
        let era = self.era;
        let started_mutation = self.mutation_seq;
        let run_scope = scope.clone();
        let handle = Io::global(cx).spawn(async move {
            sync::sync_scope(store, run_scope, api, pull_remote, cancelled).await
        });

        self.sync_task = Some(cx.spawn(async move |this, cx| {
            let result = join(handle).await;
            this.update(cx, |this, cx| {
                this.sync_task = None;
                this.sync_cancel = None;
                if this.era != era
                    || !this.sync_enabled
                    || this.scope(cx).as_deref() != Some(scope.as_str())
                {
                    return;
                }
                match result {
                    Ok(outcome) => {
                        if outcome.cancelled {
                            this.settle_loading(cx);
                            return;
                        }
                        Network::reached(cx);
                        this.retry_attempt = 0;
                        if this.mutation_seq == started_mutation && this.writing.is_none() {
                            this.set_entries(outcome.entries);
                            this.state = HistoryState::Ready;
                            cx.notify();
                        } else {
                            this.sync_again = true;
                        }
                        if outcome.has_pending || this.sync_again {
                            let pull = std::mem::take(&mut this.pull_again);
                            this.sync_again = false;
                            this.kick_sync(pull, cx);
                        }
                        this.settle_loading(cx);
                    }
                    Err(error) => {
                        log::warn!("history: cannot sync listening history: {error:#}");
                        crate::noted(&error, cx);
                        // The retry owns the queued pull now, even if offline mode delays it.
                        this.sync_again = false;
                        this.pull_again |= pull_remote;
                        this.settle_loading(cx);
                        this.schedule_retry(cx);
                    }
                }
            })
            .ok();
        }));
    }

    fn schedule_retry(&mut self, cx: &mut Context<Self>) {
        if self.retry_task.is_some() || self.enabled_sync(cx).is_none() {
            return;
        }
        let delay = RETRY_BACKOFF[self.retry_attempt.min(RETRY_BACKOFF.len() - 1)];
        self.retry_attempt = self.retry_attempt.saturating_add(1);
        let era = self.era;
        self.retry_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                this.retry_task = None;
                if this.era != era || Network::lost(cx) {
                    return;
                }
                let pull = std::mem::take(&mut this.pull_again);
                this.sync_again = false;
                this.kick_sync(pull, cx);
            })
            .ok();
        }));
    }

    fn cancel_sync(&mut self) {
        if let Some(cancel) = self.sync_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.sync_task = None;
        self.retry_task = None;
        self.sync_again = false;
        self.pull_again = false;
    }

    /// Queues an edit, and starts a batch unless one is under way.
    fn write(&mut self, edit: Edit, cx: &mut Context<Self>) {
        self.edits.push(edit);
        if self.writing.is_none() {
            self.flush(cx);
        }
    }

    /// Runs every queued edit as one batch, then the edits queued meanwhile.
    fn flush(&mut self, cx: &mut Context<Self>) {
        let edits = std::mem::take(&mut self.edits);
        if edits.is_empty() {
            self.writing = None;
            if let Some(load) = self.pending_load.take()
                && self.scope(cx).as_deref() == Some(load.scope.as_str())
            {
                self.load_local_store(load.scope, load.mode, load.recent_client, cx);
            }
            if std::mem::take(&mut self.sync_again) {
                let pull = std::mem::take(&mut self.pull_again);
                self.kick_sync(pull, cx);
            }
            self.settle_loading(cx);
            return;
        }
        let store = self.store.clone();
        let io = Io::global(cx);
        let era = self.era;
        self.writing = Some(cx.spawn(async move |this, cx| {
            let applied = io.spawn_blocking(move || store.apply_batch(edits)).await;
            this.update(cx, |this, cx| {
                match applied {
                    Ok(applied) => this.applied(applied, era, cx),
                    Err(error) => log::warn!("history: write task failed: {error}"),
                }
                this.flush(cx);
            })
            .ok();
        }));
    }

    /// Takes in a finished batch. Removals offer an undo, and a removal that failed puts its
    /// play back, unless the list was reset since the batch started.
    fn applied(&mut self, applied: Vec<Applied>, era: u64, cx: &mut Context<Self>) {
        let current = era == self.era;
        let active_scope = self.scope(cx);
        let mut removed = Vec::new();
        let mut needs_sync = false;

        for done in applied {
            match done {
                Applied::RecordedLocal(Ok(()))
                | Applied::RestoredLocal(Ok(()))
                | Applied::WipedLocal(Ok(()))
                | Applied::MarkedSupported(Ok(())) => {}
                Applied::RecordedLocal(Err(error)) => {
                    log::warn!("history: cannot save a play: {error:#}");
                }
                Applied::RecordedSynced {
                    scope,
                    result: Ok(()),
                } => {
                    if active_scope.as_deref() == Some(scope.as_str()) {
                        needs_sync = true;
                    }
                }
                Applied::RecordedSynced {
                    result: Err(error), ..
                } => {
                    log::warn!("history: cannot save a synced play: {error:#}");
                }
                Applied::RemovedLocal {
                    scope,
                    track,
                    played_at_ms,
                    rows: Ok(rows),
                } => {
                    if current {
                        removed.push(Removal::Local {
                            scope,
                            track,
                            played_at_ms,
                            rows,
                        });
                    }
                }
                Applied::RemovedLocal {
                    scope,
                    track,
                    played_at_ms,
                    rows: Err(error),
                } => {
                    log::warn!("history: cannot remove a play: {error:#}");
                    if current && active_scope.as_deref() == Some(scope.as_str()) {
                        self.put_back(Entry::from_local(played_at_ms, *track));
                        cx.notify();
                    }
                    failed("toast-history-remove-failed", &error, cx);
                }
                Applied::RemovedSynced {
                    scope,
                    entry,
                    outcome: Ok(outcome),
                } => {
                    if outcome.queued_delete() && active_scope.as_deref() == Some(scope.as_str()) {
                        needs_sync = true;
                    }
                    if current {
                        removed.push(Removal::Synced {
                            scope,
                            entry,
                            removed: outcome,
                        });
                    }
                }
                Applied::RemovedSynced {
                    scope,
                    entry,
                    outcome: Err(error),
                } => {
                    log::warn!("history: cannot remove a synced play: {error:#}");
                    if current && active_scope.as_deref() == Some(scope.as_str()) {
                        self.put_back(Entry::from_synced(*entry));
                        cx.notify();
                    }
                    failed("toast-history-remove-failed", &error, cx);
                }
                Applied::RestoredLocal(Err(error)) => {
                    log::warn!("history: cannot restore plays: {error:#}");
                    failed("toast-history-restore-failed", &error, cx);
                    self.refresh(cx);
                }
                Applied::RestoredSynced {
                    scope,
                    old_id,
                    outcome: Ok(restored),
                } => {
                    if restored.entry.id != old_id {
                        for edit in &mut self.edits {
                            if let Edit::RemoveSynced {
                                scope: owner,
                                entry,
                            } = edit
                                && owner == &scope
                                && entry.id == old_id
                            {
                                entry.id.clone_from(&restored.entry.id);
                            }
                        }
                    }
                    if active_scope.as_deref() == Some(scope.as_str()) {
                        if restored.entry.id != old_id {
                            self.remap_entry_id(&old_id, &restored.entry.id);
                        }
                        if restored.needs_sync {
                            needs_sync = true;
                        }
                    }
                }
                Applied::RestoredSynced {
                    outcome: Err(error),
                    ..
                } => {
                    log::warn!("history: cannot restore synced play: {error:#}");
                    failed("toast-history-restore-failed", &error, cx);
                    self.refresh(cx);
                }
                Applied::WipedLocal(Err(error)) => {
                    log::warn!("history: cannot clear plays: {error:#}");
                    failed("toast-history-clear-failed", &error, cx);
                    self.refresh(cx);
                }
                Applied::WipedSynced {
                    scope,
                    result: Ok(()),
                } => {
                    if active_scope.as_deref() == Some(scope.as_str()) {
                        needs_sync = true;
                    }
                }
                Applied::WipedSynced {
                    result: Err(error), ..
                } => {
                    log::warn!("history: cannot clear synced plays: {error:#}");
                    failed("toast-history-clear-failed", &error, cx);
                    self.refresh(cx);
                }
                Applied::MarkedSupported(Err(error)) => {
                    log::warn!("history: cannot update sync capability: {error:#}");
                }
            }
        }
        if !removed.is_empty() {
            self.offer_undo(removed, cx);
        }
        if needs_sync && self.enabled_sync(cx).is_some() {
            self.retry_attempt = 0;
            self.kick_sync(false, cx);
        }
    }

    /// Shows the Removed toast, or keeps the one already up and restarts its clock, so one
    /// Undo puts back everything removed while it was up.
    fn offer_undo(&mut self, removed: Vec<Removal>, cx: &mut Context<Self>) {
        let toasts = Toasts::entity(cx);
        let up = self
            .removal_toast
            .filter(|id| toasts.read(cx).shown().iter().any(|toast| toast.id == *id));
        if up.is_none() {
            self.removals.clear();
        }
        self.removals.extend(removed);

        let history = cx.entity().downgrade();
        let toast = Toast::new(Outcome::Plain, "toast-history-removed")
            .count(self.removals.len())
            .undo(move |cx| {
                history.update(cx, |history, cx| history.undo(cx)).ok();
            });
        match up {
            Some(id) => Toasts::settle(id, toast, cx),
            None => self.removal_toast = Some(Toasts::post(toast, cx)),
        }
    }

    /// Puts back every play the Removed toast reports. Plays of an account no longer signed in
    /// go back into its log without touching the list on screen.
    fn undo(&mut self, cx: &mut Context<Self>) {
        self.removal_toast = None;
        let scope = self.scope(cx);
        let mut local_rows = Vec::new();
        let mut synced_edits = Vec::new();
        for removal in std::mem::take(&mut self.removals) {
            match removal {
                Removal::Local {
                    scope: row_scope,
                    track,
                    played_at_ms,
                    rows,
                } => {
                    if scope.as_deref() == Some(row_scope.as_str()) {
                        self.put_back(Entry::from_local(played_at_ms, *track));
                    }
                    local_rows.extend(rows);
                }
                Removal::Synced {
                    scope: row_scope,
                    entry,
                    removed,
                } => {
                    if scope.as_deref() == Some(row_scope.as_str()) {
                        self.put_back(Entry::from_synced(entry.as_ref().clone()));
                    }
                    synced_edits.push(Edit::RestoreSynced {
                        scope: row_scope,
                        entry,
                        removed,
                    });
                }
            }
        }
        self.mutation_seq += 1;
        cx.notify();
        if !local_rows.is_empty() {
            self.write(Edit::RestoreLocal(local_rows), cx);
        }
        for edit in synced_edits {
            self.write(edit, cx);
        }
    }

    /// Puts a play back into the list where its timestamp places it. A play the list already
    /// holds is left alone, and one put back during a load survives it.
    fn put_back(&mut self, entry: Entry) {
        let duplicate = match &entry.kind {
            EntryKind::Synced { id } => self
                .entries
                .iter()
                .any(|held| held.sync_id() == Some(id.as_str())),
            EntryKind::Local => self.entries.iter().any(|held| {
                !held.is_synced()
                    && held.track.id == entry.track.id
                    && held.played_at_ms == entry.played_at_ms
            }),
        };
        if duplicate {
            return;
        }
        let at = self
            .entries
            .iter()
            .position(|held| held.played_at_ms < entry.played_at_ms)
            .unwrap_or(self.entries.len());
        if self.task.is_some() {
            self.pending.push(entry.clone());
        }
        self.tracks.insert(at, entry.track.clone());
        self.entries.insert(at, entry);
        self.entries.truncate(HISTORY_LIMIT);
        self.tracks.truncate(HISTORY_LIMIT);
        self.state = self.state.with_play();
    }

    /// Replaces the in-memory UUID of a restored synced entry when Undo minted a new one.
    fn remap_entry_id(&mut self, old_id: &str, new_id: &str) {
        for entry in self.entries.iter_mut().chain(self.pending.iter_mut()) {
            if let EntryKind::Synced { id } = &mut entry.kind
                && id == old_id
            {
                *id = new_id.to_owned();
            }
        }
    }

    /// Starts timing the track now playing, or carries on with it when it only resumed. A radio
    /// station is no song, so it is never timed.
    fn begin(&mut self, cx: &mut Context<Self>) {
        let playback = self.playback.read(cx);
        let Some(track) = playback.track().cloned() else {
            return;
        };
        let Some(track_id) = track.id.clone().filter(|id| !id.is_station()) else {
            // the song played before the station counts again once it comes back
            self.leave(cx);
            return;
        };
        let Some(provider) = self.session.read(cx).track_slug(&track_id) else {
            self.leave(cx);
            return;
        };
        let key = PlayKey {
            provider: provider.to_owned(),
            track: track_id,
            occurrence: playback.occurrence(cx).map(str::to_owned),
        };
        let now = Instant::now();
        if self
            .listen
            .as_mut()
            .is_some_and(|listen| listen.resume(&key, now))
        {
            return;
        }
        let playlist = playback
            .origin(cx)
            .filter(|origin| origin.whence == Whence::Playlist)
            .map(|origin| origin.id.to_string());
        self.leave(cx);
        self.listen = Some(Listen::new(key, track, playlist, now));
    }

    /// Follows the play under way as it pauses, seeks or moves on, and records it the moment it
    /// has played long enough.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let Some(listen) = self.listen.as_mut().filter(|listen| !listen.recorded) else {
            return;
        };
        let playback = self.playback.read(cx);
        // a preview of the same song is no part of this play
        let current = playback
            .track()
            .filter(|_| playback.previewing().is_none())
            .filter(|track| track.id.as_ref() == Some(&listen.key.track));
        if let Some(track) = current.filter(|track| !track.duration.is_zero()) {
            listen.length = track.duration;
        }
        if let Some(track) = current {
            listen.name(track);
        }
        // a seek that stalls the sound parks the clock while the state stays Playing
        let playing = current.is_some() && playback.sounding();
        listen.listening(playing, Instant::now());
        // a pause can close the stretch that earned the play, so it counts paused too
        if !self.earned(cx) {
            return;
        }
        // a play earned while no account is settled, during a sign-in, is tried again next tick
        if self.record(cx)
            && let Some(listen) = self.listen.as_mut()
        {
            listen.recorded = true;
        }
    }

    /// Ends the play under way, recording it if it played long enough by now.
    fn leave(&mut self, cx: &mut Context<Self>) {
        let Some(listen) = self.listen.as_mut() else {
            return;
        };
        listen.listening(false, Instant::now());
        if !listen.recorded && self.earned(cx) {
            self.record(cx);
        }
        self.listen = None;
    }

    /// Whether the play under way has earned a place in the history, by the threshold the
    /// listener set for scrobbling.
    fn earned(&self, cx: &App) -> bool {
        let threshold = self.settings.read(cx).scrobble_threshold();
        self.listen
            .as_ref()
            .is_some_and(|listen| threshold.earned(listen.length, listen.played(Instant::now())))
    }

    /// Adds the play under way to the history and tells its provider, answering whether it was
    /// taken: not while no account is settled to keep it, as during a sign-in.
    fn record(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(scope) = self.scope(cx) else {
            return false;
        };
        let Some(listen) = self.listen.as_ref() else {
            return false;
        };
        let PlayKey {
            provider,
            track: track_id,
            ..
        } = listen.key.clone();
        let track = listen.track.clone();
        let played_at_ms = listen.played_at_ms;
        let playlist = listen.playlist.clone();

        if self.loaded_scope.as_deref() != Some(scope.as_str()) {
            self.reset(cx);
            self.loaded_scope = Some(scope.clone());
        }

        let sync_this = self.should_sync_track(&track, &track_id, cx);

        let synced_id = match sync_this {
            true => match new_uuid() {
                Ok(id) => Some(id),
                Err(error) => {
                    log::warn!("history: cannot mint synced play uuid, keeping locally: {error:#}");
                    None
                }
            },
            false => None,
        };

        let (entry, edit) = match synced_id {
            Some(id) => {
                let history_entry = HistoryEntry {
                    id,
                    played_at_ms,
                    track,
                };
                let entry = Entry::from_synced(history_entry.clone());
                let edit = Edit::RecordSynced {
                    scope,
                    entry: Box::new(history_entry),
                };
                (entry, edit)
            }
            None => {
                let entry = Entry::from_local(played_at_ms, track.clone());
                let edit = Edit::RecordLocal {
                    scope,
                    provider,
                    track: Box::new(track),
                    played_at_ms,
                };
                (entry, edit)
            }
        };

        self.mutation_seq += 1;
        // the oldest play goes first, so a full list never grows its buffer to take the newest
        self.entries.truncate(HISTORY_LIMIT.saturating_sub(1));
        self.tracks.truncate(HISTORY_LIMIT.saturating_sub(1));
        self.tracks.insert(0, entry.track.clone());
        if self.task.is_some() {
            self.pending.push(entry.clone());
        }
        self.entries.insert(0, entry);
        self.state = self.state.with_play();
        cx.notify();

        self.report(&track_id, playlist, cx);
        self.write(edit, cx);
        true
    }

    /// Reports the play to the provider that owns the track, from `playlist` when it played from
    /// one, fire-and-forget. A failure is logged and dropped, never touching what the listener
    /// hears.
    fn report(&self, track_id: &TrackId, playlist_id: Option<String>, cx: &Context<Self>) {
        let Some(track_id) = track_id.provider().map(str::to_owned) else {
            return;
        };
        let Some(client) = self.session.read(cx).client() else {
            return;
        };
        Io::global(cx).spawn(async move {
            if let Err(error) = client.report_play(&track_id, playlist_id.as_deref()).await {
                log::warn!("history: cannot report the play to the provider: {error:#}");
            }
        });
    }

    /// Whether `track` should be recorded as a cross-device synced event rather than a local-only
    /// play. Only catalog tracks of the signed-in provider qualify; files, stations, outside
    /// songs and disabled or unsupported sessions stay local.
    fn should_sync_track(&self, track: &Track, track_id: &TrackId, cx: &App) -> bool {
        if !self.sync_enabled || self.session.read(cx).local_only() {
            return false;
        }
        if !matches!(track_id, TrackId::Provider(_)) {
            return false;
        }
        if let Some(sync) = self.live_sync(cx) {
            return sync.syncs_track(track);
        }
        matches!(
            self.session.read(cx).state(),
            SessionState::Offline(_) | SessionState::Restoring
        ) && self.sync_supported
            && !track.name.trim().is_empty()
    }

    /// Returns the active provider's [`HistorySync`] feature when signed in online.
    fn live_sync(&self, cx: &App) -> Option<Arc<dyn HistorySync>> {
        let session = self.session.read(cx);
        if session.local_only() {
            return None;
        }
        session
            .features_of(Shelf::Streaming)
            .get::<dyn HistorySync>()
    }

    /// Returns the active [`HistorySync`] feature when [`AppSettings::playback_sync`] is enabled.
    fn enabled_sync(&self, cx: &App) -> Option<Arc<dyn HistorySync>> {
        self.sync_enabled.then(|| self.live_sync(cx)).flatten()
    }

    /// Whether this scope currently operates in synced mode (enabled in settings, and either
    /// live [`HistorySync`] is registered or this offline account previously supported it).
    fn sync_active(&self, cx: &App) -> bool {
        if !self.sync_enabled || self.session.read(cx).local_only() {
            return false;
        }
        self.live_sync(cx).is_some()
            || (matches!(
                self.session.read(cx).state(),
                SessionState::Offline(_) | SessionState::Restoring
            ) && self.sync_supported)
    }

    /// Account-isolated history key (`{provider}:{account}`), including during offline restore
    /// for providers that expose a stored account id.
    fn scope(&self, cx: &App) -> Option<String> {
        let session = self.session.read(cx);
        let account = session.saved_account()?;
        let provider = match session.local_only() {
            true => session.local_slug(),
            false => session.provider_slug()?,
        };
        Some(format!("{provider}:{account}"))
    }

    fn set_entries(&mut self, entries: Vec<Entry>) {
        self.tracks = entries.iter().map(|entry| entry.track.clone()).collect();
        self.entries = entries;
    }

    /// Leaves [`HistoryState::Loading`] once no local load or remote sync is still in flight.
    fn settle_loading(&mut self, cx: &mut Context<Self>) {
        if self.state == HistoryState::Loading
            && self.task.is_none()
            && self.sync_task.is_none()
            && self.pending_load.is_none()
            && !self.sync_again
        {
            self.state = HistoryState::Ready;
            cx.notify();
        }
    }

    /// Clears the displayed list for an explicit clear while keeping account identity intact.
    fn clear_list(&mut self, cx: &mut Context<Self>) {
        self.cancel_sync();
        self.task = None;
        self.entries.clear();
        self.tracks.clear();
        self.pending.clear();
        self.removals.clear();
        self.pending_load = None;
        self.era += 1;
        self.mutation_seq += 1;
        if let Some(id) = self.removal_toast.take() {
            Toasts::close(id, cx);
        }
        self.state = HistoryState::Ready;
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.cancel_sync();
        self.task = None;
        self.loaded_scope = None;
        self.loaded_live = false;
        self.sync_supported = false;
        self.retry_attempt = 0;
        self.pending_load = None;
        self.entries.clear();
        self.tracks.clear();
        self.pending.clear();
        self.removals.clear();
        self.era += 1;
        self.mutation_seq += 1;
        if let Some(id) = self.removal_toast.take() {
            Toasts::close(id, cx);
        }
        self.state = HistoryState::Ready;
        cx.notify();
    }
}

/// Shows that a change to the history failed, with the error below it.
fn failed(key: &'static str, error: &anyhow::Error, cx: &mut App) {
    Toasts::with_detail(Outcome::Failed, key, None, format!("{error:#}"), cx);
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Folds the provider's cross-device recently played into the local play log. The timestamped
/// local log leads, so whatever just played here stays on top. Played-elsewhere tracks fold in
/// after, deduped, in the provider's newest-first order. A failed fetch folds in nothing, and
/// no more than `limit` plays come back.
fn merge_recent(recent: Result<Vec<Track>>, mut local: Vec<Entry>, limit: usize) -> Vec<Entry> {
    let mut recent = recent.unwrap_or_else(|error| {
        log::warn!("history: cannot load the provider's recently played: {error:#}");
        Vec::new()
    });
    local.truncate(limit);
    let fresh: Vec<bool> = {
        let mut seen: HashSet<&TrackId> = local
            .iter()
            .filter_map(|entry| entry.track.id.as_ref())
            .collect();
        recent
            .iter()
            .map(|track| track.id.as_ref().is_some_and(|id| seen.insert(id)))
            .collect()
    };
    let mut fresh = fresh.into_iter();
    recent.retain(|_| fresh.next().unwrap_or(false));
    recent.truncate(limit - local.len());
    local.reserve_exact(recent.len());
    local.extend(recent.into_iter().map(|track| {
        let played_at_ms = track.added_at.unwrap_or(0).saturating_mul(1_000);
        Entry {
            kind: EntryKind::Local,
            played_at_ms,
            track,
        }
    }));
    local
}

/// Drops duplicate plays while keeping order: synced entries deduplicate by UUID and local plays
/// by `(track_id, played_at_ms)`.
fn dedupe_entries(plays: &mut Vec<Entry>) {
    let mut seen_synced: HashSet<String> = HashSet::new();
    let mut seen_local: HashSet<(Option<TrackId>, i64)> = HashSet::new();
    plays.retain(|entry| match &entry.kind {
        EntryKind::Synced { id } => seen_synced.insert(id.clone()),
        EntryKind::Local => seen_local.insert((entry.track.id.clone(), entry.played_at_ms)),
    });
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use music::{Track, TrackId};

    use super::{HistoryState, Listen, PlayKey};

    fn key(occurrence: &str) -> PlayKey {
        PlayKey {
            provider: "test".to_owned(),
            track: TrackId::from("song"),
            occurrence: Some(occurrence.to_owned()),
        }
    }

    #[test]
    fn a_play_added_after_a_failed_load_keeps_it_failed() {
        assert_eq!(HistoryState::Failed.with_play(), HistoryState::Failed);
        assert_eq!(HistoryState::Loading.with_play(), HistoryState::Ready);
        assert_eq!(HistoryState::Ready.with_play(), HistoryState::Ready);
    }

    #[test]
    fn another_occurrence_of_the_same_song_is_a_new_play() {
        let start = Instant::now();
        let mut listen = Listen::new(key("first"), Track::default(), None, start);
        let later = start + Duration::from_secs(100);

        assert!(!listen.resume(&key("second"), later));
        assert_eq!(listen.played(later), Duration::from_secs(100));

        let fresh = Listen::new(key("second"), Track::default(), None, later);
        assert_eq!(fresh.played(later), Duration::ZERO);
    }

    #[test]
    fn a_pause_and_a_stalled_seek_leave_time_out_of_the_same_play() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut listen = Listen::new(key("first"), Track::default(), None, start);

        listen.listening(false, at(30));
        assert!(listen.resume(&key("first"), at(90)));
        // the sound stalls behind a seek and picks up again once it lands
        listen.listening(false, at(100));
        listen.listening(true, at(160));

        assert_eq!(listen.played(at(170)), Duration::from_secs(50));
    }

    #[test]
    fn a_bare_play_takes_its_name_once_and_keeps_its_start() {
        let start = Instant::now();
        let mut listen = Listen::new(key("first"), Track::default(), None, start);
        let added_at = listen.track.added_at;
        let named = |name: &str| Track {
            name: name.to_owned(),
            ..Track::default()
        };

        listen.name(&named("Song"));
        listen.name(&named("Another"));

        assert_eq!(listen.track.name, "Song");
        assert_eq!(listen.track.added_at, added_at);
    }

    #[test]
    fn a_preview_in_the_middle_of_a_play_adds_neither_a_play_nor_its_time() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut listen = Listen::new(key("first"), Track::default(), None, start);

        // the preview is told to no one, so the play only sees its own track stop sounding
        listen.listening(false, at(40));
        // the track put back plays on as the same play, never a new one
        assert!(listen.resume(&key("first"), at(70)));

        assert_eq!(listen.played(at(80)), Duration::from_secs(50));
        assert!(!listen.recorded);
    }
}
