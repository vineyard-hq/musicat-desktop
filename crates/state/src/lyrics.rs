use std::cell::Cell;
use std::collections::VecDeque;
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{App, Context, Entity, Task};
use logic::lyrics::{
    Gathered, PATIENCE, allowed, gather_with_revision, ordered_with_romanizer, sole,
};
use lyrics::romanize::{Romanizer, Scripts};
use lyrics::{LOCAL, Selection};
use music::lyrics_wire::{ONLINE, Request, Revision, SOURCES};
use music::{LyricsHit, LyricsProvider, LyricsQuery, Track, TrackId, TrackKey, WritingSystem};

use crate::downloads::LyricsOwner;
use crate::sheets::{self, Online, Sheets, Target, Unsaved};
use crate::{
    AppSettings, Downloads, DownloadsChanged, Io, Network, Playback, Queue, QueuePosition, Session,
    SessionEvent, join,
};

mod approval;
mod refresh;
mod report;
mod sync;
mod timing;

pub use report::ReportState;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LyricsState {
    Idle,
    Loading,
    Ready,
    Instrumental,
    Missing,
    Failed(String),
}

const SAVE_DELAY: Duration = Duration::from_millis(800);

/// Recheck even excellent sheets on a later play so new timing and credits can reach guests.
const EXCELLENT_RECHECK: Duration = Duration::from_secs(6 * 60 * 60);
/// Revisit an instrumental sooner. Any newly found lyrics wait until the next play.
const INSTRUMENTAL_RECHECK: Duration = Duration::from_secs(15 * 60);
/// Leave a margin over the worker's minute cooldown for delivery and clock rounding.
const STALE_RETRY: Duration = Duration::from_secs(75);
/// Reuse a finished online prefetch for at most the worker's shortest lifetime, even
/// for a fallback or a confirmed miss. A recheck never inherits this grace period.
const PREFETCH_REUSE: Duration = Duration::from_secs(5 * 60);
/// If the worker still has no fresh publication, avoid a search on every repeat.
const STALE_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// How long to wait before each recheck of a track whose sole source is still looking, while
/// its lyrics are on screen. Musicat's queue runs every five minutes, so the waits reach a
/// little past one run and then stop.
const RECHECKS: [Duration; 8] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(60),
    Duration::from_secs(60),
    Duration::from_secs(60),
];
/// How long a recheck gives the lyrics to be drawn after asking for a redraw. Lyrics drawn in
/// that time are on screen; lyrics not drawn are behind a closed panel.
const SEEN_WAIT: Duration = Duration::from_millis(400);

/// How many tracks keep their answer in memory. The rest are read back from the cache database,
/// so this only has to cover the track playing, the next one and a few just played.
const RECENT: usize = 16;

/// A remote queue occurrence must not change when the local player starts a song.
#[derive(PartialEq, Eq)]
enum Play {
    Local(u64),
    Remote { device: String, uid: Option<String> },
}

/// The best offer belongs to the running lookup until it is adopted or canceled.
struct Ahead {
    id: TrackId,
    query: LyricsQuery,
    started: Instant,
    offer: Option<Offer>,
    task: Task<()>,
}

impl Ahead {
    /// Transfer the whole lookup and its remaining budget. A changed recording under the
    /// same id cancels the old lookup, while a skip to another id leaves it for the queue.
    fn take_for(
        slot: &mut Option<Self>,
        id: &TrackId,
        query: &LyricsQuery,
        now: Instant,
    ) -> (Option<Self>, Duration) {
        let ahead = slot
            .take_if(|ahead| ahead.id == *id)
            .filter(|ahead| ahead.query.asks_same(query));
        let elapsed = ahead
            .as_ref()
            .map_or(Duration::ZERO, |ahead| now.duration_since(ahead.started));
        (ahead, PATIENCE.saturating_sub(elapsed))
    }
}

/// What lyrics keep in step with besides playback: the downloads that own a permanent copy of
/// their songs' lyrics, the network that wakes background upkeep, and the runtime lookups use.
pub(crate) struct Upkeep {
    pub(crate) downloads: Entity<Downloads>,
    pub(crate) network: Entity<Network>,
    pub(crate) io: Io,
}

pub struct Lyrics {
    state: LyricsState,
    hits: Vec<LyricsHit>,
    /// Whether the sheet on screen stays for the rest of this play. The first sheet shown is
    /// never replaced by a later answer, a pause or a seek; better answers wait for the next play.
    locked: bool,
    /// Whether the followed track's cold lookup has run past [`PATIENCE`], so the best sheet it
    /// has shows as soon as there is one.
    due: bool,
    /// Marks the lookup due once [`PATIENCE`] has passed.
    deadline: Option<Task<()>>,
    /// The latest ranking of the lookup for the followed track, weighed by [`Self::decide`].
    offer: Option<(TrackId, Offer)>,
    revision: u64,
    play: Play,
    /// How many plays have been taken up, which tells a new play of the followed song from a
    /// change to its lyrics inside one.
    plays: u64,
    following: Option<TrackId>,
    timing: timing::Timing,
    report: Option<report::Submission>,
    approvals: approval::Checks,
    following_query: Option<LyricsQuery>,
    /// The query the followed track's lookup was started with. Unlike `following_query`, it
    /// stays put when playback learns the length, so a repeat only reuses a lookup that searched
    /// for what the new play asks.
    searched: Option<LyricsQuery>,
    /// The followed track while its lyrics wait to be asked for. A track with a sole source is
    /// only asked about once its lyrics are on screen, since the service behind that source may
    /// act on being asked.
    waiting: Option<Track>,
    /// The track with a sole source whose lyrics the listener has had on screen, and so the one
    /// such track that is looked up while it stays the followed one.
    wanted: Option<TrackId>,
    /// The next recheck of the followed track while its sole source is still looking, and how
    /// many have been made. Following another track drops both.
    recheck: Option<Task<()>>,
    rechecks: usize,
    /// When the lyrics were last drawn, which is how a recheck tells an open panel from a
    /// closed one.
    seen: Cell<Option<Instant>>,
    /// The answers looked at most recently, newest first.
    recent: VecDeque<(TrackId, Found)>,
    store: Sheets,
    /// Answers found since the last save, written together once lookups go quiet.
    unsaved: Vec<Unsaved>,
    providers: Vec<Arc<dyn LyricsProvider>>,
    /// Whether lyrics are on at all. While off, nothing is looked up and the sheet stays empty.
    enabled: bool,
    /// The lookup permissions last applied, so changing either restarts the current sheet.
    local_online: bool,
    offline: bool,
    /// The writing systems the listener reads romanized. Sheets are romanized in these when they
    /// are ranked for the screen, and turning one on romanizes the sheets on screen again.
    scripts: Scripts,
    playback: Entity<Playback>,
    queue: Entity<Queue>,
    session: Entity<Session>,
    settings: Entity<AppSettings>,
    /// Downloaded songs keep their lyrics here, apart from the disposable cache.
    downloads: Entity<Downloads>,
    /// Background revalidation and backfill, which every foreground lookup preempts.
    sync: sync::Maintenance,
    io: Io,
    task: Option<Task<()>>,
    ahead: Option<Ahead>,
    /// Rankings being made off the main thread for answers held in memory, by track and stamp.
    preparing: Vec<(TrackId, u64, Task<()>)>,
    romanizing: Option<Task<()>>,
    /// The stamp last given to an answer held in memory, which tells a ranking made ahead of it
    /// apart from one of an answer it replaced.
    stamp: u64,
    save: Option<Task<()>>,
    /// Completion of the last batch sent to SQLite, independent of the debounce timer.
    written: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Moves the old lyrics.json into the cache database, once.
    _migration: Task<()>,
}

impl Lyrics {
    pub(crate) fn new(
        playback: Entity<Playback>,
        queue: Entity<Queue>,
        session: Entity<Session>,
        settings: Entity<AppSettings>,
        providers: Vec<Arc<dyn LyricsProvider>>,
        upkeep: Upkeep,
        cx: &mut Context<Self>,
    ) -> Self {
        let Upkeep {
            downloads,
            network,
            io,
        } = upkeep;
        cx.observe(&playback, |this, _, cx| {
            this.follow(cx);
            this.prefetch(cx);
        })
        .detach();
        // a lookup ahead that waited on the current track's is started on a later tick
        let ticks = playback.read(cx).ticks().clone();
        cx.observe(&ticks, |this, _, cx| {
            this.follow(cx);
            this.prefetch(cx);
        })
        .detach();
        cx.observe(&queue, |this, _, cx| {
            // Advancing the queue can notify us before the playback observer. Give the
            // new play first claim on its lookup before replacing it with the next one.
            this.follow(cx);
            this.prefetch(cx);
        })
        .detach();
        // Sign-out can wait for disk cleanup before it emits SignedOut, even when
        // playback is paused. Cancel pending evidence and uploads immediately.
        cx.observe(&session, |this, session, cx| {
            if session.read(cx).signing_out() {
                this.close_report(cx);
                this.cancel_approval(cx);
            }
        })
        .detach();
        cx.subscribe(&session, |this, _, event, cx| {
            this.close_report(cx);
            match event {
                SessionEvent::LocalChanged => {
                    this.recent.retain(|(id, _)| !id.is_local());
                    this.ahead = None;
                    if !this.locked && this.following.as_ref().is_some_and(TrackId::is_local) {
                        this.forget(cx);
                        this.follow(cx);
                    }
                }
                SessionEvent::SignedOut => {
                    // Nothing held for the account outlives it, and no lookup it started
                    // lands afterwards.
                    this.approvals = approval::Checks::default();
                    this.recent.clear();
                    this.task = None;
                    this.ahead = None;
                    this.preparing.clear();
                    this.forget(cx);
                }
                SessionEvent::WentOffline => this.cancel_approval(cx),
                SessionEvent::SignedIn | SessionEvent::Reconnected => {}
            }
            let reconnect = match event {
                SessionEvent::Reconnected => Some(true),
                SessionEvent::SignedOut => Some(false),
                _ => None,
            };
            this.restore_timing(cx);
            this.restart_sync(reconnect, cx);
        })
        .detach();
        // A download restored after the followed track came up empty offline brings its copy.
        cx.subscribe(&downloads, |this, _, _: &DownloadsChanged, cx| {
            if this.offline_now(cx) {
                this.retry_missing(false, cx);
            }
        })
        .detach();
        cx.observe(&settings, |this, settings, cx| {
            let settings = settings.read(cx);
            let on = settings.lyrics_enabled();
            let local_online = settings.lyrics_for_local_files();
            let offline = settings.offline_mode();
            let scripts = scripts_of(settings);
            let turned_on = !this.scripts.covers(scripts);
            this.scripts = scripts;
            if on == this.enabled && local_online == this.local_online && offline == this.offline {
                if turned_on {
                    this.reromanize(cx);
                }
                return;
            }
            this.enabled = on;
            let reconnect = this.offline && !offline;
            if reconnect || (!this.local_online && local_online) {
                this.recent.retain(|(_, found)| {
                    !found.hits.is_empty()
                        || !found.fallback.is_empty()
                        || !found.answered.is_empty()
                });
            }
            this.local_online = local_online;
            this.offline = offline;
            this.cancel_approval(cx);
            this.close_report(cx);
            this.task = None;
            this.ahead = None;
            this.preparing.clear();
            this.restart_sync(reconnect.then_some(true), cx);
            if on && this.locked {
                if turned_on {
                    this.reromanize(cx);
                }
                return;
            }
            this.forget(cx);
            this.follow(cx);
        })
        .detach();
        let enabled = settings.read(cx).lyrics_enabled();
        let scripts = scripts_of(settings.read(cx));
        let store = Sheets::new(storage::Cache::standard());
        let moving = store.clone();
        let migration = cx
            .background_executor()
            .spawn(async move { moving.migrate() });
        let sync = sync::Maintenance::new(&downloads, &network, cx);
        Self {
            state: LyricsState::Idle,
            hits: Vec::new(),
            locked: false,
            due: false,
            deadline: None,
            offer: None,
            revision: 0,
            play: Play::Local(0),
            plays: 0,
            following: None,
            timing: timing::Timing::default(),
            report: None,
            approvals: approval::Checks::default(),
            following_query: None,
            searched: None,
            waiting: None,
            wanted: None,
            recheck: None,
            rechecks: 0,
            seen: Cell::new(None),
            recent: VecDeque::new(),
            store,
            unsaved: Vec::new(),
            providers,
            enabled,
            local_online: settings.read(cx).lyrics_for_local_files(),
            offline: settings.read(cx).offline_mode(),
            scripts,
            playback,
            queue,
            session,
            settings,
            downloads,
            sync,
            io,
            task: None,
            ahead: None,
            preparing: Vec::new(),
            romanizing: None,
            stamp: 0,
            save: None,
            written: None,
            _migration: migration,
        }
    }

    pub fn state(&self) -> &LyricsState {
        &self.state
    }

    pub fn following(&self) -> Option<&TrackId> {
        self.following.as_ref()
    }

    pub fn hits(&self) -> &[LyricsHit] {
        &self.hits
    }

    /// The sheet on screen, the first of the ranked hits.
    pub fn current(&self) -> Option<&LyricsHit> {
        self.hits.first()
    }

    /// Looks up the lyrics for a song without changing the sheet the player follows.
    pub(crate) fn for_song(
        &mut self,
        id: &TrackId,
        track: &Track,
        cx: &mut Context<Self>,
    ) -> Task<Result<music::Lyrics, LyricsState>> {
        let query = self.query(track, id, cx);
        if self.following.as_ref() == Some(id)
            && self
                .following_query
                .as_ref()
                .is_some_and(|following| following.asks_same(&query))
            && self.state == LyricsState::Ready
            && let Some(hit) = self.current()
        {
            return Task::ready(Ok(hit.lyrics.clone()));
        }
        self.preempt(cx);
        // Dropped with the task, so a canceled Copy stops holding background upkeep back.
        let copying = self.sync.copying();
        let epoch = self.session.read(cx).streaming_epoch();
        // The download that owns a permanent copy now, before anything is read or asked.
        let owner = self.lookup_owner(id, track, cx);

        let scripts = scripts_of(self.settings.read(cx));
        let cached = match self.recent.iter().find(|(held, _)| held == id) {
            // The song may have been downloaded since the last lookup.
            Some((_, found)) => Task::ready(Answer {
                found: Some(found.clone()),
                durable: owner.is_none(),
                unread: false,
            }),
            None => self.stored(id, track, owner.clone(), cx),
        };
        let io = self.io.clone();
        let key = self.key(id, track, cx);

        let id = id.clone();
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let _copying = copying;
            let Answer {
                found: cached,
                durable,
                unread,
            } = cached.await;
            let cached = cached.unwrap_or_default();
            // Permission can change during the disk read. Choose and start the search
            // on the foreground executor, in the same turn as the settings check.
            let ((enabled, asked), available) = this
                .update(cx, |this, cx| {
                    let session = this.session.read(cx);
                    if session.streaming_epoch() != epoch
                        || session.signing_out()
                        || (durable
                            && owner
                                .as_ref()
                                .is_some_and(|o| !this.downloads.read(cx).lyrics_current(o)))
                    {
                        return Err(LyricsState::Idle);
                    }
                    Ok((this.sources(&id, cx), this.can_recover(&id, &cached)))
                })
                .map_err(|_| LyricsState::Idle)??;
            // An explicit request may recover a sheet that a stale replay left without one, once
            // the replay's cooldown has passed. A lookup ahead never does.
            let recovering = available && cached.recovers(&query, &enabled);
            let keeping = recovering || (available && owner.is_some());
            let providers = cached.pending(asked, &query, &enabled, recovering, sheets::now());
            if providers.is_empty()
                && !durable
                && !unread
                && let Some(owner) = &owner
            {
                // Nothing new is asked, but a download still gets what is held for it.
                this.update(cx, |this, cx| this.save_offline(owner, &query, &cached, cx))
                    .ok();
            }
            let prior = cached.prior(&query, &providers);
            let lookup = (!providers.is_empty()).then(|| {
                let (sender, incoming) = tokio::sync::mpsc::unbounded_channel();
                let search = query.clone();
                let worker = io.spawn(async move {
                    gather_with_revision(providers, search, sender, prior).await
                });
                (worker, incoming)
            });
            let asked_about = query.clone();
            let (result, cached, recovered) = background
                .spawn(async move {
                    let mut hits = Batch::new(
                        &query,
                        cached.held(&enabled),
                        cached.confirmed(&query, &enabled),
                    );
                    let mut gathered = None;
                    if let Some((worker, mut incoming)) = lookup {
                        while let Some((_, found)) = incoming.recv().await {
                            hits.add(&query, found);
                        }
                        match join(worker).await {
                            Ok(answer) => gathered = Some(answer),
                            Err(error) => {
                                return (Err(LyricsState::Failed(error.to_string())), cached, None);
                            }
                        }
                    }
                    // a source still looking has not failed, it has nothing yet
                    let all_failed = gathered.as_ref().is_some_and(|gathered| {
                        gathered.answered.is_empty() && gathered.pending.is_empty()
                    });
                    if all_failed {
                        hits.display = cached.held(&enabled);
                    }
                    // Keep a recovery or the first good answer for a download. A second
                    // request inside the stale cooldown still asks nobody.
                    let mut cached = cached;
                    let recovered = gathered.filter(|_| keeping && !all_failed).map(|gathered| {
                        let adoption = gathered.revision.clone().map(|revision| {
                            cached.restrict(&query);
                            weigh(&query, cached.revision.as_ref(), &cached.hits, revision)
                        });
                        Recovered {
                            hits: hits.saved().to_vec(),
                            gathered,
                            adoption,
                        }
                    });

                    let hits = hits.display;
                    let instrumental = lyrics::instrumental(&query, &hits);
                    let mut romanizer = Romanizer::new(scripts);
                    let ranked = rank(&query, hits, &mut romanizer);
                    let state = state_for(&ranked, instrumental);
                    let result = match all_failed && state == LyricsState::Missing {
                        true => Err(LyricsState::Failed(
                            "all lyrics providers failed".to_owned(),
                        )),
                        false => ranked.into_iter().next().map(|hit| hit.lyrics).ok_or(state),
                    };
                    (result, cached, recovered)
                })
                .await;
            if durable
                && let Some(owner) = &owner
                && !this
                    .update(cx, |this, cx| this.downloads.read(cx).lyrics_current(owner))
                    .unwrap_or(false)
            {
                return Err(LyricsState::Idle);
            }
            if let Some(recovered) = recovered {
                this.update(cx, |this, cx| {
                    if this.session.read(cx).streaming_epoch() != epoch
                        || this.owner(&id, cx) != owner
                    {
                        return;
                    }
                    let held = Keeping {
                        key,
                        owner: owner.as_ref(),
                        durable,
                        unread,
                    };
                    this.recover(id, held, &asked_about, cached, recovered, cx)
                })
                .ok();
            }
            result
        })
    }

    /// Playback owns its lookup and any answer it published after Copy started.
    fn can_recover(&self, id: &TrackId, cached: &Found) -> bool {
        let held = self.recent.iter().find(|(held, _)| held == id);
        let busy = self.following.as_ref() == Some(id) && self.task.is_some();
        !busy && !self.looking_ahead(id) && cached.stamp == held.map_or(0, |(_, found)| found.stamp)
    }

    /// Keep a recovered sheet for the next play only if the answer is still current.
    fn recover(
        &mut self,
        id: TrackId,
        held: Keeping,
        query: &LyricsQuery,
        cached: Found,
        recovered: Recovered,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.read(cx).lyrics_enabled()
            || self.offline_now(cx)
            || !self.online(&id, cx)
            || !self.can_recover(&id, &cached)
        {
            return;
        }
        let mut saved = cached;
        let current = self.following.as_ref() == Some(&id);
        let collected = saved.collect(query, &recovered.hits, recovered.gathered, current);
        let adopted = recovered
            .adoption
            .is_some_and(|adoption| saved.adopt(query, adoption, sheets::now()));
        self.retain(&id, held, query, &saved, collected || adopted, cx);
        self.hold(id.clone(), saved);
        if !self.reads_file(&id) {
            self.prepare(&id, query, cx);
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Counts the plays taken up so far. The revision also moves when the lyrics of the play
    /// going on are replaced, and only this tells that a song started again.
    pub fn play(&self) -> u64 {
        self.plays
    }

    /// Follows `play` from here on, counting it when it is not the one already followed.
    fn take_up(&mut self, play: Play) {
        self.plays = plays_after(self.plays, &self.play, &play);
        self.play = play;
    }

    pub fn active_line(&self, cx: &Context<Self>) -> Option<usize> {
        let music::Lyrics::Synced { lines } = &self.current()?.lyrics else {
            return None;
        };
        let playback = self.playback.read(cx);
        let position = self.sheet_time(playback.shown_time(cx).0)?;
        lyrics::active(lines, position)
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        if !self.enabled {
            return self.forget(cx);
        }
        // A reload keeps the lyrics locked but can open a different encoding.
        if self.report_state().is_some() {
            self.check_report(cx);
        }
        // playback ticks twice a second, almost always with the same track
        let playback = self.playback.read(cx);
        let play = match playback.steered(cx) {
            Some(remote) => Play::Remote {
                device: remote.device.id,
                uid: remote.state.track.as_ref().map(|track| track.uid.clone()),
            },
            None => Play::Local(playback.lyrics_play_id()),
        };
        if matches!(play, Play::Local(_)) && self.play == play && self.still_following(cx) {
            return;
        }
        let shown = self.playback.read(cx).shown_track(cx);
        let Some(track) = shown.as_ref() else {
            return self.forget(cx);
        };
        let Some(id) = track.id.as_ref().filter(|id| !id.is_station()) else {
            return self.forget(cx);
        };
        let query = self.query(track, id, cx);
        if self.following.as_ref() == Some(id)
            && let Some(previous) = &self.following_query
        {
            if previous.asks_same(&query) {
                if self.play == play {
                    return;
                }
                // Repeating the same recording can reuse the unfinished search. Settings
                // changes cancel it separately, before a change of permission can reach here.
                if self.task.is_some()
                    && !self.approvals.authoritative
                    && !self.approvals.waiting()
                    && !query
                        .id_for(music::YOUTUBE)
                        .is_some_and(|video| self.approvals.known(report::asset(video)))
                    && reuses(self.searched.as_ref(), &query, self.reads_file(id))
                {
                    self.close_report(cx);
                    self.take_up(play);
                    self.check_approval(cx);
                    if self.locked
                        && self
                            .offer
                            .as_ref()
                            .is_some_and(|(_, o)| o.verdict(true) == Verdict::Show)
                    {
                        self.locked = false;
                        self.due = true;
                        self.decide(cx);
                    }
                    return;
                }
            } else {
                // a sheet on screen stays for the rest of the play when only the length was learned
                if self.play == play && self.locked && same_song(previous, &query) {
                    self.following_query = Some(query);
                    return;
                }
                self.recent.retain(|(held, _)| held != id);
            }
        }
        self.close_report(cx);
        self.take_up(play);
        self.task = None;
        self.following_query = Some(query);
        let (track, id) = (track.clone(), id.to_owned());
        self.following = Some(id.clone());
        self.restore_timing(cx);
        self.revision = self.revision.wrapping_add(1);
        self.recheck = None;
        self.rechecks = 0;
        self.locked = false;
        self.due = false;
        self.deadline = None;
        self.offer = None;
        self.check_approval(cx);

        let query = self.query(&track, &id, cx);
        self.waiting = None;
        if self.wanted.as_ref() != Some(&id) {
            self.wanted = None;
            if sole(&self.providers, query.track.as_ref()).is_some() {
                self.task = None;
                self.hits.clear();
                self.state = LyricsState::Idle;
                self.waiting = Some(track);
                cx.notify();
                return;
            }
        }
        self.start(id, track, &query, cx);
    }

    /// Whether the followed track's lyrics wait for [`Self::ask`], which whatever draws the
    /// lyrics calls as it draws them.
    pub fn waits(&self) -> bool {
        self.waiting.is_some()
    }

    /// Notes that the lyrics are being drawn now. Whatever draws them calls this on every draw,
    /// which keeps a recheck going only while they are on screen.
    pub fn seen(&self) {
        self.seen.set(Some(Instant::now()));
    }

    /// Waits and then looks the followed track up again, for a track whose sole source is still
    /// looking. It stops once the waits run out, once another track is followed, and once the
    /// lyrics are no longer drawn, when the track waits again for its lyrics to be on screen.
    fn pend(&mut self, id: TrackId, track: Track, cx: &mut Context<Self>) {
        let Some(wait) = RECHECKS.get(self.rechecks).copied() else {
            log::debug!(
                "lyrics: {} is still pending after every recheck, stopping",
                track.name
            );
            self.state = LyricsState::Missing;
            cx.notify();
            return;
        };
        self.rechecks += 1;
        self.state = LyricsState::Loading;
        cx.notify();
        self.recheck = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let asked = Instant::now();
            // whatever shows the lyrics redraws as they change, and only while it is on screen
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                return;
            }
            cx.background_executor().timer(SEEN_WAIT).await;
            this.update(cx, |this, cx| {
                this.recheck = None;
                if this.following.as_ref() != Some(&id) || this.wanted.as_ref() != Some(&id) {
                    return;
                }
                if this.seen.get().is_none_or(|seen| seen < asked) {
                    log::debug!("lyrics: track is off screen, rechecks stop");
                    this.wanted = None;
                    this.waiting = Some(track);
                    this.rechecks = 0;
                    this.state = LyricsState::Idle;
                    cx.notify();
                    return;
                }
                log::debug!("lyrics: rechecking track ({})", this.rechecks);
                let query = this.query(&track, &id, cx);
                this.load(id, track, &query, cx);
            })
            .ok();
        }));
    }

    /// Looks up the followed track's lyrics once they are on screen, for a track that waited
    /// for that. The track stays asked for until another one is followed.
    pub fn ask(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.waiting.take() else {
            return;
        };
        let Some(id) = self.following.clone() else {
            return;
        };
        self.wanted = Some(id.clone());
        let query = self.query(&track, &id, cx);
        self.start(id, track, &query, cx);
    }

    /// Shows what is held for the followed track when that covers every source, and looks it
    /// up otherwise.
    fn start(&mut self, id: TrackId, track: Track, query: &LyricsQuery, cx: &mut Context<Self>) {
        self.searched = Some(query.clone());
        // A file's own lyrics are never cached, so an edit to its tags shows on the next play.
        let shown = self.shown_sources(query.track.as_ref());
        if !self.reads_file(&id)
            && let Some(found) = self.recall(&id)
            && found.usable(query, &shown)
        {
            // A source that has not answered, such as one that failed last time, or an answer
            // short of the best kind, is asked again behind the held answer.
            let refresh = !found
                .pending(self.sources(&id, cx).1, query, &shown, true, sheets::now())
                .is_empty();
            if refresh {
                self.load(id, track, query, cx);
                // The lookup may still be ranking the held batch. Keep its task and
                // any better offer already adopted, but don't delay a prepared sheet.
                if !self.locked
                    && let Some(ready) = &found.shown
                    && ready.ranking.ranks_like(&self.ranking(query.clone()))
                {
                    self.lock(
                        ready.hits.clone(),
                        ready.instrumental,
                        ready.ranking.scripts,
                        cx,
                    );
                }
                return;
            }
            if self.looking_ahead(&id) {
                self.ahead = None;
            }
            return self.show(&id, &found, query, false, cx);
        }
        self.load(id, track, query, cx);
    }

    /// Checks the local track without cloning it. For a remote device [`Self::follow`]
    /// compares its snapshot instead.
    fn still_following(&self, cx: &App) -> bool {
        let (Some(following), Some(query)) =
            (self.following.as_ref(), self.following_query.as_ref())
        else {
            return false;
        };
        let playback = self.playback.read(cx);
        let Some(track) = playback.track() else {
            return false;
        };
        track
            .id
            .as_ref()
            .is_some_and(|id| !id.is_station() && *id == *following)
            && asks(
                query,
                track,
                self.session.read(cx).track_slug(following),
                following,
            )
    }

    /// Puts the held answer on screen as ranked for the current settings. Without that ranking
    /// it ranks one off the main thread and keeps a ranking of the same sources up meanwhile.
    fn show(
        &mut self,
        id: &TrackId,
        found: &Found,
        query: &LyricsQuery,
        awaiting_owner: bool,
        cx: &mut Context<Self>,
    ) {
        if self.approvals.authoritative {
            self.prefetch(cx);
            return;
        }
        let ranking = self.ranking(query.clone());
        if let Some(shown) = found.shown.as_ref().filter(|shown| {
            shown.ranking.query.asks_same(&ranking.query)
                && shown.ranking.enabled == ranking.enabled
        }) {
            if shown.ranking.ranks_like(&ranking) {
                log::debug!("lyrics: showing the answer ranked ahead");
                return self.put(shown, awaiting_owner, cx);
            }
            // the same sources ranked for other scripts put the same sheet first
            self.lock(
                shown.hits.clone(),
                shown.instrumental,
                shown.ranking.scripts,
                cx,
            );
        } else {
            self.hits.clear();
            self.state = LyricsState::Loading;
            cx.notify();
        }
        let (hits, stamp, id) = (found.held(&ranking.enabled), found.stamp, id.to_owned());
        self.task = Some(cx.spawn(async move |this, cx| {
            let shown = cx
                .background_executor()
                .spawn(async move { Arc::new(ranking.show(&hits)) })
                .await;
            this.update(cx, |this, cx| {
                this.remember(&id, stamp, shown.clone());
                if this.finished(&id) {
                    this.put(&shown, awaiting_owner, cx);
                }
            })
            .ok();
        }));
    }

    /// Puts a held answer's ranking on screen, unless another sheet is already up for this play.
    /// The same sheet ranked again, say romanized for more scripts, still takes its place.
    fn put(&mut self, shown: &Shown, awaiting_owner: bool, cx: &mut Context<Self>) {
        self.task = None;
        let same_sheet = match (self.hits.first(), shown.hits.first()) {
            (Some(now), Some(then)) => same(now, then),
            (None, None) => true,
            _ => false,
        };
        if !self.locked || same_sheet {
            self.lock(
                shown.hits.clone(),
                shown.instrumental,
                shown.ranking.scripts,
                cx,
            );
        }
        if awaiting_owner && !self.locked {
            // The download list can finish restoring while we rank an empty cache entry.
            self.retry_missing(false, cx);
        }
        self.prefetch(cx);
    }

    /// Puts `ranked` on screen for the rest of this play.
    fn lock(
        &mut self,
        ranked: Vec<LyricsHit>,
        instrumental: bool,
        romanized: Scripts,
        cx: &mut Context<Self>,
    ) {
        if self.approvals.waiting() {
            self.approvals.fallback = Some((ranked, instrumental, romanized));
            self.hits.clear();
            self.state = LyricsState::Loading;
            cx.notify();
            return;
        }
        // A miss can be retried after restore or reconnect. Only a sheet or a confirmed
        // instrumental belongs to the play.
        self.locked = !ranked.is_empty() || instrumental;
        self.deadline = None;
        let before = self.current().map(|hit| hit.lyrics.clone());
        self.hits = ranked;
        if before.as_ref() != self.current().map(|hit| &hit.lyrics) {
            self.revision = self.revision.wrapping_add(1);
        }
        self.state = state_for(&self.hits, instrumental);
        cx.notify();
        self.catch_up(romanized, cx);
    }

    /// Takes the latest ranking of the lookup for `id`: the followed track's is weighed for the
    /// screen, and the lookup ahead's is kept until its track is followed.
    fn offered(&mut self, id: &TrackId, offer: Offer, cx: &mut Context<Self>) {
        if self.following.as_ref() == Some(id) {
            let done = offer.done;
            self.offer = Some((id.clone(), offer));
            self.decide(cx);
            if done {
                cx.notify();
                self.prefetch(cx);
            }
        } else if let Some(ahead) = &mut self.ahead
            && ahead.id == *id
        {
            ahead.offer = Some(offer);
        }
    }

    /// Shows the followed track's latest ranking once it may go up, unless a sheet already is.
    fn decide(&mut self, cx: &mut Context<Self>) {
        if self.locked {
            return;
        }
        let Some((id, offer)) = self.offer.as_ref() else {
            return;
        };
        if self.following.as_ref() != Some(id) {
            return;
        }
        match offer.verdict(self.due) {
            Verdict::Wait => {}
            Verdict::Show => {
                log::debug!("lyrics: showing the best answer for this play");
                let (ranked, instrumental, scripts) =
                    (offer.ranked.clone(), offer.instrumental, offer.scripts);
                self.lock(ranked, instrumental, scripts, cx);
                self.prefetch(cx);
            }
            Verdict::Nothing if self.approvals.waiting() => {
                if self.approvals.fallback.is_none() {
                    self.lock(Vec::new(), false, Scripts::NONE, cx);
                }
            }
            Verdict::Nothing => {
                self.deadline = None;
                self.state = LyricsState::Missing;
                cx.notify();
            }
        }
    }

    /// Marks the cold lookup for `id` due once [`PATIENCE`] has passed, so it shows the best
    /// sheet it has even while sources are still answering.
    fn wait(&self, id: TrackId, remaining: Duration, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(remaining).await;
            this.update(cx, |this, cx| {
                if this.following.as_ref() != Some(&id) {
                    return;
                }
                this.due = true;
                this.decide(cx);
                this.prefetch(cx);
            })
            .ok();
        })
    }

    /// Ranks the answer held for `id` off the main thread and keeps the ranking with it, so the
    /// track shows its lyrics the moment it starts, whether it comes up next or is played again.
    fn prepare(&mut self, id: &TrackId, query: &LyricsQuery, cx: &mut Context<Self>) {
        let ranking = self.ranking(query.clone());
        let Some((_, found)) = self.recent.iter().find(|(held, _)| held == id) else {
            return;
        };
        let stamp = found.stamp;
        let ranked = found
            .shown
            .as_ref()
            .is_some_and(|shown| shown.ranking.ranks_like(&ranking));
        let ranking_now = self
            .preparing
            .iter()
            .any(|(held, at, _)| held == id && *at == stamp);
        if ranked || ranking_now {
            return;
        }
        let (hits, key) = (found.held(&ranking.enabled), id.to_owned());
        let task = cx.spawn(async move |this, cx| {
            let shown = cx
                .background_executor()
                .spawn(async move { Arc::new(ranking.show(&hits)) })
                .await;
            this.update(cx, |this, _| {
                this.preparing
                    .retain(|(held, at, _)| *held != key || *at != stamp);
                this.remember(&key, stamp, shown);
            })
            .ok();
        });
        self.preparing.push((id.to_owned(), stamp, task));
    }

    /// Keeps a ranking with the answer held for `id`, unless another answer took its place.
    fn remember(&mut self, id: &TrackId, stamp: u64, shown: Arc<Shown>) {
        if let Some((_, found)) = self
            .recent
            .iter_mut()
            .find(|(held, found)| held == id && found.stamp == stamp)
        {
            found.shown = Some(shown);
        }
    }

    /// What a ranking for the screen is made with now, for `query`: the settings this entity
    /// follows, which its settings observer keeps current.
    fn ranking(&self, query: LyricsQuery) -> Ranking {
        Ranking {
            enabled: self.shown_sources(query.track.as_ref()),
            query,
            scripts: self.scripts,
        }
    }

    /// Whether `ranking` is what [`Self::ranking`] makes now for `track` under `id`, compared
    /// field by field instead of built.
    fn ranks_now(&self, ranking: &Ranking, track: &Track, id: &TrackId, cx: &App) -> bool {
        ranking.enabled == self.shown_sources(ranking.query.track.as_ref())
            && ranking.scripts == self.scripts
            && asks(
                &ranking.query,
                track,
                self.session.read(cx).track_slug(id),
                id,
            )
    }

    /// Romanizes the sheets on screen again when they were ranked for fewer scripts than the
    /// listener reads now, which happens when one is turned on while they are ranked.
    fn catch_up(&mut self, romanized: Scripts, cx: &mut Context<Self>) {
        if !romanized.covers(self.scripts) {
            self.reromanize(cx);
        }
    }

    /// Romanizes the current sheets in the background. Applies the result only when the same
    /// sheets are still on screen and at least one gained a romanization.
    fn reromanize(&mut self, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            return;
        }
        let shown = self.hits.clone();
        let mut hits = shown.clone();
        let scripts = self.scripts;
        self.romanizing = Some(cx.spawn(async move |this, cx| {
            let hits = cx
                .background_executor()
                .spawn(async move {
                    Romanizer::new(scripts).hits(&mut hits);
                    hits
                })
                .await;
            this.update(cx, |this, cx| {
                let current = this.hits.len() == shown.len()
                    && this
                        .hits
                        .iter()
                        .zip(&shown)
                        .all(|(now, then)| unchanged(&now.lyrics, &then.lyrics));
                // a script turned on that no sheet on screen is written in changes nothing, and
                // must not put the sheet up again
                let fresh = hits
                    .iter()
                    .zip(&shown)
                    .any(|(romanized, then)| !unchanged(&romanized.lyrics, &then.lyrics));
                if !current || !fresh {
                    return;
                }
                for (now, romanized) in this.hits.iter_mut().zip(hits) {
                    now.lyrics = romanized.lyrics;
                }
                this.revision = this.revision.wrapping_add(1);
                cx.notify();
            })
            .ok();
        }));
    }

    /// The answer held in memory for `id`, which becomes the most recently used.
    fn recall(&mut self, id: &TrackId) -> Option<Found> {
        let index = self.recent.iter().position(|(held, _)| held == id)?;
        let entry = self.recent.remove(index)?;
        let found = entry.1.clone();
        self.recent.push_front(entry);
        Some(found)
    }

    fn recalls(&self, id: &TrackId) -> bool {
        self.recent.iter().any(|(held, _)| held == id)
    }

    /// Holds `found` in memory as the newest answer, letting the oldest go past `RECENT`, and
    /// returns the stamp it is held under.
    fn hold(&mut self, id: TrackId, mut found: Found) -> u64 {
        self.stamp += 1;
        found.stamp = self.stamp;
        self.recent.retain(|(held, _)| *held != id);
        self.recent.push_front((id, found));
        self.recent.truncate(RECENT);
        self.stamp
    }

    /// Reads the answer stored for `id` off the main thread, from the copy kept for `owner` and
    /// the disposable cache, and says whether the one chosen is already the permanent copy.
    fn stored(
        &self,
        id: &TrackId,
        track: &Track,
        owner: Option<LyricsOwner>,
        cx: &App,
    ) -> Task<Answer> {
        let key = self.key(id, track, cx);
        let known = self.known();
        let store = self.store.clone();
        let query = self.query(track, id, cx);
        // a local file is never downloaded, and its lyrics never leave the cache
        let owner = owner.filter(|_| !id.is_local());
        let target = self.target(id, &query, cx);
        cx.background_executor().spawn(async move {
            read_answer(
                &store,
                &key,
                owner.as_ref(),
                &query,
                &known,
                target,
                Reading::Foreground,
            )
        })
    }

    /// The cache key of a track from a provider, the part of [`Self::key`] every track has.
    /// Background upkeep keys its rows with it, so it never parses one out of an id.
    fn online_key(&self, id: &TrackId, cx: &App) -> String {
        match self.session.read(cx).track_slug(id) {
            Some(slug) => format!("{slug}:{id}:lyrics"),
            None => format!("{id}:lyrics"),
        }
    }

    /// One key per track. The stored answer covers every service that has replied, whichever
    /// are enabled now, and the selection is applied when it is shown. Services that replied
    /// empty are asked again while the stored answer holds nothing usable.
    fn key(&self, id: &TrackId, track: &Track, cx: &App) -> String {
        let key = self.online_key(id, cx);
        if !id.is_local() {
            return key;
        }
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        (&track.name, &track.artists, &track.album, track.duration).hash(&mut hash);
        format!("{key}:{:x}", hash.finish())
    }

    /// The providers a lookup for `id` may ask. The file's own lyrics are read only for a local
    /// file, and the services only when its metadata may go online.
    fn asked(&self, id: &TrackId, cx: &App) -> Vec<Arc<dyn LyricsProvider>> {
        if !self.settings.read(cx).lyrics_enabled() {
            return Vec::new();
        }
        let online = self.online(id, cx) && !self.offline_now(cx);
        let reads_file = self.reads_file(id);
        let asked = self
            .providers
            .iter()
            .filter(|provider| match provider.name() == LOCAL {
                true => reads_file,
                false => online,
            })
            .cloned()
            .collect();
        let only = sole(&self.providers, self.track_key(id, cx).as_ref());
        allowed(asked, only.as_deref(), |provider| provider.name())
    }

    /// The track `id` and the account it belongs to, when a signed-in provider keeps it.
    fn track_key(&self, id: &TrackId, cx: &App) -> Option<TrackKey> {
        let provider = self.session.read(cx).provider_for(id)?;
        // The current Musicat account plays the public YouTube catalog, so its ids are asked
        // about as YouTube's. The slug stays the account's, which `asks` compares.
        let kind = match provider.is_musicat_account() {
            true => music::YOUTUBE,
            false => provider.kind(),
        };
        Some(TrackKey {
            provider: provider.slug(),
            kind,
            id: id.to_string(),
        })
    }

    /// Every source a sheet can come from: the providers, and the services the online provider
    /// asks, whose sheets keep their own names.
    fn known(&self) -> Vec<&'static str> {
        let mut known: Vec<&'static str> = self
            .providers
            .iter()
            .map(|provider| provider.name())
            .collect();
        for source in SOURCES.iter().chain(music::lyrics_wire::OPTIONAL_SOURCES) {
            if !known.contains(source) {
                known.push(source);
            }
        }
        known
    }

    /// The sources whose sheets may be shown for `track`: all of them, or only the sources that
    /// alone answer for it.
    fn shown_sources(&self, track: Option<&TrackKey>) -> Vec<&'static str> {
        let only = sole(&self.providers, track);
        allowed(self.known(), only.as_deref(), |name| *name)
    }

    /// Sources whose cached sheets may be shown and sources this lookup may contact.
    fn sources(&self, id: &TrackId, cx: &App) -> (Vec<&'static str>, Vec<Arc<dyn LyricsProvider>>) {
        let enabled = self.shown_sources(self.track_key(id, cx).as_ref());
        (enabled, self.asked(id, cx))
    }

    /// Check both sides of an offline transition before starting a request.
    fn offline_now(&self, cx: &App) -> bool {
        self.settings.read(cx).offline_mode() || crate::Network::lost(cx)
    }

    fn query(&self, track: &Track, id: &TrackId, cx: &App) -> LyricsQuery {
        query_for(track, self.track_key(id, cx))
    }

    /// Whether the services may be asked about this track, which a local file only allows when
    /// the user lets its metadata go online.
    fn online(&self, id: &TrackId, cx: &App) -> bool {
        !id.is_local() || self.settings.read(cx).lyrics_for_local_files()
    }

    /// Whether the lookup reads the file's own lyrics, which only a local file has.
    fn reads_file(&self, id: &TrackId) -> bool {
        id.is_local()
    }

    /// Ends a lookup's bookkeeping; true when it was for the track on screen.
    fn finished(&mut self, id: &TrackId) -> bool {
        let current = self.following.as_ref() == Some(id);
        if current {
            self.task = None;
        }
        if self.looking_ahead(id) {
            self.ahead = None;
        }
        current
    }

    fn forget(&mut self, cx: &mut Context<Self>) {
        if self.following.is_none() {
            return;
        }
        self.task = None;
        self.following = None;
        self.approvals.restart(None);
        self.timing = timing::Timing::default();
        self.close_report(cx);
        self.following_query = None;
        self.searched = None;
        self.waiting = None;
        self.wanted = None;
        self.recheck = None;
        self.rechecks = 0;
        self.hits.clear();
        self.locked = false;
        self.due = false;
        self.deadline = None;
        self.offer = None;
        self.revision = self.revision.wrapping_add(1);
        self.state = LyricsState::Idle;
        cx.notify();
    }

    /// Looks the followed track up with nothing on screen. The lookup waits up to [`PATIENCE`]
    /// for a sheet no source can beat, including time already spent looking ahead.
    fn load(&mut self, id: TrackId, track: Track, query: &LyricsQuery, cx: &mut Context<Self>) {
        self.hits.clear();
        self.state = LyricsState::Loading;
        self.locked = false;
        let (ahead, remaining) = Ahead::take_for(&mut self.ahead, &id, query, Instant::now());
        self.searched = Some(match &ahead {
            Some(ahead) => ahead.query.clone(),
            None => query.clone(),
        });
        self.due = remaining.is_zero();
        self.deadline = (!self.due).then(|| self.wait(id.clone(), remaining, cx));
        cx.notify();

        if let Some(ahead) = ahead {
            self.task = Some(ahead.task);
            self.offer = ahead.offer.map(|offer| (id, offer));
            self.decide(cx);
            return;
        }
        self.offer = None;
        self.task = Some(self.fetch(id, track, cx));
    }

    fn looking_ahead(&self, id: &TrackId) -> bool {
        self.ahead.as_ref().is_some_and(|ahead| ahead.id == *id)
    }

    fn prefetch(&mut self, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let playback = self.playback.read(cx);
        let steered = playback.steered(cx);
        let remote;
        let next = match &steered {
            Some(device) if device.state.repeat == Some(crate::Repeat::One) => None,
            Some(_) => {
                remote = playback
                    .shown_queue(cx)
                    .track(QueuePosition::Upcoming(0), cx);
                remote.as_ref()
            }
            None => {
                // The cursor can move before the engine takes up the selected track.
                if let Some(ahead) = &self.ahead
                    && self
                        .queue
                        .read(cx)
                        .current()
                        .and_then(|track| track.id.as_ref())
                        == Some(&ahead.id)
                {
                    return;
                }
                playback.lyrics_upcoming(cx)
            }
        };
        let Some((track, id)) = next
            .and_then(|track| track.id.as_ref().map(|id| (track, id)))
            .filter(|(_, id)| !id.is_station() && self.following.as_ref() != Some(*id))
        else {
            self.ahead = None;
            return;
        };
        if let Some(ahead) = &self.ahead
            && ahead.id == *id
            && asks(
                &ahead.query,
                track,
                self.session.read(cx).track_slug(id),
                id,
            )
        {
            return;
        }
        self.ahead = None;
        // Give the current song first use of the cold budget. A missing answer should
        // not hold up the next song for an entire provider timeout.
        if (self.task.is_some() && !self.locked && !self.due)
            || self.ahead_settled(track, id, cx)
            || (steered.is_none() && !playback.can_preload(id, cx))
        {
            return;
        }
        let (track, id) = (track.clone(), id.clone());
        // a track with a sole source is asked about only once its own lyrics are on screen
        if sole(&self.providers, self.track_key(&id, cx).as_ref()).is_some() {
            return;
        }
        if self.recalls(&id) {
            // an answer held from an earlier play is ranked ahead like one looked up for it,
            // except a file's own lyrics, which are read again on every play
            if !self.reads_file(&id) {
                let query = self.query(&track, &id, cx);
                self.prepare(&id, &query, cx);
            }
            return;
        }
        self.ahead = Some(Ahead {
            query: self.query(&track, &id, cx),
            id: id.clone(),
            started: Instant::now(),
            offer: None,
            task: self.fetch(id, track, cx),
        });
    }

    /// A held answer needs no more work once ranked for this recording and these settings.
    fn ahead_settled(&self, track: &Track, id: &TrackId, cx: &App) -> bool {
        self.recent.iter().any(|(held, found)| {
            id == held
                && (found
                    .shown
                    .as_ref()
                    .is_some_and(|shown| self.ranks_now(&shown.ranking, track, held, cx))
                    || self.reads_file(held)
                    || self
                        .preparing
                        .iter()
                        .any(|(at, stamp, _)| at == held && *stamp == found.stamp))
        })
    }

    /// Looks in memory and on disk before asking providers for missing answers or fresh file
    /// tags. Ranks cached and incoming sheets together in the background as replies arrive and
    /// offers each ranking for the screen. Playback can take over at any point and recheck
    /// a held answer for the next play.
    fn fetch(&mut self, id: TrackId, track: Track, cx: &mut Context<Self>) -> Task<()> {
        self.preempt(cx);
        // The download that owns a permanent copy now, so no later write reaches a new one.
        let owner = self.lookup_owner(&id, &track, cx);
        let key = self.key(&id, &track, cx);
        let remembered = self.recall(&id);
        let stored = remembered
            .is_none()
            .then(|| self.stored(&id, &track, owner.clone(), cx));
        let query = self.query(&track, &id, cx);
        // a track whose sole source is still looking is asked about again while it is on screen
        let only = sole(&self.providers, query.track.as_ref()).is_some();
        let ranking = Arc::new(self.ranking(query.clone()));
        let io = self.io.clone();
        cx.spawn(async move |this, cx| {
            // The song may have been downloaded since the last lookup.
            let Answer {
                found: cached,
                durable,
                unread,
            } = match stored {
                Some(stored) => stored.await,
                None => Answer {
                    found: remembered,
                    durable: owner.is_none(),
                    unread: false,
                },
            };
            // Holding the answer and choosing the providers happen in one update, so playback
            // adopting this lookup either comes before the choice and makes it a play's
            // recheck, or comes after it and is caught when the lookup completes.
            let Ok((mut plan, providers, mut cached)) = this.update(cx, |this, cx| {
                let mut cached = cached;
                if durable
                    && let Some(owner) = &owner
                    && !this.downloads.read(cx).lyrics_current(owner)
                {
                    cached = None;
                }
                if let Some(found) = cached.as_mut() {
                    // the copy shown below has to carry the stamp, so its ranking is kept with it
                    found.stamp = this.hold(id.clone(), found.clone());
                    // An answer read ahead of its song is ranked for the screen at once, so a
                    // skip to it finds it ready while a source is still being asked.
                    if this.following.as_ref() != Some(&id) {
                        this.prepare(&id, &query, cx);
                    }
                }
                let cached = cached.unwrap_or_default();
                let refresh = this.adopted(&id);
                let asked = this.sources(&id, cx).1;
                let (plan, providers) = Plan::first(
                    &cached,
                    asked,
                    &query,
                    &ranking.enabled,
                    refresh,
                    sheets::now(),
                );
                (plan, providers, cached)
            }) else {
                return;
            };
            if providers.is_empty() {
                this.update(cx, |this, cx| {
                    // Nothing new is asked, but a download still gets what is held for it.
                    if !durable
                        && !unread
                        && let Some(owner) = &owner
                    {
                        this.save_offline(owner, &query, &cached, cx);
                    }
                    match this.finished(&id) {
                        true => {
                            log::debug!("lyrics: showing the stored answer");
                            this.show(&id, &cached, &query, owner.is_none(), cx);
                        }
                        false => {
                            // An offline miss must not open the database again on every tick.
                            if !this.recalls(&id) {
                                this.hold(id.clone(), cached);
                            }
                            this.prepare(&id, &query, cx);
                        }
                    }
                })
                .ok();
                return;
            }

            // Every held sheet goes in first, as if it had just arrived, and stays until its
            // source replies with something else, so a source that fails takes nothing away.
            let held = cached.held(&ranking.enabled);
            // Check the current file's tags and sidecar before committing to a cached answer.
            let mut reading_file = providers.iter().any(|provider| provider.name() == LOCAL);
            let cached_sheet = cached.usable(&query, &ranking.enabled);
            let mut held = Some(held).filter(|held| !held.is_empty());
            let mut providers = providers;
            // what the passes before this one gathered
            let mut earlier: Option<Gathered> = None;
            let background = cx.background_executor().clone();
            let mut romanizer = Romanizer::new(ranking.scripts);
            let confirmed = cached.confirmed(&query, &ranking.enabled);
            let mut hits = Batch::default();
            let mut offer = Offer::new(ranking.scripts);

            // One pass, and a second only for a lookup playback adopted after its first pass
            // chose its providers. Both rank into the same hits and offers.
            loop {
                let (sender, mut incoming) = tokio::sync::mpsc::unbounded_channel();
                if let Some(held) = held.take() {
                    sender.send((None, held)).ok();
                }
                let search = query.clone();
                let prior = cached.prior(&query, &providers);
                let worker = io.spawn(async move {
                    gather_with_revision(providers, search, sender, prior).await
                });

                while let Some((from, found)) = incoming.recv().await {
                    // Ranking and romanizing what survives can take milliseconds, so it never
                    // runs on the main thread. The romanizer goes along, so a sheet seen in an
                    // earlier ranking is not romanized again.
                    if from == Some(LOCAL) {
                        reading_file = false;
                    }
                    let (order, quick) = (ranking.clone(), offer.quick);
                    (hits, romanizer, offer) = background
                        .spawn(async move {
                            let mut hits = hits;
                            if from.is_none() {
                                hits = Batch::new(&order.query, found, confirmed);
                            } else {
                                hits.add(&order.query, found);
                            }
                            let instrumental = lyrics::instrumental(&order.query, &hits.display);
                            let ranked = rank(&order.query, hits.display.clone(), &mut romanizer);
                            let quick = quick
                                || (!reading_file
                                    && ((cached_sheet && (!ranked.is_empty() || instrumental))
                                        || ranked.iter().any(|hit| {
                                            hit.source == LOCAL
                                                || lyrics::excellent(&order.query, hit)
                                        })));
                            let offer = Offer {
                                ranked,
                                instrumental,
                                quick,
                                reading_file,
                                done: false,
                                scripts: order.scripts,
                            };
                            (hits, romanizer, offer)
                        })
                        .await;
                    let offered = offer.clone();
                    this.update(cx, |this, cx| this.offered(&id, offered, cx))
                        .ok();
                }

                let answered = match (earlier.take(), join(worker).await) {
                    (Some(mut first), Ok(more)) => {
                        absorb(&mut first, more);
                        Ok(first)
                    }
                    (Some(first), Err(error)) => {
                        log::warn!(
                            "lyrics: cannot recheck an adopted lookup: {}",
                            music::trouble::log_category(&error)
                        );
                        Ok(first)
                    }
                    (None, answered) => answered,
                };
                // Compare with the sheets held before streaming. The merged ranking may already
                // favor a new source that lost credits or a vocal part.
                let mut adoption = None;
                if let Ok(gathered) = &answered
                    && let Some(revision) = gathered.revision.clone()
                {
                    let order = query.clone();
                    (cached, adoption) = background
                        .spawn(async move {
                            cached.restrict(&order);
                            let decision =
                                weigh(&order, cached.revision.as_ref(), &cached.hits, revision);
                            (cached, Some(decision))
                        })
                        .await;
                }

                // The adoption check and the end of the lookup share one update, so playback
                // cannot adopt it in between and miss its recheck.
                let next = this.update(cx, |this, cx| {
                    let answered = match answered {
                        Ok(gathered) => {
                            let asked = this.sources(&id, cx).1;
                            let more = plan.more(
                                this.adopted(&id),
                                &cached,
                                asked,
                                &query,
                                &ranking.enabled,
                                sheets::now(),
                            );
                            if !more.is_empty() {
                                log::debug!("lyrics: playback adopted a lookup ahead, rechecking");
                                return Some((more, gathered));
                            }
                            Ok(gathered)
                        }
                        Err(error) => Err(error),
                    };
                    let current = this.finished(&id);
                    let done = Offer {
                        done: true,
                        ..offer.clone()
                    };
                    match answered {
                        Ok(gathered) => {
                            if gathered
                                .answered
                                .iter()
                                .any(|source| music::lyrics_wire::source(source).is_some())
                            {
                                crate::Network::reached(cx);
                            }
                            let replied = !gathered.answered.is_empty();
                            let looking = !gathered.pending.is_empty();
                            let empty = done.ranked.is_empty() && !done.instrumental;
                            let mut saved = cached.clone();
                            let online = this.online(&id, cx);
                            let collected =
                                online && saved.collect(&query, hits.saved(), gathered, current);
                            // A new revision only changes what the next play holds. This play
                            // keeps the sheet it locked, ranked from what streamed in.
                            let adopted = online
                                && adoption.is_some_and(|adoption| {
                                    saved.adopt(&query, adoption, sheets::now())
                                });
                            let held = Keeping {
                                key: key.clone(),
                                owner: owner.as_ref(),
                                durable,
                                unread,
                            };
                            this.retain(&id, held, &query, &saved, collected || adopted, cx);
                            // Remember even a private file's cache miss to avoid a tag read per tick.
                            this.hold(id.clone(), saved);
                            // everything held now, later answers included, is ranked for the next
                            // play
                            if !this.reads_file(&id) {
                                this.prepare(&id, &ranking.query, cx);
                            }
                            if current {
                                this.offered(&id, done, cx);
                            }
                            // A sole source still looking is asked again, and one that failed is a
                            // failure rather than a track with no lyrics. Neither is kept as an
                            // answer, so the next look asks again.
                            if current && only && empty {
                                match (looking, replied) {
                                    (true, _) => this.pend(id.clone(), track.clone(), cx),
                                    (false, false) => {
                                        this.state = LyricsState::Failed(
                                            "the lyrics source did not answer".to_owned(),
                                        );
                                        cx.notify();
                                    }
                                    (false, true) => {}
                                }
                            }
                        }
                        Err(error) => {
                            log::warn!(
                                "lyrics: cannot look up track: {}",
                                music::trouble::log_category(&error)
                            );
                            let reason = crate::blamed(&error, cx);
                            if current {
                                this.offered(&id, done, cx);
                                if !this.locked {
                                    this.state = LyricsState::Failed(reason);
                                    cx.notify();
                                }
                            }
                        }
                    }
                    // The first lookup on startup can finish after the download list restored.
                    if current && owner.is_none() && this.owner(&id, cx).is_some() {
                        this.retry_missing(false, cx);
                    }
                    None
                });
                let Ok(Some((more, gathered))) = next else {
                    return;
                };
                providers = more;
                earlier = Some(gathered);
            }
        })
    }

    /// Whether playback has taken over the lookup started ahead for `id`, or started it itself.
    fn adopted(&self, id: &TrackId) -> bool {
        adopted(
            self.following.as_ref(),
            self.ahead.as_ref().map(|ahead| &ahead.id),
            id,
        )
    }

    /// Saves what a lookup for `id` ended with: to the cache when it `changed`, and to the
    /// download that owned the track when the lookup began, unless that already holds it.
    fn retain(
        &mut self,
        id: &TrackId,
        held: Keeping,
        query: &LyricsQuery,
        found: &Found,
        changed: bool,
        cx: &mut Context<Self>,
    ) {
        if changed {
            self.keep(id, held.key, query, found, cx);
        }
        if let Some(owner) = held.owner
            && !held.unread
            && (changed || !held.durable)
        {
            self.save_offline(owner, query, found, cx);
        }
    }

    /// Queues `found` to be written under `key` with its clocks and revision, and with what
    /// background upkeep needs to revalidate it when the track may be checked without a play.
    fn keep(
        &mut self,
        id: &TrackId,
        key: String,
        query: &LyricsQuery,
        found: &Found,
        cx: &mut Context<Self>,
    ) {
        let mut unsaved = found.unsaved(key);
        if let Some(target) = self.target(id, query, cx) {
            unsaved = unsaved.target(target);
        }
        self.unsaved.push(unsaved);
        self.schedule_save(cx);
    }

    /// A foreground listing can enroll an older download even when the lookup
    /// itself is offline or fails. Never infer a recording from the id alone.
    fn lookup_owner(&self, id: &TrackId, track: &Track, cx: &mut App) -> Option<LyricsOwner> {
        let owner = self.owner(id, cx)?;
        if self.enabled && sole(&self.providers, self.track_key(id, cx).as_ref()).is_none() {
            self.downloads.update(cx, |downloads, cx| {
                downloads.learn_lyrics_track(&owner, track, cx)
            });
        }
        Some(owner)
    }

    /// What background upkeep may revalidate `id` with: never a local file or a station, nor
    /// a track only its sole source answers for, and only under the signed-in scope.
    fn target(&self, id: &TrackId, query: &LyricsQuery, cx: &App) -> Option<Target> {
        if id.is_local()
            || id.is_station()
            || !self.online(id, cx)
            || sole(&self.providers, query.track.as_ref()).is_some()
        {
            return None;
        }
        Some(Target {
            id: id.clone(),
            scope: self.sync_scope(cx)?,
            recording: Request::from(query),
        })
    }

    /// Queues `found` as the permanent copy of the download `owner`, for the recording `query`
    /// asks about, while lyrics are on, `owner` is still the track's download and `found` holds
    /// a usable online sheet or a retry clock. The write is ordered with the download's own. It replaces
    /// the copy as a whole, so a caller passes an answer it weighed against that copy with
    /// [`read_answer`] or grew from one, never a partial reply on its own.
    fn save_offline(
        &self,
        owner: &LyricsOwner,
        query: &LyricsQuery,
        found: &Found,
        cx: &App,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        if !self.settings.read(cx).lyrics_enabled() || (found.hits.is_empty() && !found.has_clock())
        {
            return None;
        }
        let downloads = self.downloads.read(cx);
        let recording = Request::from(query);
        // The permanent copy is found by its download, not by a cache key.
        let known = self.known();
        let query = query.clone();
        let mut candidate = found.clone();
        downloads.save_lyrics(owner, move |previous| {
            candidate.restrict(&query);
            if !candidate.has_clock() && !usable_online(&query, &candidate.hits) {
                return None;
            }
            if let Some(previous) = previous {
                match Found::downloaded(&previous, &query, &known) {
                    Some(held) if !can_store(&query, &candidate, &held) => return None,
                    Some(held) => {
                        // A foreground answer can arrive after an interrupted background
                        // request. Its successful check must not reset the upload limit.
                        candidate.backfill.attempted =
                            candidate.backfill.attempted.max(held.backfill.attempted);
                        candidate.backfill.completed =
                            candidate.backfill.completed.max(held.backfill.completed);
                    }
                    // Never erase a different take with a retry marker or a failed lookup.
                    None if !usable_online(&query, &candidate.hits) => return None,
                    None => {}
                }
            }
            candidate
                .unsaved(String::new())
                .backfill(candidate.backfill)
                .offline(recording)
        })
    }

    /// A cold lookup can finish before downloads restore or while the network is gone.
    /// Retry unlocked misses on restore and on reconnect, leaving any displayed sheet alone.
    fn retry_missing(&mut self, reconnected: bool, cx: &mut Context<Self>) {
        // An offline miss held to spare the database is read again, the next song's included.
        self.recent.retain(|(_, found)| {
            !found.hits.is_empty() || !found.fallback.is_empty() || !found.answered.is_empty()
        });
        let Some(id) = self.following.clone() else {
            return;
        };
        if self.locked
            || !self.enabled
            || self.task.is_some()
            || id.is_local()
            || !matches!(self.state, LyricsState::Missing | LyricsState::Failed(_))
            || (!reconnected && self.owner(&id, cx).is_none())
            || sole(&self.providers, self.track_key(&id, cx).as_ref()).is_some()
        {
            return;
        }
        self.recent.retain(|(held, _)| *held != id);
        self.forget(cx);
        self.follow(cx);
    }

    /// Writes the unsaved answers once lookups have gone quiet for `SAVE_DELAY`. A write that
    /// has begun always finishes, even when another answer reschedules the save.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            // Two batches can have the same stored second. Order them before dispatch so
            // a delayed Copy write cannot overwrite a newer correction after playback.
            let (done, written) = tokio::sync::oneshot::channel();
            let Ok((store, unsaved, previous)) = this.update(cx, |this, _| {
                (
                    this.store.clone(),
                    std::mem::take(&mut this.unsaved),
                    this.written.replace(written),
                )
            }) else {
                return;
            };
            cx.background_executor()
                .spawn(async move {
                    if let Some(previous) = previous {
                        let _ = previous.await;
                    }
                    store.save(unsaved);
                    let _ = done.send(());
                })
                .detach();
        }));
    }
}

/// How many plays have been taken up once `next` follows `held`: one more, unless it is the play
/// already followed, as when only its length was learned.
fn plays_after(plays: u64, held: &Play, next: &Play) -> u64 {
    match held == next {
        true => plays,
        false => plays.wrapping_add(1),
    }
}

/// Whether two hits are the same sheet from the same source.
fn same(left: &LyricsHit, right: &LyricsHit) -> bool {
    left.candidate == right.candidate
        && left.source == right.source
        && left.title == right.title
        && left.artist == right.artist
        && left.album == right.album
        && left.duration == right.duration
        && unchanged(&left.lyrics, &right.lyrics)
}

/// What the services have said about one track: every hit matched to it, unranked and from every
/// source, and the services that replied. The selection is applied when it is shown.
#[derive(Clone, Default)]
struct Found {
    /// The request of a live lookup or a checked download read. An older disposable
    /// cache entry without a validator or stale marker cannot supply this evidence.
    recording: Option<[u8; 32]>,
    /// Usable legacy hits with no proof of the take. Only playback and Copy see them.
    fallback: Vec<LyricsHit>,
    backfill: sheets::Backfill,
    /// An answer that changes a revision remembers exactly which one it superseded.
    /// This comparison is local to a pending write, never a remote ordering of ETags.
    replaces: Option<String>,
    hits: Vec<LyricsHit>,
    answered: Vec<&'static str>,
    /// Last complete online answer that wasn't marked stale, or zero if unknown.
    checked: u64,
    /// A complete stale reply starts a short cooldown without certifying a new check.
    stale: Option<sheets::Stale>,
    /// The worker's last validated representation for the recording it names. Its tag is
    /// offered on the next online check of exactly that recording, and nothing else.
    revision: Option<Revision>,
    /// When that representation last differed from the one held before it, apart from
    /// `checked`, which a check that finds nothing new advances too.
    changed: u64,
    /// The exact query answered online ahead of playback, held in memory only.
    prefetched: Option<LyricsQuery>,
    /// Given when the answer is held in memory, so a ranking made ahead is only kept with the
    /// answer it was made from.
    stamp: u64,
    /// The answer as last ranked for the screen, made off the main thread, so showing it again
    /// with the same settings costs nothing.
    shown: Option<Arc<Shown>>,
}

impl From<sheets::Stored> for Found {
    fn from(stored: sheets::Stored) -> Self {
        Self {
            recording: None,
            backfill: stored.backfill,
            replaces: None,
            hits: stored.hits,
            fallback: stored.fallback,
            answered: stored.answered,
            checked: stored.checked,
            stale: stored.stale,
            revision: stored.revision,
            changed: stored.changed,
            prefetched: None,
            stamp: 0,
            shown: None,
        }
    }
}

impl Found {
    /// Apply the same recording check on reopen and before a queued write.
    /// An older copy may hold a playback fallback even under the right validator.
    fn downloaded(value: &str, query: &LyricsQuery, known: &[&'static str]) -> Option<Self> {
        let recording = Request::from(query);
        let stored = Sheets::offline(value, &recording, known)?;
        let mut download = Self {
            recording: Some(recording.fingerprint()),
            ..Self::from(stored)
        };
        download.restrict(query);
        Some(download)
    }

    /// This answer on its way to the cache under `key`, with its clocks and revision.
    fn unsaved(&self, key: String) -> Unsaved {
        Sheets::unsaved(
            key,
            &self.hits,
            &self.answered,
            Online {
                checked: self.checked,
                stale: self.stale.clone(),
                revision: self.revision.clone(),
                changed: self.changed,
            },
        )
        .fallback(&self.fallback)
    }

    /// A miss or interrupted backfill can carry a useful clock even without a sheet.
    fn has_clock(&self) -> bool {
        self.stale.is_some() || self.checked > 0 || self.backfill.attempted > 0
    }

    /// An unversioned cache answer can be a useful fallback even when its request
    /// is unknown. Only a confirmed recording can carry its clocks to a download.
    fn needs_match(&self, query: &LyricsQuery) -> bool {
        let request = Request::from(query);
        if self.revision.is_some() || self.stale.is_some() {
            return self.revision.as_ref().is_some_and(|r| !r.matches(&request))
                || self.stale.as_ref().is_some_and(|s| s.recording != request);
        }
        match self.recording {
            Some(key) => key != request.fingerprint(),
            None => !self.hits.is_empty() || self.checked != 0 || !self.answered.is_empty(),
        }
    }

    /// Keep matching hits across a decoder duration change, but discard any
    /// unproven coverage, clocks and ranking before comparing or saving copies.
    fn restrict(&mut self, query: &LyricsQuery) {
        if !self.needs_match(query) {
            // Even a revision for the exact request can contain a studio playback
            // fallback for a live track. Only its confirmed hits belong on a download.
            let loose: Vec<_> = self
                .hits
                .extract_if(.., |hit| {
                    music::lyrics_wire::source(hit.source).is_some()
                        && !lyrics::same_performance(query, hit)
                })
                .collect();
            if !loose.is_empty() {
                self.shown = None;
                merge(query, &mut self.fallback, loose);
                if !usable_online(query, &self.hits) {
                    // Retain the request evidence after dropping the validator so
                    // the queued write still recognizes this attempt's cooldown.
                    self.recording = Some(Request::from(query).fingerprint());
                    self.revision = None;
                }
            }
            return;
        }
        let (hits, uncertain) = std::mem::take(&mut self.hits)
            .into_iter()
            .partition(|hit| same_take(query, hit));
        let mut fallback = std::mem::take(&mut self.fallback);
        if self.revision.is_none() && self.stale.is_none() && self.recording.is_none() {
            // A missing credit or qualifier need not invalidate a good playback sheet.
            // Keep at most the winning set per source, even across repeated restarts.
            merge(query, &mut fallback, uncertain);
        }
        fallback.retain(|hit| lyrics::matched(query, hit));
        *self = Self {
            recording: Some(Request::from(query).fingerprint()),
            hits,
            fallback,
            stamp: self.stamp,
            ..Self::default()
        };
    }

    /// A verified correction wins ties before display ranking can prefer the old
    /// source by name. A weaker answer leaves the playback fallback available.
    fn retire_fallback(&mut self, query: &LyricsQuery) {
        if self.fallback.is_empty() {
            return;
        }
        let online = self
            .hits
            .iter()
            .filter(|hit| music::lyrics_wire::source(hit.source).is_some())
            .cloned()
            .collect();
        if Selection::of(query, online).replaces(Selection::of(query, self.fallback.clone())) {
            self.fallback.clear();
            self.shown = None;
        }
    }

    /// Keep merged replies, excluding file lyrics. Persist a stale retry even when
    /// the only sheet came from an unknown trial, and clear it on the next answer.
    fn collect(
        &mut self,
        query: &LyricsQuery,
        hits: &[LyricsHit],
        gathered: Gathered,
        current: bool,
    ) -> bool {
        let mut answered = gathered.answered;
        answered.retain(|name| *name != LOCAL);
        if answered.is_empty() {
            return false;
        }
        // Batch has already separated out the display fallback. Drop the previous
        // request's clocks and coverage before recording the new delivery.
        self.restrict(query);
        let had_retry = self.stale.is_some();
        // A complete answer from a legacy or cache-disabled worker supersedes the old handle.
        if answered.contains(&ONLINE) && !gathered.stale && gathered.revision.is_none() {
            self.revision = None;
        }
        self.prefetched =
            (!current && !gathered.stale && answered.contains(&ONLINE)).then(|| query.clone());
        self.record_delivery(&answered, gathered.stale.then_some(query), sheets::now());
        self.recording = Some(Request::from(query).fingerprint());
        self.shown = None;
        // Only adoption can replace a revision's sheets. A stale or partial replay can
        // otherwise undo a correction that the next 304 will confirm without replacing.
        let protected = gathered.revision.is_some()
            || ((self.revision.is_some() || gathered.stale || !answered.contains(&ONLINE))
                && usable_online(query, &self.hits));
        // A source may include a plausible studio sheet for a live request. It can
        // still play, but must not displace that source's verified take on disk.
        let (loose, confirmed): (Vec<_>, Vec<_>) = hits
            .iter()
            .filter(|hit| answered.contains(&hit.source))
            .cloned()
            .partition(|hit| {
                music::lyrics_wire::source(hit.source).is_some()
                    && !lyrics::same_performance(query, hit)
            });
        merge(query, &mut self.fallback, loose);
        let keep = |hit: &LyricsHit| !protected || music::lyrics_wire::source(hit.source).is_none();
        self.hits
            .retain(|hit| !keep(hit) || !confirmed.iter().any(|new| new.source == hit.source));
        self.hits.extend(confirmed.into_iter().filter(keep));
        if !protected && !gathered.stale && answered.contains(&ONLINE) {
            self.retire_fallback(query);
        }
        for name in answered {
            if !self.answered.contains(&name) {
                self.answered.push(name);
            }
        }
        !self.hits.is_empty() || !self.fallback.is_empty() || self.stale.is_some() || had_retry
    }

    /// Only a whole stream can establish freshness. A partial one invalidates earlier
    /// coverage so the next play can retry without giving up its usable sheets.
    fn record_delivery(&mut self, answered: &[&str], stale: Option<&LyricsQuery>, now: u64) {
        if answered.contains(&ONLINE) {
            if let Some(query) = stale {
                let recording = Request::from(query);
                self.stale = Some(sheets::Stale {
                    repeated: self
                        .stale
                        .as_ref()
                        .is_some_and(|last| last.recording == recording),
                    recording,
                    at: now,
                });
            } else {
                self.backfill.recover = false;
                self.checked = now;
                self.stale = None;
            }
        } else if answered
            .iter()
            .any(|source| music::lyrics_wire::source(source).is_some())
        {
            self.answered.retain(|source| *source != ONLINE);
            self.stale = None;
        }
    }

    /// Only playback rechecks complete excellent sheets and instrumentals. Other callers
    /// can use them immediately. Never add a provider that permissions excluded.
    fn pending(
        &self,
        mut asked: Vec<Arc<dyn LyricsProvider>>,
        query: &LyricsQuery,
        enabled: &[&str],
        refresh: bool,
        now: u64,
    ) -> Vec<Arc<dyn LyricsProvider>> {
        // A catalog can correct the take or its length without changing the track id.
        let recording = Request::from(query);
        if let Some(last) = &self.stale
            && last.recording != recording
        {
            return asked;
        }
        if self
            .prefetched
            .as_ref()
            .is_some_and(|prior| prior.asks_same(query))
            && self.answered.contains(&ONLINE)
            && self.stale.is_none()
            && now
                .checked_sub(self.checked)
                .is_some_and(|age| age < PREFETCH_REUSE.as_secs())
        {
            asked.retain(|provider| provider.name() != ONLINE);
        }
        let held = self.held(enabled);
        let excellent = held.iter().any(|hit| lyrics::excellent(query, hit));
        // A stale replay may have only a newer worker's unrecognized trial source.
        let enough = self.stale.is_some()
            || excellent
            || match refresh {
                true => lyrics::instrumental(query, &held),
                false => self.usable(query, enabled),
            };
        if enough {
            let (since, interval) = match &self.stale {
                Some(replay) if replay.repeated => (replay.at, STALE_BACKOFF),
                Some(replay) => (replay.at, STALE_RETRY),
                None if excellent => (self.checked, EXCELLENT_RECHECK),
                None => (self.checked, INSTRUMENTAL_RECHECK),
            };
            let recheck = refresh
                && (!self.answered.contains(&ONLINE)
                    || since == 0
                    || now
                        .checked_sub(since)
                        .is_none_or(|age| age >= interval.as_secs()));
            asked.retain(|provider| match provider.name() {
                LOCAL => true,
                ONLINE if recheck => true,
                _ => !excellent && !self.covers(provider),
            });
        }
        asked
    }

    /// The revision a lookup may offer for revalidation: only to Musicat Online when the lookup
    /// asks it, and only for exactly the recording the revision was published for.
    fn prior(
        &self,
        query: &LyricsQuery,
        providers: &[Arc<dyn LyricsProvider>],
    ) -> Option<Revision> {
        let revision = self.revision.as_ref()?;
        (providers.iter().any(|provider| provider.name() == ONLINE)
            && revision.matches(&Request::from(query))
            && usable_online(query, &self.hits))
        .then(|| revision.clone())
    }

    /// Whether a stale replay of this recording left nothing to show, which an explicit request
    /// may recover once the replay's cooldown has passed.
    fn recovers(&self, query: &LyricsQuery, enabled: &[&str]) -> bool {
        self.stale
            .as_ref()
            .is_some_and(|stale| stale.recording == Request::from(query))
            && !self.usable(query, enabled)
    }

    /// Takes what [`weigh`] decided about a newly published revision into the held answer, for
    /// the next play. Says whether anything changed that needs saving.
    fn adopt(&mut self, query: &LyricsQuery, adoption: Adoption, now: u64) -> bool {
        if matches!(
            adoption,
            Adoption::Replace(..) | Adoption::Keep(_) | Adoption::Missing
        ) {
            self.replaces = self.revision.as_ref().map(|prior| prior.etag().to_owned());
        }
        match adoption {
            Adoption::Reject => false,
            Adoption::Missing => {
                let removed = self.revision.take().is_some();
                if removed {
                    self.changed = now;
                }
                removed
            }
            Adoption::Same(revision) => {
                let renewed = self
                    .revision
                    .as_ref()
                    .is_none_or(|prior| prior.handle() != revision.handle());
                self.revision = Some(revision);
                renewed
            }
            Adoption::Keep(revision) => {
                self.revision = Some(revision);
                self.changed = now;
                true
            }
            Adoption::Replace(revision, unit) => {
                // The published set stands as a whole, so a source it no longer has retires.
                self.hits
                    .retain(|hit| music::lyrics_wire::source(hit.source).is_none());
                self.hits.extend(unit);
                self.retire_fallback(query);
                self.revision = Some(revision);
                self.changed = now;
                self.shown = None;
                true
            }
        }
    }

    /// The prefix of held sheets that belongs to this recording. With no evidence
    /// at all, the batch must check each hit before merging a new reply into it.
    fn confirmed(&self, query: &LyricsQuery, enabled: &[&str]) -> Option<usize> {
        (!self.needs_match(query)).then(|| {
            self.hits
                .iter()
                .filter(|hit| enabled.contains(&hit.source))
                .count()
        })
    }

    /// The held sheets of the sources that may be shown.
    fn held(&self, enabled: &[&str]) -> Vec<LyricsHit> {
        self.hits
            .iter()
            .chain(&self.fallback)
            .filter(|hit| enabled.contains(&hit.source))
            .cloned()
            .collect()
    }

    /// Whether an enabled source has lyrics that can be shown, or confirms an instrumental.
    fn usable(&self, query: &LyricsQuery, enabled: &[impl AsRef<str>]) -> bool {
        self.hits.iter().chain(&self.fallback).any(|hit| {
            enabled.iter().any(|name| name.as_ref() == hit.source)
                && (lyrics::eligible(query, hit)
                    || (hit.instrumental && lyrics::matched(query, hit)))
        })
    }

    /// Whether `provider` has replied. Callers only reuse that answer while an enabled source
    /// holds something usable. A file's own lyrics are never covered, since they are read again
    /// on every play.
    fn covers(&self, provider: &Arc<dyn LyricsProvider>) -> bool {
        provider.name() != LOCAL && self.answered.contains(&provider.name())
    }
}

/// Where a lookup's answer is saved: its cache key, the download that owned the track when
/// the lookup began, and whether what it read was already that download's permanent copy.
struct Keeping<'a> {
    key: String,
    owner: Option<&'a LyricsOwner>,
    durable: bool,
    /// The permanent copy could not be read, so nothing may take its place this time.
    unread: bool,
}

/// What [`read_answer`] found: the better kept answer, whether it is the permanent copy, and
/// whether the permanent copy could not be read.
#[derive(Default)]
struct Answer {
    found: Option<Found>,
    durable: bool,
    unread: bool,
}

/// Foreground playback and Copy can fall back to an unconfirmed take. Maintenance
/// may only promote a matching recording or ask for the missing one.
enum Reading {
    Foreground,
    Maintenance,
}

/// Read both copies off the UI thread. A download read queues behind pending writes, so
/// never call this inside a download edit.
fn read_answer(
    store: &Sheets,
    key: &str,
    owner: Option<&LyricsOwner>,
    query: &LyricsQuery,
    known: &[&'static str],
    target: Option<Target>,
    reading: Reading,
) -> Answer {
    let cached = store.get(key, known, target).map(Found::from);
    let Some(owner) = owner else {
        return Answer {
            found: cached,
            ..Answer::default()
        };
    };
    match owner.read() {
        Ok(value) => {
            let durable = value.and_then(|value| Found::downloaded(&value, query, known));
            let (found, durable) = reading.select(query, durable, cached);
            Answer {
                found,
                durable,
                unread: false,
            }
        }
        Err(error) => {
            log::warn!("lyrics: cannot read a downloaded sheet: {error:#}");
            Answer {
                found: cached,
                durable: false,
                unread: true,
            }
        }
    }
}

impl Reading {
    fn select(
        self,
        query: &LyricsQuery,
        durable: Option<Found>,
        cached: Option<Found>,
    ) -> (Option<Found>, bool) {
        if matches!(self, Self::Foreground)
            && durable
                .as_ref()
                .is_none_or(|held| !usable_online(query, &held.hits))
            && cached.as_ref().is_some_and(|held| {
                usable_online(query, &held.hits) || usable_online(query, &held.fallback)
            })
        {
            // Keep the original request evidence. A later permanent write still has to
            // prove this is the same recording, even if the fallback was displayed.
            return (cached, false);
        }
        choose(query, durable, cached)
    }
}

/// The better of the permanent copy and the cached answer, and whether it is the permanent
/// one. Each is taken whole. At the same quality the permanent copy wins unless the cache
/// confirmed a fresh answer since.
fn choose(
    query: &LyricsQuery,
    durable: Option<Found>,
    cached: Option<Found>,
) -> (Option<Found>, bool) {
    let mut cached = cached;
    if let Some(answer) = &mut cached {
        answer.restrict(query);
    }
    match (durable, cached) {
        (Some(durable), Some(cached)) => {
            let (mut winner, other, permanent) = match prevails(query, &cached, &durable) {
                true => (cached, durable, false),
                false => (durable, cached, true),
            };
            // A download has no playback fallbacks. Preserve those from the cache
            // even when its verified sheets lose to the download or a recent lookup.
            if !other.fallback.is_empty() && winner.fallback != other.fallback {
                merge(query, &mut winner.fallback, other.fallback);
                winner.shown = None;
                if winner.checked > 0 && winner.stale.is_none() {
                    winner.retire_fallback(query);
                }
            }
            (Some(winner), permanent)
        }
        (Some(durable), None) => (Some(durable), true),
        (None, cached) => (cached, false),
    }
}

/// Whether `candidate` should take the place of `held` for `query`: a better sheet always
/// does and a worse one never. At the same quality only a fresh answer checked later does.
fn prevails(query: &LyricsQuery, candidate: &Found, held: &Found) -> bool {
    let new = Selection::of(query, candidate.hits.clone());
    let old = Selection::of(query, held.hits.clone());
    match (new.replaces(old), old.replaces(new)) {
        (true, false) => true,
        (false, _) => false,
        (true, true) => candidate.stale.is_none() && candidate.checked > held.checked,
    }
}

/// Compare again in download write order. A later correction can share the previous
/// check's second. A stale retry can update its clock while keeping precisely the same hits.
fn can_store(query: &LyricsQuery, candidate: &Found, held: &Found) -> bool {
    let newer = candidate.checked > held.checked && candidate.stale.is_none();
    let successor = held
        .revision
        .as_ref()
        .is_some_and(|prior| candidate.replaces.as_deref() == Some(prior.etag()));
    if candidate.hits == held.hits {
        return newer
            || (candidate.checked == held.checked
                && (successor
                    || held.revision.as_ref().is_none_or(|prior| {
                        candidate
                            .revision
                            .as_ref()
                            .is_some_and(|new| prior.same_content(new))
                    })));
    }
    let new = Selection::of(query, candidate.hits.clone());
    let old = Selection::of(query, held.hits.clone());
    new.replaces(old)
        && (!old.replaces(new)
            || newer
            || (candidate.checked == held.checked
                && candidate.stale.is_none()
                && (successor || (held.revision.is_none() && candidate.revision.is_some()))))
}

/// What an explicit request that recovered a missing sheet brings back to be kept: the merged
/// sheets, what the lookup gathered and what to make of any revision it published.
struct Recovered {
    hits: Vec<LyricsHit>,
    gathered: Gathered,
    adoption: Option<Adoption>,
}

/// What a revision the worker published means for the held answer.
#[derive(Debug, PartialEq)]
enum Adoption {
    /// The representation already held, perhaps under a new handle. Only the revision is kept.
    Same(Revision),
    /// New content that takes the place of every held online sheet, as one set.
    Replace(Revision, Vec<LyricsHit>),
    /// New content short of the held sheets' quality. The sheets stay, and the revision is kept
    /// so the next check can be answered without a body.
    Keep(Revision),
    /// A complete miss has no sheet worth checking. Keep the held sheets without a validator.
    Missing,
    /// A body that cannot be read. Nothing changes, the earlier revision included.
    Reject,
}

/// A playback fallback may omit a performance label. Carrying it to a new request
/// requires the stricter match, including the performance.
fn same_take(query: &LyricsQuery, hit: &LyricsHit) -> bool {
    lyrics::same_recording(
        query,
        &hit.title,
        &hit.artist,
        hit.album.as_deref(),
        hit.duration,
    )
}

/// A retained tag alone cannot substitute for a playable online answer.
fn usable_online(query: &LyricsQuery, hits: &[LyricsHit]) -> bool {
    hits.iter().any(|hit| {
        music::lyrics_wire::source(hit.source).is_some()
            && (lyrics::eligible(query, hit) || (hit.instrumental && lyrics::matched(query, hit)))
    })
}

/// Weighs `published` against the online sheets in `held`. The published set replaces them as a
/// unit when it keeps their quality. A learned duration may change the exact validator key
/// without changing the take. Parse and rank off the main thread.
fn weigh(
    query: &LyricsQuery,
    prior: Option<&Revision>,
    held: &[LyricsHit],
    published: Revision,
) -> Adoption {
    if prior.is_some_and(|prior| prior.same_content(&published))
        && usable_online(query, held)
        && held.iter().all(|hit| {
            music::lyrics_wire::source(hit.source).is_none() || lyrics::same_performance(query, hit)
        })
    {
        return Adoption::Same(published);
    }
    let Some(mut unit) = published.hits() else {
        log::warn!("lyrics: cannot read a published lyrics revision, keeping the held sheets");
        return Adoption::Reject;
    };
    unit.retain(|hit| {
        music::lyrics_wire::source(hit.source).is_some() && lyrics::same_performance(query, hit)
    });
    let fresh = Selection::of(query, unit.clone());
    if fresh == Selection::Missing {
        return Adoption::Missing;
    }
    let online = held
        .iter()
        .filter(|hit| music::lyrics_wire::source(hit.source).is_some())
        .cloned()
        .collect();
    match fresh.replaces(Selection::of(query, online)) {
        true => Adoption::Replace(published, unit),
        false => Adoption::Keep(published),
    }
}

/// What ranks hits for the screen besides the hits: the track asked about, the sources whose
/// sheets may be shown for it, and the scripts read romanized.
#[derive(Clone, PartialEq)]
struct Ranking {
    query: LyricsQuery,
    enabled: Vec<&'static str>,
    scripts: Scripts,
}

impl Ranking {
    /// Whether `other` ranks the same way for a query that asks the same, so a ranking made
    /// before the decoder corrected the song's length still stands.
    fn ranks_like(&self, other: &Ranking) -> bool {
        self.query.asks_same(&other.query)
            && self.enabled == other.enabled
            && self.scripts == other.scripts
    }

    /// What `held` has from the enabled sources, ranked for the screen.
    fn show(&self, held: &[LyricsHit]) -> Shown {
        let hits: Vec<LyricsHit> = held
            .iter()
            .filter(|hit| self.enabled.contains(&hit.source))
            .cloned()
            .collect();
        let instrumental = lyrics::instrumental(&self.query, &hits);
        Shown {
            hits: rank(&self.query, hits, &mut Romanizer::new(self.scripts)),
            instrumental,
            ranking: self.clone(),
        }
    }
}

/// A held answer ranked for the screen, whether it says the track is instrumental, and what it
/// was ranked with.
struct Shown {
    hits: Vec<LyricsHit>,
    instrumental: bool,
    ranking: Ranking,
}

/// One ranking of what a lookup has so far, offered for the screen as each reply arrives.
#[derive(Clone)]
struct Offer {
    ranked: Vec<LyricsHit>,
    instrumental: bool,
    /// Whether the ranking may show at once: it holds a sheet kept from an earlier play, one
    /// read from the file, or one no source can beat.
    quick: bool,
    /// The file's tags or sidecar get a chance to answer even after the online deadline.
    reading_file: bool,
    /// Whether every source has replied.
    done: bool,
    scripts: Scripts,
}

/// What [`Offer::verdict`] says to do with a ranking while nothing is on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Show the ranking, or the instrumental it confirms, for the rest of the play.
    Show,
    /// Every source has replied with nothing to show.
    Nothing,
    /// Keep waiting for a better sheet, or for any sheet at all.
    Wait,
}

impl Offer {
    fn new(scripts: Scripts) -> Self {
        Self {
            ranked: Vec::new(),
            instrumental: false,
            quick: false,
            reading_file: false,
            done: false,
            scripts,
        }
    }

    /// Whether the ranking goes up now. A quick ranking goes up at once, any other once the
    /// lookup is `due` or every source has replied, and nothing goes up until there is a sheet.
    fn verdict(&self, due: bool) -> Verdict {
        let ready = self.done || (!self.reading_file && (self.quick || due));
        let found = !self.ranked.is_empty() || (self.instrumental && (self.quick || self.done));
        match (found, ready, self.done) {
            (true, true, _) => Verdict::Show,
            (false, _, true) => Verdict::Nothing,
            _ => Verdict::Wait,
        }
    }
}

/// The providers one lookup has asked, and whether it asked as a play does. A lookup started
/// ahead asks only what any caller needs, so when playback adopts it after its providers were
/// chosen it owes the play's recheck, which it makes once without asking anyone twice.
struct Plan {
    tried: Vec<&'static str>,
    refreshed: bool,
}

impl Plan {
    /// The providers asked first, chosen once the held answer is read: a play's recheck with
    /// `refresh`, which a lookup ahead passes once playback has adopted it.
    fn first(
        cached: &Found,
        asked: Vec<Arc<dyn LyricsProvider>>,
        query: &LyricsQuery,
        enabled: &[&str],
        refresh: bool,
        now: u64,
    ) -> (Self, Vec<Arc<dyn LyricsProvider>>) {
        let providers = cached.pending(asked, query, enabled, refresh, now);
        let plan = Self {
            tried: providers.iter().map(|provider| provider.name()).collect(),
            refreshed: refresh,
        };
        (plan, providers)
    }

    /// The services a play's recheck asks that this lookup has not, once it is `adopted`, from
    /// the providers `asked` under the permissions that hold now. The file was read in the
    /// first pass, and nothing is asked more than once.
    fn more(
        &mut self,
        adopted: bool,
        cached: &Found,
        asked: Vec<Arc<dyn LyricsProvider>>,
        query: &LyricsQuery,
        enabled: &[&str],
        now: u64,
    ) -> Vec<Arc<dyn LyricsProvider>> {
        if self.refreshed || !adopted {
            return Vec::new();
        }
        self.refreshed = true;
        let mut more = cached.pending(asked, query, enabled, true, now);
        more.retain(|provider| provider.name() != LOCAL && !self.tried.contains(&provider.name()));
        more
    }
}

/// The writing systems the listener reads romanized, none while romanization is off.
fn scripts_of(settings: &AppSettings) -> Scripts {
    match settings.romanized_lyrics() {
        true => {
            let scripts = settings.romanization_scripts();
            WritingSystem::ALL
                .into_iter()
                .filter(|system| scripts.contains(*system))
                .collect()
        }
        false => Scripts::NONE,
    }
}

/// Whether `query` asks what [`query_for`] makes of `track` with the key of `provider` and `id`,
/// compared field by field instead of built and with the length's slack of
/// [`LyricsQuery::fits_length`].
fn asks(query: &LyricsQuery, track: &Track, provider: Option<&'static str>, id: &TrackId) -> bool {
    query.title == track.name
        && *query.artist == *track.artists
        && query.album.as_deref() == (!track.album.is_empty()).then_some(&*track.album)
        && query.fits_length(track.duration)
        && match (&query.track, provider) {
            (Some(key), Some(provider)) => key.provider == provider && *id == *key.id,
            (None, None) => true,
            _ => false,
        }
}

/// The current play can use a fallback that does not prove the take. In that case
/// compare replies separately for storage, before display ranking can reject a
/// lower-grade sheet from the same source that actually matches the recording.
#[derive(Default)]
struct Batch {
    display: Vec<LyricsHit>,
    matching: Option<Vec<LyricsHit>>,
}

impl Batch {
    fn new(query: &LyricsQuery, display: Vec<LyricsHit>, confirmed: Option<usize>) -> Self {
        let matching = match confirmed {
            Some(n) if n < display.len() => Some(display[..n].to_vec()),
            None if display.iter().any(|hit| !same_take(query, hit)) => Some(
                display
                    .iter()
                    .filter(|hit| same_take(query, hit))
                    .cloned()
                    .collect(),
            ),
            _ => None,
        };
        Self { display, matching }
    }

    fn add(&mut self, query: &LyricsQuery, replies: Vec<LyricsHit>) {
        if let Some(matching) = &mut self.matching {
            merge(query, matching, replies.clone());
        }
        merge(query, &mut self.display, replies);
    }

    fn saved(&self) -> &[LyricsHit] {
        self.matching.as_deref().unwrap_or(&self.display)
    }
}

/// A refresh replaces only its own source, and only if it keeps the earlier sheet's quality.
/// The initial batch of held answers has nothing to displace.
fn merge(query: &LyricsQuery, hits: &mut Vec<LyricsHit>, mut found: Vec<LyricsHit>) {
    if !hits.is_empty() {
        let sources: std::collections::HashSet<_> = found.iter().map(|hit| hit.source).collect();
        for source in sources {
            if !hits.iter().any(|hit| hit.source == source) {
                continue;
            }
            let selection = |batch: &[LyricsHit]| {
                Selection::of(
                    query,
                    batch
                        .iter()
                        .filter(|hit| hit.source == source)
                        .cloned()
                        .collect(),
                )
            };
            if selection(&found).replaces(selection(hits)) {
                hits.retain(|hit| hit.source != source);
            } else {
                found.retain(|hit| hit.source != source);
            }
        }
    }
    hits.extend(found);
}

/// `hits` ranked and romanized for the screen. Sheets timed word by word come first and the
/// sources rank alike, so the best sheet wins whichever source found it.
fn rank(query: &LyricsQuery, hits: Vec<LyricsHit>, romanizer: &mut Romanizer) -> Vec<LyricsHit> {
    ordered_with_romanizer(query, hits, &[], true, romanizer)
}

/// Whether a new play of the followed track may keep the lookup still running from the last
/// one: only one that `searched` for what the new play asks, and never for a file, whose tags
/// and sidecar are read again on every play.
fn reuses(searched: Option<&LyricsQuery>, query: &LyricsQuery, reads_file: bool) -> bool {
    !reads_file && searched.is_some_and(|searched| searched.asks_same(query))
}

/// Whether two queries ask about the same song and differ at most in its length.
fn same_song(left: &LyricsQuery, right: &LyricsQuery) -> bool {
    left.title == right.title
        && left.artist == right.artist
        && left.album == right.album
        && left.track == right.track
}

/// Whether a sheet on screen is still the one a romanization was started from: the same lines,
/// or the same text.
fn unchanged(now: &music::Lyrics, then: &music::Lyrics) -> bool {
    match (now, then) {
        (music::Lyrics::Synced { lines: now }, music::Lyrics::Synced { lines: then }) => {
            Arc::ptr_eq(now, then)
        }
        (now @ music::Lyrics::Plain { .. }, then @ music::Lyrics::Plain { .. }) => now == then,
        _ => false,
    }
}

fn state_for(hits: &[LyricsHit], instrumental: bool) -> LyricsState {
    match (hits.is_empty(), instrumental) {
        (false, _) => LyricsState::Ready,
        (true, true) => LyricsState::Instrumental,
        (true, false) => LyricsState::Missing,
    }
}

/// Whether playback owns the lookup for `id`: it follows the track and no lookup ahead for it
/// is still waiting to be adopted.
fn adopted(following: Option<&TrackId>, ahead: Option<&TrackId>, id: &TrackId) -> bool {
    following == Some(id) && ahead != Some(id)
}

/// Adds what a later pass of the same lookup gathered to what the earlier one did.
fn absorb(gathered: &mut Gathered, more: Gathered) {
    gathered.answered.extend(more.answered);
    gathered.pending.extend(more.pending);
    gathered.stale |= more.stale;
    if more.revision.is_some() {
        gathered.revision = more.revision;
    }
}

fn query_for(track: &Track, key: Option<TrackKey>) -> LyricsQuery {
    LyricsQuery {
        title: track.name.clone(),
        artist: track.artists.to_string(),
        album: (!track.album.is_empty()).then(|| track.album.to_string()),
        duration: track.duration,
        track: key,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use lyrics::LOCAL;
    use lyrics::romanize::Scripts;
    use music::lyrics_wire::{ONLINE, SOURCES};
    use music::{
        Lyrics as Sheet, LyricsHit, LyricsLane, LyricsLine, LyricsProvider, LyricsQuery, LyricsWord,
    };

    use music::lyrics_wire::{Event, Request, Revision};

    use super::{
        Adoption, Ahead, Found, Offer, PATIENCE, Plan, Play, Verdict, absorb, adopted, choose,
        merge, plays_after, prevails, reuses, same_song, usable_online, weigh,
    };

    const NOW: u64 = 2_000_000_000;
    const HOUR: u64 = 60 * 60;

    #[test]
    fn only_another_play_is_counted() {
        let remote = |uid: &str| Play::Remote {
            device: "kitchen".to_owned(),
            uid: Some(uid.to_owned()),
        };
        // the same play, taken up again when only its length was learned
        assert_eq!(plays_after(4, &Play::Local(7), &Play::Local(7)), 4);
        // the same song begun again, by repeat or by picking it again
        assert_eq!(plays_after(4, &Play::Local(7), &Play::Local(8)), 5);
        assert_eq!(plays_after(4, &remote("a"), &remote("a")), 4);
        assert_eq!(plays_after(4, &remote("a"), &remote("b")), 5);
        assert_eq!(plays_after(4, &Play::Local(7), &remote("a")), 5);
    }

    fn hit(source: &'static str, lyrics: Sheet) -> LyricsHit {
        LyricsHit {
            source,
            lyrics,
            title: "title".to_owned(),
            artist: "artist".to_owned(),
            ..Default::default()
        }
    }

    fn synced(text: &str) -> Sheet {
        Sheet::Synced {
            lines: vec![LyricsLine {
                end: Some(Duration::from_secs(1)),
                text: text.to_owned(),
                ..Default::default()
            }]
            .into(),
        }
    }

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "title".to_owned(),
            artist: "artist".to_owned(),
            ..LyricsQuery::default()
        }
    }

    struct Named(&'static str);

    #[async_trait]
    impl LyricsProvider for Named {
        fn name(&self) -> &'static str {
            self.0
        }

        async fn search(&self, _query: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            Ok(Vec::new())
        }
    }

    fn offer(ranked: Vec<LyricsHit>, quick: bool, done: bool) -> Offer {
        Offer {
            ranked,
            quick,
            done,
            ..Offer::new(Scripts::NONE)
        }
    }

    #[test]
    fn a_reply_replaces_only_its_own_source_and_an_empty_one_takes_nothing_away() {
        let mut hits = vec![
            hit("Kugou", lyrics::plain("old")),
            hit("LrcLib", lyrics::plain("kept")),
        ];
        merge(&query(), &mut hits, vec![hit("Kugou", synced("new"))]);
        merge(&query(), &mut hits, Vec::new());
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|hit| hit.source == "LrcLib"));
        assert!(
            hits.iter()
                .any(|hit| hit.source == "Kugou" && hit.lyrics.synced())
        );
    }

    #[test]
    fn an_instrumental_refresh_cannot_erase_a_usable_sheet() {
        let previous = hit("LrcLib", synced("kept"));
        let mut hits = vec![previous.clone()];
        let mut marker = hit("LrcLib", lyrics::plain(""));
        marker.instrumental = true;
        merge(&query(), &mut hits, vec![marker]);
        assert_eq!(hits, vec![previous]);
        assert!(!lyrics::instrumental(&query(), &hits));
    }

    #[test]
    fn a_slow_file_gets_to_answer_after_the_online_deadline() {
        let mut pending = offer(vec![hit("LrcLib", synced("line"))], false, false);
        pending.reading_file = true;
        assert_eq!(pending.verdict(true), Verdict::Wait);
        pending.reading_file = false;
        assert_eq!(pending.verdict(true), Verdict::Show);
    }

    #[test]
    fn a_cold_lookup_holds_an_ordinary_sheet_until_it_is_due_or_done() {
        let sheet = vec![hit("Kugou", synced("line"))];
        assert_eq!(
            offer(sheet.clone(), false, false).verdict(false),
            Verdict::Wait
        );
        assert_eq!(
            offer(sheet.clone(), false, false).verdict(true),
            Verdict::Show
        );
        assert_eq!(
            offer(sheet.clone(), false, true).verdict(false),
            Verdict::Show
        );
        assert_eq!(offer(sheet, true, false).verdict(false), Verdict::Show);
    }

    #[test]
    fn a_due_lookup_waits_for_its_first_sheet_and_says_when_there_is_none() {
        assert_eq!(offer(Vec::new(), false, false).verdict(true), Verdict::Wait);
        assert_eq!(offer(Vec::new(), true, false).verdict(true), Verdict::Wait);
        assert_eq!(
            offer(Vec::new(), false, true).verdict(false),
            Verdict::Nothing
        );
        let instrumental = Offer {
            instrumental: true,
            ..offer(Vec::new(), false, true)
        };
        assert_eq!(instrumental.verdict(false), Verdict::Show);
    }

    #[test]
    fn a_held_answer_short_of_the_best_kind_is_asked_about_again_only_on_refresh() {
        let found = Found {
            hits: vec![hit("Kugou", lyrics::plain("line"))],
            answered: vec!["Musicat Online"],
            ..Found::default()
        };
        let asked: Vec<Arc<dyn LyricsProvider>> = vec![Arc::new(Named("Musicat Online"))];
        let enabled = ["Kugou"];
        assert!(
            found
                .pending(asked.clone(), &query(), &enabled, false, NOW)
                .is_empty()
        );
        assert_eq!(found.pending(asked, &query(), &enabled, true, NOW).len(), 1);
    }

    #[test]
    fn an_online_lookup_that_did_not_finish_is_asked_about_again() {
        let found = Found {
            hits: vec![hit("Kugou", lyrics::plain("line"))],
            answered: vec!["Kugou"],
            ..Found::default()
        };
        let asked: Vec<Arc<dyn LyricsProvider>> = vec![Arc::new(Named("Musicat Online"))];
        assert_eq!(
            found.pending(asked, &query(), &["Kugou"], false, NOW).len(),
            1
        );
    }

    #[test]
    fn handoff_keeps_the_prefix_and_spends_only_the_remaining_cold_budget() {
        let id = music::TrackId::from("song");
        let started = std::time::Instant::now();
        let lookup = || {
            Some(Ahead {
                id: id.clone(),
                query: timed_query(),
                started,
                offer: Some(offer(vec![timed_hit("Kugou", lined())], false, false)),
                task: gpui::Task::ready(()),
            })
        };
        for (elapsed, left) in [(500, 800), (1500, 0)] {
            let mut ahead = lookup();
            let now = started + Duration::from_millis(elapsed);
            let (adopted, remaining) = Ahead::take_for(&mut ahead, &id, &timed_query(), now);
            assert!(ahead.is_none());
            assert_eq!(remaining, Duration::from_millis(left));
            let prefix = adopted.unwrap().offer.unwrap();
            assert_eq!(prefix.ranked[0].source, "Kugou");
            assert_eq!(
                prefix.verdict(remaining.is_zero()),
                if left == 0 {
                    Verdict::Show
                } else {
                    Verdict::Wait
                }
            );
        }
        let mut ahead = lookup();
        let different = LyricsQuery {
            title: "other take".into(),
            ..timed_query()
        };
        let (discarded, remaining) = Ahead::take_for(&mut ahead, &id, &different, started);
        assert!(discarded.is_none() && ahead.is_none());
        assert_eq!(remaining, PATIENCE);
    }

    #[test]
    fn a_repeat_reuses_only_a_lookup_that_searched_for_its_length() {
        let started = LyricsQuery {
            duration: Duration::from_secs(180),
            ..query()
        };
        // playback learned the length during the first play, which moved the followed query
        let learned = LyricsQuery {
            duration: Duration::from_secs(210),
            ..query()
        };
        assert!(same_song(&started, &learned));
        assert!(!reuses(Some(&started), &learned, false));
        assert!(reuses(Some(&learned), &learned, false));
        assert!(!reuses(None, &learned, false));
    }

    #[test]
    fn a_repeated_file_reads_its_tags_and_sidecar_again() {
        assert!(!reuses(Some(&query()), &query(), true));
        assert!(reuses(Some(&query()), &query(), false));
    }

    /// A synthetic recording of 263 seconds, so sheets can be graded against its length.
    fn timed_query() -> LyricsQuery {
        LyricsQuery {
            duration: Duration::from_secs(263),
            ..query()
        }
    }

    /// Twelve lines of placeholder words, each word timed as a source measured it.
    fn worded() -> Sheet {
        let phrase = [
            (0, 310, "alpha "),
            (370, 820, "bravo "),
            (910, 1430, "charlie "),
            (1520, 2300, "delta"),
        ];
        let lines: Vec<LyricsLine> = (0..12)
            .map(|index| {
                let base = Duration::from_secs(5 + index * 20);
                let words: Vec<LyricsWord> = phrase
                    .iter()
                    .map(|(start, end, text)| LyricsWord {
                        start: base + Duration::from_millis(*start),
                        end: base + Duration::from_millis(*end),
                        text: (*text).to_owned(),
                    })
                    .collect();
                LyricsLine {
                    start: base,
                    end: words.last().map(|word| word.end),
                    text: words.iter().map(|word| word.text.as_str()).collect(),
                    words: Some(words),
                    ..Default::default()
                }
            })
            .collect();
        Sheet::Synced {
            lines: lines.into(),
        }
    }

    fn lined() -> Sheet {
        let Sheet::Synced { lines } = worded() else {
            unreachable!()
        };
        let mut lines = lines.to_vec();
        for line in &mut lines {
            line.words = None;
        }
        Sheet::Synced {
            lines: lines.into(),
        }
    }

    fn timed_hit(source: &'static str, lyrics: Sheet) -> LyricsHit {
        LyricsHit {
            duration: Some(Duration::from_secs(263)),
            ..hit(source, lyrics)
        }
    }

    fn marker(source: &'static str) -> LyricsHit {
        LyricsHit {
            instrumental: true,
            ..timed_hit(source, lyrics::plain(""))
        }
    }

    /// Musicat Online's answer after every core source replied, last checked at `checked`.
    fn complete(hits: Vec<LyricsHit>, checked: u64) -> Found {
        let mut answered = vec![ONLINE];
        answered.extend(SOURCES.iter().copied());
        Found {
            recording: Some(Request::from(&timed_query()).fingerprint()),
            hits,
            answered,
            checked,
            ..Found::default()
        }
    }

    fn asked() -> Vec<Arc<dyn LyricsProvider>> {
        vec![
            Arc::new(Named(LOCAL)),
            Arc::new(Named(ONLINE)),
            Arc::new(Named("Other")),
        ]
    }

    fn names(providers: Vec<Arc<dyn LyricsProvider>>) -> Vec<&'static str> {
        providers.iter().map(|provider| provider.name()).collect()
    }

    fn enabled() -> Vec<&'static str> {
        let mut enabled = SOURCES.to_vec();
        enabled.push("Other");
        enabled
    }

    #[test]
    fn a_sheet_of_the_best_kind_asks_musicat_online_again_once_stale_and_only_on_play() {
        let best = timed_hit("Apple Music", worded());
        assert!(lyrics::excellent(&timed_query(), &best));
        let pending = |found: &Found, refresh| {
            names(found.pending(asked(), &timed_query(), &enabled(), refresh, NOW))
        };
        let fresh = complete(vec![best.clone()], NOW - HOUR);
        assert_eq!(pending(&fresh, true), [LOCAL]);
        let stale = complete(vec![best.clone()], NOW - 7 * HOUR);
        assert_eq!(pending(&stale, true), [LOCAL, ONLINE]);
        // a lookup ahead or for another caller never rechecks
        assert_eq!(pending(&stale, false), [LOCAL]);
        // a stream that did not reach every core source is asked again on the next play
        let partial = Found {
            answered: vec!["Apple Music"],
            ..complete(vec![best.clone()], NOW - HOUR)
        };
        assert_eq!(pending(&partial, true), [LOCAL, ONLINE]);
        // a sheet stored before checks were kept, and a clock that stepped back
        assert_eq!(
            pending(&complete(vec![best.clone()], 0), true),
            [LOCAL, ONLINE]
        );
        assert_eq!(
            pending(&complete(vec![best], NOW + HOUR), true),
            [LOCAL, ONLINE]
        );
    }

    #[test]
    fn a_finished_prefetch_covers_the_same_play_even_for_a_fallback_or_miss() {
        let query = timed_query();
        for hits in [vec![timed_hit("Kugou", lined())], Vec::new()] {
            let mut found = complete(hits, NOW);
            found.prefetched = Some(query.clone());
            let pending = |found: &Found, query: &LyricsQuery, now| {
                names(found.pending(asked(), query, &enabled(), true, now))
            };
            let first = pending(&found, &query, NOW + 180);
            assert!(first.contains(&LOCAL) && !first.contains(&ONLINE));
            let copy = names(found.pending(asked(), &query, &enabled(), false, NOW + 1));
            assert!(!copy.contains(&ONLINE));
            assert!(pending(&found, &query, NOW + 300).contains(&ONLINE));
            let other = LyricsQuery {
                title: "other take".into(),
                ..query.clone()
            };
            assert!(pending(&found, &other, NOW + 1).contains(&ONLINE));
            found.record_delivery(&["Kugou"], None, NOW + 1);
            assert!(pending(&found, &query, NOW + 2).contains(&ONLINE));
        }
    }

    #[test]
    fn a_stale_retry_belongs_to_the_recording_even_without_a_known_sheet() {
        let query = timed_query();
        let corrected = LyricsQuery {
            duration: query.duration + Duration::from_secs(60),
            ..query.clone()
        };
        let reply = |stale| logic::lyrics::Gathered {
            answered: vec![ONLINE],
            stale,
            ..Default::default()
        };
        let mut found = Found::default();
        assert!(found.collect(&query, &[], reply(true), true));
        let now = found.stale.as_ref().unwrap().at;
        for refresh in [false, true] {
            let due = |query| {
                names(found.pending(asked(), query, &enabled(), refresh, now)).contains(&ONLINE)
            };
            assert!(!due(&query));
            assert!(due(&corrected));
        }
        assert!(found.collect(&corrected, &[], reply(true), true));
        assert!(!found.stale.as_ref().unwrap().repeated);
        assert!(found.collect(&corrected, &[], reply(false), true));
        assert!(found.stale.is_none());
    }

    #[test]
    fn stale_delivery_retries_after_the_worker_cooldown_then_backs_off() {
        for sheet in [
            timed_hit("Kugou", worded()),
            marker("Kugou"),
            timed_hit("Kugou", lined()),
        ] {
            let mut found = complete(vec![sheet], NOW - 7 * HOUR);
            let due = |found: &Found, refresh, now| {
                names(found.pending(asked(), &timed_query(), &enabled(), refresh, now))
                    .contains(&ONLINE)
            };
            found.record_delivery(&[ONLINE], Some(&timed_query()), NOW);
            assert_eq!(found.checked, NOW - 7 * HOUR);
            assert!(!due(&found, true, NOW + 74));
            assert!(!due(&found, false, NOW + 75));
            assert!(due(&found, true, NOW + 75));
            assert!(due(&found, true, NOW - 1));
            found.record_delivery(&[ONLINE], Some(&timed_query()), NOW + 75);
            assert!(!due(&found, true, NOW + 150));
            assert!(due(&found, true, NOW + 75 + 15 * 60));
            assert_eq!(found.checked, NOW - 7 * HOUR);
            found.record_delivery(&[ONLINE], None, NOW + HOUR);
            assert_eq!(found.checked, NOW + HOUR);
            assert!(found.stale.is_none());
            // A trial result can arrive even if every core source fails.
            found.record_delivery(&["Kuwo"], None, NOW + HOUR + 1);
            assert!(due(&found, true, NOW + HOUR + 1));
        }
    }

    #[test]
    fn an_instrumental_asks_musicat_online_again_after_a_quarter_hour() {
        let pending = |checked| {
            names(complete(vec![marker("Apple Music")], checked).pending(
                asked(),
                &timed_query(),
                &enabled(),
                true,
                NOW,
            ))
        };
        assert_eq!(pending(NOW - 5 * 60), [LOCAL, "Other"]);
        assert_eq!(pending(NOW - 20 * 60), [LOCAL, ONLINE, "Other"]);
        assert_eq!(pending(NOW + 60), [LOCAL, ONLINE, "Other"]);
    }

    #[test]
    fn a_reply_cannot_replace_a_timed_sheet_with_a_lower_grade() {
        let query = timed_query();
        let best = timed_hit("Apple Music", worded());
        let mut hits = vec![best.clone()];
        merge(&query, &mut hits, vec![timed_hit("Apple Music", lined())]);
        assert_eq!(hits, [best]);
        let synced = timed_hit("Kugou", lined());
        let mut hits = vec![synced.clone()];
        merge(
            &query,
            &mut hits,
            vec![timed_hit("Kugou", lyrics::plain("line"))],
        );
        assert_eq!(hits, [synced]);
        // a better grade still takes its place
        merge(&query, &mut hits, vec![timed_hit("Kugou", worded())]);
        assert!(lyrics::excellent(&query, &hits[0]));
    }

    #[test]
    fn a_reply_of_the_same_grade_keeps_earlier_credits_and_vocal_parts() {
        let query = timed_query();
        let credited = LyricsHit {
            writers: vec!["Writer".to_owned()],
            ..timed_hit("Kugou", lined())
        };
        let mut hits = vec![credited.clone()];
        merge(&query, &mut hits, vec![timed_hit("Kugou", lined())]);
        assert_eq!(hits, [credited]);

        let Sheet::Synced { lines } = lined() else {
            unreachable!()
        };
        let mut lines = lines.to_vec();
        let start = lines[0].start;
        lines[0].secondary.push(LyricsLane {
            start,
            text: "echo".to_owned(),
            ..Default::default()
        });
        let layered = timed_hit(
            "Kugou",
            Sheet::Synced {
                lines: lines.into(),
            },
        );
        let mut hits = vec![layered.clone()];
        merge(&query, &mut hits, vec![timed_hit("Kugou", lined())]);
        assert_eq!(hits, [layered]);
    }

    #[test]
    fn a_reply_cannot_drop_an_instrumental_marker_without_a_usable_sheet() {
        let query = timed_query();
        let mut hits = vec![marker("Kugou")];
        let noise = timed_hit(
            "NetEase",
            Sheet::Synced {
                lines: vec![
                    LyricsLine {
                        text: "AAAA".into(),
                        ..Default::default()
                    };
                    3
                ]
                .into(),
            },
        );
        assert!(!lyrics::eligible(&query, &noise));
        merge(&query, &mut hits, vec![noise]);
        assert!(lyrics::instrumental(&query, &hits));
        merge(
            &query,
            &mut hits,
            vec![timed_hit("Kugou", lyrics::plain(""))],
        );
        assert!(lyrics::instrumental(&query, &hits));
        merge(&query, &mut hits, vec![timed_hit("Kugou", lined())]);
        assert!(!lyrics::instrumental(&query, &hits));
        assert!(hits[0].lyrics.synced());
    }

    /// A file whose tags cannot arrive until the test has promoted the lookup.
    #[derive(Default)]
    struct SlowFile {
        reading: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl LyricsProvider for SlowFile {
        fn name(&self) -> &'static str {
            LOCAL
        }

        async fn search(&self, _: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            self.reading.notify_one();
            self.release.notified().await;
            Ok(vec![timed_hit(LOCAL, lined())])
        }
    }

    #[tokio::test]
    async fn adopting_a_file_lookup_during_the_read_adds_only_the_overdue_recheck() {
        use logic::lyrics::gather;
        use tokio::sync::mpsc::unbounded_channel;

        let id = music::TrackId::Local("file".into());
        let query = timed_query();
        for sheet in [timed_hit("Kugou", worded()), marker("Kugou")] {
            let cached = complete(vec![sheet], NOW - 7 * HOUR);
            let file = Arc::new(SlowFile::default());
            let providers =
                || -> Vec<Arc<dyn LyricsProvider>> { vec![file.clone(), Arc::new(Named(ONLINE))] };
            let (mut plan, first) =
                Plan::first(&cached, providers(), &query, &enabled(), false, NOW);
            assert_eq!(names(first.clone()), [LOCAL]);
            let (tx, mut incoming) = unbounded_channel();
            let task = tokio::spawn(gather(first, query.clone(), tx));
            file.reading.notified().await;
            let promoted = adopted(Some(&id), None, &id);
            file.release.notify_one();
            let mut result = task.await.unwrap().unwrap();
            let (from, hits) = incoming.recv().await.unwrap();
            assert_eq!(from, Some(LOCAL));
            assert_eq!(hits[0].source, LOCAL);

            let more = plan.more(promoted, &cached, providers(), &query, &enabled(), NOW);
            assert_eq!(names(more.clone()), [ONLINE]);
            let (tx, mut replies) = unbounded_channel();
            absorb(&mut result, gather(more, query.clone(), tx).await.unwrap());
            assert_eq!(replies.recv().await.unwrap().0, Some(ONLINE));
            assert!(replies.recv().await.is_none());
            assert!(result.answered.contains(&LOCAL));
            assert!(
                plan.more(promoted, &cached, providers(), &query, &enabled(), NOW)
                    .is_empty()
            );
        }
    }

    #[test]
    fn adoption_during_disk_read_rechecks_once_and_a_skip_does_not() {
        let cached = complete(vec![timed_hit("Kugou", worded())], NOW - 7 * HOUR);
        let query = timed_query();
        let id = music::TrackId::Local("file".into());
        let playing = adopted(Some(&id), None, &id);
        let (mut early, first) = Plan::first(&cached, asked(), &query, &enabled(), playing, NOW);
        assert_eq!(names(first), [LOCAL, ONLINE]);
        assert!(
            early
                .more(true, &cached, asked(), &query, &enabled(), NOW)
                .is_empty()
        );
        let (mut ahead, first) = Plan::first(&cached, asked(), &query, &enabled(), false, NOW);
        assert_eq!(names(first), [LOCAL]);
        assert!(
            ahead
                .more(false, &cached, asked(), &query, &enabled(), NOW)
                .is_empty()
        );

        // An attempted cold source counts even if it failed to answer.
        let cold = Found::default();
        let (mut ahead, first) = Plan::first(&cold, asked(), &query, &enabled(), false, NOW);
        assert!(names(first).contains(&ONLINE));
        assert!(
            ahead
                .more(true, &cold, asked(), &query, &enabled(), NOW)
                .is_empty()
        );
    }

    #[test]
    fn a_recheck_after_adoption_follows_the_permissions_that_hold_then() {
        let stale = complete(vec![timed_hit("Apple Music", worded())], NOW - 7 * HOUR);
        let query = timed_query();
        let enabled = enabled();
        let only_file = || vec![Arc::new(Named(LOCAL)) as Arc<dyn LyricsProvider>];
        // went offline, or stopped letting the file's metadata go online, while it was read
        let (mut plan, first) = Plan::first(&stale, asked(), &query, &enabled, false, NOW);
        assert_eq!(names(first), [LOCAL]);
        assert!(
            plan.more(true, &stale, only_file(), &query, &enabled, NOW)
                .is_empty()
        );
        // came back online while the file was read
        let (mut plan, first) = Plan::first(&stale, only_file(), &query, &enabled, false, NOW);
        assert_eq!(names(first), [LOCAL]);
        assert_eq!(
            names(plan.more(true, &stale, asked(), &query, &enabled, NOW)),
            [ONLINE]
        );
    }

    const HANDLE: &str = "0123456789abcdef0123456789abcdef";
    const RENEWED: &str = "fedcba9876543210fedcba9876543210";

    /// What the worker publishes for `query` after every core source replied, each with the
    /// sheets in `hits` that came from it.
    fn publication(query: &LyricsQuery, handle: &str, hits: &[LyricsHit]) -> Revision {
        let mut body = String::new();
        for source in SOURCES {
            let found = hits
                .iter()
                .filter(|hit| hit.source == *source)
                .cloned()
                .collect();
            body += &(serde_json::to_string(&Event::reply(source, found)).unwrap() + "\n");
        }
        body += "{\"type\":\"done\"}\n";
        Revision::new(Request::from(query).fingerprint(), handle, body.as_bytes()).unwrap()
    }

    /// A worded sheet sung by two voices, with backing vocals and writer credits.
    fn layered() -> LyricsHit {
        let Sheet::Synced { lines } = worded() else {
            unreachable!()
        };
        let mut lines = lines.to_vec();
        lines[1].voice = music::Voice::Counter;
        let start = lines[0].start;
        lines[0].secondary.push(LyricsLane {
            start,
            text: "echo".to_owned(),
            ..Default::default()
        });
        LyricsHit {
            writers: vec!["Writer".to_owned()],
            ..timed_hit(
                "Apple Music",
                Sheet::Synced {
                    lines: lines.into(),
                },
            )
        }
    }

    fn fresh(revision: &Revision) -> logic::lyrics::Gathered {
        let mut answered = vec![ONLINE];
        answered.extend(SOURCES.iter().copied());
        logic::lyrics::Gathered {
            answered,
            revision: Some(revision.clone()),
            ..Default::default()
        }
    }

    #[test]
    fn a_revision_is_offered_only_to_musicat_online_for_its_own_recording() {
        let query = timed_query();
        let best = timed_hit("Apple Music", worded());
        let mut found = Found {
            revision: Some(publication(&query, HANDLE, std::slice::from_ref(&best))),
            ..complete(Vec::new(), NOW)
        };
        assert!(found.prior(&query, &asked()).is_none());
        found.hits.push(best);
        assert!(found.prior(&query, &asked()).is_some());
        let without_online: Vec<Arc<dyn LyricsProvider>> = vec![Arc::new(Named(LOCAL))];
        assert!(found.prior(&query, &without_online).is_none());
        // another take under the same id, or a length the catalog corrected
        let other = LyricsQuery {
            duration: query.duration + Duration::from_secs(1),
            ..query.clone()
        };
        assert!(found.prior(&other, &asked()).is_none());
        assert!(Found::default().prior(&query, &asked()).is_none());
    }

    #[test]
    fn learning_the_duration_does_not_bypass_the_recheck_interval() {
        let query = timed_query();
        let best = timed_hit("Apple Music", worded());
        let found = Found {
            revision: Some(publication(&query, HANDLE, std::slice::from_ref(&best))),
            ..complete(vec![best], NOW - HOUR)
        };
        let pending = |query: &LyricsQuery, refresh| {
            names(found.pending(asked(), query, &enabled(), refresh, NOW))
        };
        assert_eq!(pending(&query, true), [LOCAL]);
        let learned = LyricsQuery {
            duration: query.duration + Duration::from_millis(50),
            ..query
        };
        assert_eq!(pending(&learned, true), [LOCAL]);
        assert!(found.prior(&learned, &asked()).is_none());
    }

    #[test]
    fn an_unchanged_revision_keeps_the_held_sheets_and_their_change_time() {
        let query = timed_query();
        let held = vec![layered()];
        let prior = publication(&query, HANDLE, &held);
        let renewed = publication(&query, RENEWED, &held);
        let adoption = weigh(&query, Some(&prior), &held, renewed.clone());
        assert_eq!(adoption, Adoption::Same(renewed.clone()));
        let mut found = Found {
            revision: Some(prior),
            changed: 3,
            ..complete(held.clone(), NOW)
        };
        assert!(found.adopt(&query, adoption, NOW + 1));
        assert_eq!(found.revision, Some(renewed.clone()));
        assert_eq!((found.changed, found.checked), (3, NOW));
        assert_eq!(found.hits, held);
        // the same revision again needs no write
        assert!(!found.adopt(&query, Adoption::Same(renewed), NOW + 2));
    }

    #[test]
    fn a_new_revision_replaces_the_online_sheets_as_one_set_for_the_next_play() {
        let query = timed_query();
        let file = timed_hit(LOCAL, lined());
        let retired = timed_hit("Kugou", lined());
        let held = vec![timed_hit("Apple Music", worded()), retired, file.clone()];
        let prior = publication(&query, HANDLE, &held[..2]);
        // a correction of the same quality, with its voices and credits, from fewer sources
        let corrected = layered();
        let revision = publication(&query, RENEWED, std::slice::from_ref(&corrected));
        let adoption = weigh(&query, Some(&prior), &held, revision.clone());
        assert_eq!(
            adoption,
            Adoption::Replace(revision.clone(), vec![corrected.clone()])
        );
        let mut found = Found {
            revision: Some(prior),
            ..complete(held, NOW - HOUR)
        };
        assert!(found.adopt(&query, adoption, NOW));
        assert_eq!(found.revision, Some(revision));
        assert_eq!(found.changed, NOW);
        assert_eq!(found.checked, NOW - HOUR);
        // the source the worker no longer has retires, the file's own sheet stays
        assert_eq!(found.hits.len(), 2);
        assert!(found.hits.contains(&file));
        let kept = found.hits.iter().find(|hit| hit.source != LOCAL).unwrap();
        // native timing, voices and credits arrive exactly as published
        assert_eq!(*kept, corrected);
    }

    #[test]
    fn a_higher_scoring_source_without_vocal_parts_cannot_replace_them_even_on_a_304() {
        let query = timed_query();
        let best = layered();
        let candidate = LyricsHit {
            trust: best.trust + 1,
            ..timed_hit("Kugou", worded())
        };
        let mut found = complete(vec![best.clone()], NOW - HOUR);
        found.revision = Some(publication(&query, HANDLE, &found.hits));
        let lower = publication(&query, RENEWED, std::slice::from_ref(&candidate));
        let mut merged = found.hits.clone();
        merge(&query, &mut merged, vec![candidate]);
        assert_eq!(
            weigh(&query, None, &merged, lower.clone()),
            Adoption::Replace(lower.clone(), lower.hits().unwrap())
        );
        for expected in [Adoption::Keep(lower.clone()), Adoption::Same(lower.clone())] {
            let decision = weigh(&query, found.revision.as_ref(), &found.hits, lower.clone());
            assert_eq!(decision, expected);
            found.collect(&query, &merged, fresh(&lower), true);
            found.adopt(&query, decision, NOW);
            assert_eq!(found.hits.as_slice(), std::slice::from_ref(&best));
            assert_eq!(found.revision.as_ref(), Some(&lower));
        }
        // A missing local sheet must be restored even when rediscovery returns the same tag.
        assert!(matches!(
            weigh(&query, Some(&lower), &[], lower.clone()),
            Adoption::Replace(..)
        ));
    }

    #[test]
    fn a_new_exact_duration_does_not_authorize_a_downgrade() {
        let old = timed_query();
        let take = LyricsQuery {
            duration: Duration::from_secs(264),
            ..old.clone()
        };
        let held = vec![timed_hit("Apple Music", worded())];
        let prior = publication(&old, HANDLE, &held);
        let sheet = timed_hit("Kugou", lined());
        let revision = publication(&take, RENEWED, std::slice::from_ref(&sheet));
        assert_eq!(
            weigh(&take, Some(&prior), &held, revision.clone()),
            Adoption::Keep(revision)
        );
        // A complete miss cannot authorize another conditional check.
        let empty = publication(&take, RENEWED, &[]);
        assert_eq!(weigh(&take, Some(&prior), &held, empty), Adoption::Missing);
    }

    #[test]
    fn a_first_revision_never_lowers_sheets_kept_without_one() {
        let query = timed_query();
        let best = timed_hit("Apple Music", worded());
        let lower = publication(&query, HANDLE, &[timed_hit("Apple Music", lined())]);
        assert_eq!(
            weigh(&query, None, std::slice::from_ref(&best), lower.clone()),
            Adoption::Keep(lower)
        );
        let same = publication(&query, HANDLE, std::slice::from_ref(&best));
        assert_eq!(
            weigh(&query, None, std::slice::from_ref(&best), same.clone()),
            Adoption::Replace(same, vec![best])
        );
    }

    #[test]
    fn stale_and_partial_answers_keep_the_revision_and_sheets() {
        let query = timed_query();
        let best = timed_hit("Apple Music", worded());
        let revision = publication(&query, HANDLE, std::slice::from_ref(&best));
        let mut found = Found {
            revision: Some(revision.clone()),
            changed: 9,
            ..complete(vec![best.clone()], NOW - 7 * HOUR)
        };
        // The old timing still ranks equally and can win a per-source merge.
        let mut earlier = best.clone();
        let Sheet::Synced { lines } = &mut earlier.lyrics else {
            unreachable!()
        };
        Arc::make_mut(lines)[0].words.as_mut().unwrap()[1].start -= Duration::from_millis(25);
        let mut merged = found.hits.clone();
        merge(&query, &mut merged, vec![earlier.clone()]);
        assert!(merged == [earlier]);

        let stale = logic::lyrics::Gathered {
            answered: vec![ONLINE, best.source],
            stale: true,
            ..Default::default()
        };
        let partial = logic::lyrics::Gathered {
            answered: vec![best.source],
            ..Default::default()
        };
        for response in [stale, partial] {
            found.collect(&query, &merged, response, true);
            assert_eq!(found.revision.as_ref(), Some(&revision));
            assert_eq!(found.checked, NOW - 7 * HOUR);
            assert!(found.hits.contains(&best));
        }
        assert!(!found.answered.contains(&ONLINE));

        let same = weigh(
            &query,
            found.revision.as_ref(),
            &found.hits,
            revision.clone(),
        );
        assert!(matches!(same, Adoption::Same(_)));
        found.collect(&query, std::slice::from_ref(&best), fresh(&revision), true);
        found.adopt(&query, same, NOW);
        assert!(found.hits.contains(&best));
        assert_eq!(found.changed, 9);
        assert!(found.answered.contains(&ONLINE));
    }

    #[test]
    fn a_later_pass_carries_the_revision_it_received() {
        let revision = publication(&timed_query(), HANDLE, &[]);
        let mut first = logic::lyrics::Gathered::default();
        absorb(&mut first, fresh(&revision));
        assert_eq!(first.revision, Some(revision.clone()));
        absorb(&mut first, logic::lyrics::Gathered::default());
        assert_eq!(first.revision, Some(revision));
    }

    #[test]
    fn an_explicit_copy_recovers_a_missing_sheet_only_after_the_stale_cooldown() {
        let query = timed_query();
        let trial = logic::lyrics::Gathered {
            answered: vec![ONLINE],
            stale: true,
            ..Default::default()
        };
        // an unknown trial supplied the only sheet, so nothing usable was kept
        let mut found = Found::default();
        assert!(found.collect(&query, &[], trial, true));
        let at = found.stale.as_ref().unwrap().at;
        let enabled = enabled();
        assert!(found.recovers(&query, &enabled));
        let copy = |found: &Found, now| {
            let recovering = found.recovers(&query, &enabled);
            names(found.pending(asked(), &query, &enabled, recovering, now)).contains(&ONLINE)
        };
        assert!(!copy(&found, at + 74));
        assert!(copy(&found, at + 75));
        // a lookup ahead never recovers
        assert!(!names(found.pending(asked(), &query, &enabled, false, at + 75)).contains(&ONLINE));
        // a stale replay again backs off, so a copy inside the longer cooldown asks nobody
        let again = logic::lyrics::Gathered {
            answered: vec![ONLINE],
            stale: true,
            ..Default::default()
        };
        found.collect(&query, &[], again, false);
        let at = found.stale.as_ref().unwrap().at;
        assert!(!copy(&found, at + 75));
        assert!(copy(&found, at + 15 * 60));
        // a held sheet, or a stale replay of another take, is not a recovery
        let sheet = Found {
            hits: vec![timed_hit("Kugou", lined())],
            ..found.clone()
        };
        assert!(!sheet.recovers(&query, &enabled));
        let other = LyricsQuery {
            title: "other take".into(),
            ..query.clone()
        };
        assert!(!found.recovers(&other, &enabled));
    }

    #[test]
    fn only_a_followed_track_without_a_lookup_waiting_ahead_is_adopted() {
        let (id, other) = (music::TrackId::from("track"), music::TrackId::from("next"));
        // started for playback, or taken over from the lookup ahead
        assert!(adopted(Some(&id), None, &id));
        assert!(adopted(Some(&id), Some(&other), &id));
        // still ahead, or left behind by a skip, which also drops its task
        assert!(!adopted(Some(&other), Some(&id), &id));
        assert!(!adopted(Some(&id), Some(&id), &id));
        assert!(!adopted(Some(&other), None, &id));
        assert!(!adopted(None, None, &id));
    }

    /// A synthetic answer from Apple Music, last checked online at `checked`.
    fn kept(lyrics: Sheet, checked: u64) -> Found {
        complete(vec![timed_hit("Apple Music", lyrics)], checked)
    }

    #[test]
    fn a_legacy_guest_credit_survives_incomplete_empty_and_weaker_replies() {
        let query = timed_query();
        let mut guest = layered();
        guest.artist = "artist & guest".into();
        assert!(lyrics::excellent(&query, &guest) && !super::same_take(&query, &guest));
        let dir = tempfile::tempdir().unwrap();
        let open = || super::Sheets::new(storage::Cache::at(dir.path().join("cache.sqlite")));
        for (answered, replies) in [
            (vec!["Kugou"], vec![]),
            (vec![ONLINE, guest.source], vec![]),
            (
                vec![ONLINE, guest.source],
                vec![timed_hit(guest.source, lined())],
            ),
        ] {
            let mut held = complete(vec![guest.clone()], NOW - HOUR);
            held.recording = None;
            let mut batch = super::Batch::new(
                &query,
                held.held(&enabled()),
                held.confirmed(&query, &enabled()),
            );
            batch.add(&query, replies);
            let response = logic::lyrics::Gathered {
                answered,
                ..Default::default()
            };
            held.collect(&query, batch.saved(), response, true);
            assert!(held.held(&enabled()).contains(&guest));
            open().save(vec![held.unsaved("guest".into())]);
            let after = Found::from(open().get("guest", &enabled(), None).unwrap());
            let request = Request::from(&query);
            let copy = held
                .unsaved(String::new())
                .offline(request.clone())
                .unwrap();
            let stored = super::Sheets::offline(&copy, &request, &enabled()).unwrap();
            let durable = Found::from(stored);
            assert!(!durable.held(&enabled()).contains(&guest));
            for reading in [super::Reading::Foreground, super::Reading::Maintenance] {
                let (answer, _) =
                    reading.select(&query, Some(durable.clone()), Some(after.clone()));
                let mut answer = answer.unwrap();
                assert_eq!(
                    lyrics::Selection::of(&query, answer.held(&enabled())),
                    lyrics::Selection::of(&query, vec![guest.clone()])
                );
                // The verified answer now matches the fallback's timing, voices and credits.
                let corrected = LyricsHit {
                    source: "Kugou",
                    ..layered()
                };
                let revision = publication(&query, HANDLE, std::slice::from_ref(&corrected));
                answer.refresh(&query, music::lyrics_wire::Background::Fresh(revision), NOW);
                assert_eq!(answer.held(&enabled()), [corrected]);
            }
        }
    }

    #[test]
    fn a_permanent_copy_wins_unless_the_cache_is_better_or_confirmed_fresh_since() {
        let query = timed_query();
        let durable = || Some(kept(worded(), NOW));
        let pick = |cached: Found| {
            let (found, permanent) = choose(&query, durable(), Some(cached));
            (found.unwrap().checked, permanent)
        };
        // the same sheet: an older check, or a later stale replay, leaves the permanent copy
        assert_eq!(pick(kept(worded(), NOW - HOUR)), (NOW, true));
        let replayed = Found {
            stale: Some(super::sheets::Stale {
                recording: Request::from(&query),
                at: NOW + 1,
                repeated: false,
            }),
            ..kept(worded(), NOW + 1)
        };
        assert_eq!(pick(replayed), (NOW, true));
        // a fresh confirmation since then wins
        assert_eq!(pick(kept(worded(), NOW + 1)), (NOW + 1, false));
        // a worse sheet never wins, however fresh
        assert_eq!(pick(kept(lined(), NOW + HOUR)), (NOW, true));
        // a better cached sheet wins over a worse permanent copy, however old
        let (found, permanent) = choose(
            &query,
            Some(kept(lined(), NOW)),
            Some(kept(worded(), NOW - HOUR)),
        );
        assert!(!permanent && found.unwrap().hits[0].lyrics == worded());
        // either alone is taken as it is
        assert!(choose(&query, durable(), None).1);
        assert!(!choose(&query, None, durable()).1);
        assert!(choose(&query, None, None).0.is_none());
    }

    #[test]
    fn a_permanent_copy_is_only_replaced_by_a_better_or_fresher_answer() {
        let query = timed_query();
        let held = kept(worded(), NOW);
        // the same sheet confirmed fresh later takes its place, the same check does not
        assert!(prevails(&query, &kept(worded(), NOW + 1), &held));
        assert!(!prevails(&query, &kept(worded(), NOW), &held));
        // a partial or worse answer keeps the better copy
        assert!(!prevails(&query, &kept(lined(), NOW + HOUR), &held));
        assert!(!prevails(&query, &Found::default(), &held));
        // an older answer of the same quality does not undo a newer one
        assert!(!prevails(&query, &kept(worded(), NOW - HOUR), &held));
        let worse = kept(lined(), NOW + HOUR);
        assert!(prevails(&query, &kept(worded(), NOW), &worse));
    }

    #[test]
    fn a_listed_length_a_second_off_keeps_the_copy_and_another_take_does_not() {
        let held = kept(worded(), NOW);
        let jitter = LyricsQuery {
            duration: Duration::from_millis(264_400),
            ..timed_query()
        };
        assert!(usable_online(&jitter, &held.hits));
        assert!(!prevails(&jitter, &Found::default(), &held));
        let dir = tempfile::tempdir().unwrap();
        let cache = storage::Cache::at(dir.path().join("cache.sqlite"));
        let sheets = super::Sheets::new(cache.clone());
        let mut cached = held.clone();
        cached.revision = Some(publication(&timed_query(), HANDLE, &cached.hits));
        sheets.save(vec![cached.unsaved("song".into())]);
        let cached = Found::from(sheets.get("song", &held.answered, None).unwrap());
        assert!(cached.revision.is_some());
        let mut compatible = cached.clone();
        compatible.restrict(&jitter);
        let copy = compatible
            .unsaved(String::new())
            .offline(Request::from(&jitter))
            .unwrap();
        cache.drop_lyrics_except(0).unwrap();
        assert!(sheets.get("song", &held.answered, None).is_none());
        let reopened =
            super::Sheets::offline(&copy, &Request::from(&jitter), &held.answered).unwrap();
        assert_eq!(reopened.hits, held.hits);
        assert!(reopened.revision.is_none() && reopened.checked == 0);
        assert!(!reopened.answered.contains(&ONLINE));
        // A newer decoder clock cannot evict an exact listing validator.
        let mut listing = kept(worded(), NOW - HOUR);
        listing.revision = Some(publication(&jitter, HANDLE, &listing.hits));
        assert!(choose(&jitter, Some(listing.clone()), Some(cached.clone())).1);
        assert!(!super::can_store(&jitter, &compatible, &listing));

        // The unlabelled studio fallback can play, but cannot be promoted to a live take.
        let live = LyricsQuery {
            title: "title (Live)".into(),
            ..timed_query()
        };
        // A fresh lookup can itself include an unlabelled fallback, even with
        // the exact request fingerprint. Keep it for playback alone.
        let mut exact = Found::default();
        let delivery = logic::lyrics::Gathered {
            answered: vec![ONLINE, held.hits[0].source],
            ..Default::default()
        };
        assert!(exact.collect(&live, &held.hits, delivery, true));
        assert!(exact.hits.is_empty() && exact.fallback == held.hits);
        let mut old = held.clone();
        old.revision = Some(publication(&live, HANDLE, &held.hits));
        assert_eq!(
            weigh(
                &live,
                old.revision.as_ref(),
                &old.hits,
                old.revision.clone().unwrap()
            ),
            Adoption::Missing
        );
        // A cache entry has no in-memory recording key. Both the maintenance
        // read and the queued write restrict it before discovery can start.
        sheets.save(vec![old.unsaved("old".into())]);
        let row = Found::from(sheets.get("old", &old.answered, None).unwrap());
        assert!(row.recording.is_none() && row.revision.is_some());
        let mut attempt = choose(&live, None, Some(row)).0.unwrap();
        assert!(attempt.revision.is_none() && attempt.hits.is_empty());
        attempt.backfill.attempted = NOW + 1;
        attempt.restrict(&live);
        assert_eq!(attempt.backfill.attempted, NOW + 1);
        assert_eq!(attempt.checked, old.checked);
        assert_eq!(attempt.answered, old.answered);

        let encoded = old
            .unsaved(String::new())
            .offline(Request::from(&live))
            .unwrap();
        let old = Found::downloaded(&encoded, &live, &enabled()).unwrap();
        assert!(old.hits.is_empty() && old.fallback == held.hits && old.revision.is_none());
        assert!(matches!(
            super::sync::request_for(&old, &live, true),
            Some(music::lyrics_wire::BackgroundRequest::Backfill)
        ));
        let mut verified = kept(lined(), NOW);
        verified.hits[0].title.clone_from(&live.title);
        assert!(super::can_store(&live, &verified, &old));
        let mut stale = held.clone();
        stale.record_delivery(&[ONLINE], Some(&timed_query()), NOW);
        let mut legacy = held.clone();
        legacy.recording = None;
        for fallback in [cached.clone(), stale, legacy] {
            use super::Reading;
            let (play, _) = Reading::Foreground.select(&live, None, Some(fallback.clone()));
            let mut play = play.unwrap();
            assert!(usable_online(&live, &play.hits));
            let mut fresh = play.clone();
            let mut reply = timed_hit("Apple Music", lyrics::plain("synthetic live lyrics"));
            reply.title.clone_from(&live.title);
            let mut batch = super::Batch::new(
                &live,
                play.held(&enabled()),
                play.confirmed(&live, &enabled()),
            );
            batch.add(&live, vec![reply.clone()]);
            let complete = logic::lyrics::Gathered {
                answered: vec![ONLINE, reply.source],
                ..Default::default()
            };
            assert!(fresh.collect(&live, batch.saved(), complete, true));
            assert_eq!(fresh.hits, [reply]);
            let replay = logic::lyrics::Gathered {
                answered: vec![ONLINE],
                stale: true,
                ..Default::default()
            };
            let held = super::Batch::new(
                &live,
                play.held(&enabled()),
                play.confirmed(&live, &enabled()),
            );
            play.collect(&live, held.saved(), replay, true);
            assert!(play.hits.is_empty() && play.stale.is_some());
            let (missing, _) = Reading::Maintenance.select(&live, None, Some(fallback));
            let missing = missing.unwrap();
            assert!(missing.hits.is_empty() && missing.revision.is_none() && !missing.has_clock());
            assert!(super::sync::request_for(&missing, &live, true).is_some());
        }

        // the same id now plays a take more than a minute longer
        let take = LyricsQuery {
            duration: Duration::from_secs(330),
            ..timed_query()
        };
        assert!(!usable_online(&take, &held.hits));
        assert!(choose(&take, None, Some(cached)).0.unwrap().hits.is_empty());
        let other = complete(
            vec![LyricsHit {
                duration: Some(Duration::from_secs(330)),
                ..hit("Kugou", lined())
            }],
            NOW - HOUR,
        );
        assert!(prevails(&take, &other, &held));
        let (found, permanent) = choose(&take, Some(held), Some(other));
        assert!(!permanent && found.unwrap().hits[0].source == "Kugou");
    }

    #[test]
    fn a_cache_check_survives_reopen_and_an_expired_handle_allows_one_download_recovery() {
        use super::sheets::{Sheets, Target};
        use super::sync::{due, request_for};
        use music::lyrics_wire::{Background, BackgroundRequest};
        let dir = tempfile::tempdir().unwrap();
        let open = || Sheets::new(storage::Cache::at(dir.path().join("cache.sqlite")));
        let query = timed_query();
        let mut found = kept(worded(), NOW - HOUR);
        let revision = publication(&query, HANDLE, &found.hits);
        let target = Target {
            scope: "scope".into(),
            id: music::TrackId::from("track"),
            recording: Request::from(&query),
        };
        found.revision = Some(revision.clone());
        open().save(vec![found.unsaved("track".into())]);
        let mut wrong = target.clone();
        wrong.recording = Request::from(&LyricsQuery::default());
        open().get("track", &found.answered, Some(wrong)).unwrap();
        assert!(open().next("").is_none());
        open().get("track", &found.answered, Some(target)).unwrap();
        let (key, saved) = open().next("").unwrap();
        assert_eq!(saved.recording, Request::from(&query));
        let mut found = Found::from(open().get(&key, &found.answered, None).unwrap());
        assert!(!due(&found, &query, NOW, false));
        assert!(due(&found, &query, NOW, true));
        assert!(
            matches!(request_for(&found, &query, false), Some(BackgroundRequest::Check(r)) if r == revision)
        );
        let other = LyricsQuery {
            duration: Duration::from_secs(331),
            ..query.clone()
        };
        assert!(request_for(&found, &other, false).is_none());
        assert!(found.refresh(&query, Background::Gone, NOW));
        assert!(request_for(&found, &query, false).is_none());
        assert!(matches!(
            request_for(&found, &query, true),
            Some(BackgroundRequest::Backfill)
        ));
        found.backfill.attempted = NOW;
        assert!(!due(&found, &query, NOW + 10, true));
        assert!(due(&found, &query, NOW + 75, false));
        assert!(matches!(
            request_for(&found, &query, true),
            Some(BackgroundRequest::Backfill)
        ));
        found.backfill.completed = NOW;
        assert!(!due(&found, &query, NOW + HOUR, true));
        found.backfill.recover = false;
        assert!(request_for(&found, &query, true).is_none());
        // A successful answer from a legacy worker never needs a background metadata POST.
        let legacy = kept(worded(), NOW - HOUR);
        assert!(request_for(&legacy, &query, true).is_none());
        assert!(super::can_store(&query, &legacy, &found));
        assert!(!super::can_store(&query, &kept(lined(), NOW), &found));
    }

    #[test]
    fn a_same_second_correction_can_replace_only_the_revision_it_checked() {
        let query = timed_query();
        let before = vec![layered()];
        let mut after = before.clone();
        let Sheet::Synced { lines } = &mut after[0].lyrics else {
            unreachable!()
        };
        Arc::make_mut(lines)[0].words.as_mut().unwrap()[0].start += Duration::from_millis(25);
        let old = Found {
            revision: Some(publication(&query, HANDLE, &before)),
            ..complete(before, NOW)
        };
        let mut corrected = old.clone();
        let revision = publication(&query, RENEWED, &after);
        assert!(corrected.adopt(
            &query,
            weigh(&query, old.revision.as_ref(), &old.hits, revision),
            NOW
        ));
        assert!(super::can_store(&query, &corrected, &old));
        assert!(!super::can_store(&query, &old, &corrected));
        let legacy = Found {
            revision: None,
            replaces: None,
            ..corrected.clone()
        };
        assert!(!super::can_store(&query, &legacy, &corrected));
        let mut stale = old;
        stale.checked += 1;
        stale.record_delivery(&[ONLINE], Some(&query), NOW + 2);
        assert!(!super::can_store(&query, &stale, &corrected));
    }
}
