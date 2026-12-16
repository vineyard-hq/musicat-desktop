//! Reconcile the listener's own copies, one recording at a time. The local cursor is only
//! a scheduling hint. Every check compares the whole current representation, so a missed
//! pass or a reset cannot lose a change and the API never needs a listener's list.

use std::mem::DropGuard;
use std::rc::Rc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use gpui::{App, AsyncApp, Context, Entity, Task, WeakEntity};
use music::lyrics_wire::{Background, BackgroundRequest, ONLINE, Request};
use music::{LyricsQuery, TrackId};
use sha2::{Digest as _, Sha256};
use tokio::task::AbortHandle;

use super::{
    EXCELLENT_RECHECK, Found, Lyrics, STALE_BACKOFF, STALE_RETRY, choose, read_answer,
    usable_online,
};
use crate::downloads::LyricsOwner;
use crate::sheets::{self, Target};
use crate::{Downloads, DownloadsChanged, Network, Reconnected, join};

/// Yield to a cold lookup, and space requests even when many downloads finish together.
const IDLE: Duration = Duration::from_secs(5);
/// Small pause between local reads, including when the listener is offline.
const STEP: Duration = Duration::from_millis(200);
/// One request every 15–25 seconds, including after a cancellation or reconnect.
const SPACING: Duration = Duration::from_secs(15);
/// Empty, confirmed discoveries are worth checking again at most once a day.
const MISS: Duration = Duration::from_secs(24 * 60 * 60);
/// Check each saved revision at most once per pass, even across repeated reconnects.
const INTERVAL: Duration = Duration::from_secs(15 * 60);

/// The one maintenance task belongs to Lyrics. Replacing it cancels network work too.
pub(super) struct Maintenance {
    task: Option<Task<()>>,
    copying: Rc<()>,
    cursor: Cursor,
    pace: Pace,
    /// Resume a completed pass only when due, even if a foreground lookup wakes us.
    next_pass: Option<Instant>,
    active: Option<LyricsOwner>,
}

/// Alternate between downloads and other cached revisions, so neither list can starve the other.
#[derive(Default)]
struct Cursor {
    download: usize,
    after: String,
    cache_turn: bool,
    cache_done: bool,
    reconnect: bool,
}

/// The next local read, before it takes a snapshot of the corresponding download or cache row.
#[derive(Debug, PartialEq)]
enum Read {
    Download(usize),
    Cache,
    End,
}

impl Cursor {
    fn reset(&mut self, reconnect: bool) {
        *self = Self {
            reconnect,
            ..Self::default()
        };
    }

    fn next(&mut self, count: usize, online: bool) -> Read {
        if online && !self.cache_done && (self.cache_turn || self.download >= count) {
            self.cache_turn = false;
            return Read::Cache;
        }
        if self.download < count {
            self.download += 1;
            self.cache_turn = true;
            return Read::Download(self.download - 1);
        }
        self.reset(self.reconnect && !online);
        Read::End
    }
}

/// Back off across the entire service on errors. A burst of wakeups cannot bypass this clock.
#[derive(Default)]
struct Pace {
    failures: u32,
    resume: Option<Instant>,
}

/// A snapshot taken on the foreground thread before reading a single sheet.
struct Visit {
    key: String,
    id: TrackId,
    query: LyricsQuery,
    owner: Option<LyricsOwner>,
    stamp: Option<u64>,
    scope: Option<String>,
}

impl Maintenance {
    pub(super) fn new(
        downloads: &Entity<Downloads>,
        network: &Entity<Network>,
        cx: &mut Context<Lyrics>,
    ) -> Self {
        cx.subscribe(downloads, |this, _, _: &DownloadsChanged, cx| {
            // A different song finishing must not abort a backfill that is still wanted.
            if this.sync.next_pass.take().is_some()
                || this
                    .sync
                    .active
                    .as_ref()
                    .is_some_and(|owner| !this.downloads.read(cx).lyrics_current(owner))
            {
                this.preempt(cx);
            }
        })
        .detach();
        cx.observe(network, |this, network, cx| {
            if network.read(cx).cut_off() {
                this.close_report(cx);
                this.cancel_approval(cx);
                this.preempt(cx);
                this.retry_missing(false, cx);
            }
        })
        .detach();
        cx.subscribe(network, |this, _, _: &Reconnected, cx| {
            this.restart_sync(Some(true), cx);
            this.retry_missing(true, cx);
        })
        .detach();
        Self {
            task: Some(Self::run(cx)),
            copying: Rc::new(()),
            cursor: Cursor::default(),
            pace: Pace::default(),
            next_pass: None,
            active: None,
        }
    }

    /// The Copy task holds a reference until it finishes or the song page cancels it.
    pub(super) fn copying(&self) -> Rc<()> {
        self.copying.clone()
    }

    fn run(cx: &mut Context<Lyrics>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut wait = IDLE + Duration::from_millis(fastrand::u64(0..2000));
            loop {
                cx.background_executor().timer(wait).await;
                let Some(delay) = step(&this, cx).await else {
                    break;
                };
                wait = delay;
            }
        })
    }
}

impl Pace {
    fn delay(&self, now: Instant) -> Duration {
        self.resume
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
    }

    fn start(&mut self, now: Instant) {
        self.resume = Some(now + SPACING + Duration::from_millis(fastrand::u64(0..10_000)));
    }

    fn requested(&mut self, now: Instant, answer: Option<&Background>) {
        // A retired handle affects one recording. Other checks keep their usual spacing.
        let success = matches!(
            answer,
            Some(
                Background::Fresh(_)
                    | Background::Gone
                    | Background::Discovery { stale: false, .. }
            )
        );
        self.failures = match success {
            true => 0,
            false => (self.failures + 1).min(7),
        };
        if self.failures != 0 {
            let backoff = (SPACING * (1 << self.failures)).min(STALE_BACKOFF);
            self.resume = Some(now + backoff);
        }
    }
}

impl Lyrics {
    /// A foreground lookup always has priority. Keep the cursor across skips.
    pub(super) fn preempt(&mut self, cx: &mut Context<Self>) {
        self.sync.active = None;
        self.sync.task = self.enabled.then(|| Maintenance::run(cx));
    }

    /// An offline pass or a sign-in completing restoration cannot consume the reconnect pass.
    pub(super) fn restart_sync(&mut self, reconnect: Option<bool>, cx: &mut Context<Self>) {
        self.sync
            .cursor
            .reset(reconnect.unwrap_or(self.sync.cursor.reconnect));
        self.sync.next_pass = None;
        self.preempt(cx);
    }

    /// Scope is local only. It never accompanies a request to the guest API.
    pub(super) fn sync_scope(&self, cx: &App) -> Option<String> {
        let session = self.session.read(cx);
        if session.local_only() || session.signing_out() {
            return None;
        }
        let scope = (
            session.streaming_slug()?,
            session.guest(),
            session.account_id()?,
        );
        let bytes = serde_json::to_vec(&scope).ok()?;
        Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(bytes)))
    }

    pub(super) fn owner(&self, id: &TrackId, cx: &App) -> Option<LyricsOwner> {
        self.downloads.read(cx).lyrics_owner(id.provider()?)
    }

    fn idle(&self) -> bool {
        self.enabled
            && self.task.is_none()
            && self.ahead.is_none()
            && Rc::strong_count(&self.sync.copying) == 1
    }

    fn online_for_sync(&self, cx: &App) -> bool {
        self.idle()
            && !self.offline_now(cx)
            && self.session.read(cx).streaming_epoch().is_some()
            && self.sync_scope(cx).is_some()
    }

    fn stamp_for(&self, id: &TrackId) -> Option<u64> {
        self.recent
            .iter()
            .find(|(held, _)| held == id)
            .map(|(_, found)| found.stamp)
    }

    /// Reconstruct the public query from the exact request that produced the retained bytes.
    /// Check ownership and source permissions again even for a well-formed disk record.
    fn cached_visit(&self, key: String, target: Target, cx: &App) -> Option<Visit> {
        let id = target.id;
        if id.is_local()
            || id.is_station()
            || target.scope != self.sync_scope(cx)?
            || self.online_key(&id, cx) != key
            || self.owner(&id, cx).is_some()
        {
            return None;
        }
        let mut query = target.recording.clone().into_query().ok()?;
        query.track = self.track_key(&id, cx);
        if Request::from(&query) != target.recording {
            return None;
        }
        Some(Visit {
            key,
            stamp: self.stamp_for(&id),
            id,
            query,
            owner: None,
            scope: Some(target.scope),
        })
    }

    fn download_visit(&self, index: usize, cx: &App) -> Option<Visit> {
        let track = self.downloads.read(cx).lyrics_tracks().get(index)?;
        let id = track.id.as_ref()?;
        if id.is_local() || id.is_station() {
            return None;
        }
        let owner = self.owner(id, cx)?;
        Some(Visit {
            key: self.online_key(id, cx),
            id: id.clone(),
            query: self.query(track, id, cx),
            owner: Some(owner),
            scope: self.sync_scope(cx),
            stamp: self.stamp_for(id),
        })
    }
}

impl Visit {
    fn current(&self, lyrics: &Lyrics, cx: &App) -> bool {
        lyrics.idle()
            && lyrics.sync_scope(cx) == self.scope
            && lyrics.stamp_for(&self.id) == self.stamp
            && (lyrics.following.as_ref() != Some(&self.id)
                || lyrics
                    .following_query
                    .as_ref()
                    .is_some_and(|q| q.asks_same(&self.query)))
            && lyrics.owner(&self.id, cx) == self.owner
            && self
                .owner
                .as_ref()
                .is_none_or(|owner| lyrics.downloads.read(cx).lyrics_current(owner))
            && self.query.track == lyrics.track_key(&self.id, cx)
            && lyrics.online_key(&self.id, cx) == self.key
    }

    /// A missing handle never turns an ordinary cache sweep into a series of metadata uploads.
    /// Only a completed download can be discovered without a foreground request.
    async fn ask(
        &self,
        request: BackgroundRequest,
        found: &mut Found,
        this: &WeakEntity<Lyrics>,
        cx: &mut AsyncApp,
    ) -> Option<anyhow::Result<Background>> {
        if matches!(request, BackgroundRequest::Backfill) {
            let owner = self.owner.as_ref()?;
            found.backfill.attempted = sheets::now();
            let committed = this
                .update(cx, |lyrics, cx| {
                    if !self.current(lyrics, cx)
                        || !lyrics.online_for_sync(cx)
                        || !lyrics
                            .asked(&self.id, cx)
                            .iter()
                            .any(|p| p.name() == ONLINE)
                    {
                        return None;
                    }
                    lyrics.save_offline(owner, &self.query, found, cx)
                })
                .ok()??;
            // Never send metadata until its retry clock is durable. While we waited,
            // the download, permissions or session may have changed.
            let deadline = cx.background_executor().timer(IDLE);
            if !committed_in_time(committed, deadline).await {
                // The write may commit later. Move on without authorizing a late upload.
                return None;
            }
        }
        let request = this
            .update(cx, |lyrics, cx| {
                if !self.current(lyrics, cx) || !lyrics.online_for_sync(cx) {
                    return None;
                }
                let provider = lyrics
                    .asked(&self.id, cx)
                    .into_iter()
                    .find(|p| p.name() == ONLINE)?;
                let query = self.query.clone();
                lyrics.sync.active.clone_from(&self.owner);
                lyrics.sync.pace.start(Instant::now());
                Some(
                    lyrics
                        .io
                        .spawn(async move { provider.background(&query, request).await }),
                )
            })
            .ok()??;
        Some(wait_for(request).await)
    }

    /// Keep a result for a later play without touching the current offer, lock or display.
    fn save(&self, lyrics: &mut Lyrics, found: Found, cx: &mut Context<Lyrics>) {
        if !self.current(lyrics, cx) || !lyrics.online_for_sync(cx) {
            return;
        }
        if let Some(owner) = &self.owner {
            lyrics.save_offline(owner, &self.query, &found, cx);
        }
        if let Some(target) = lyrics.target(&self.id, &self.query, cx) {
            lyrics
                .unsaved
                .push(found.unsaved(self.key.clone()).target(target).refresh());
            lyrics.schedule_save(cx);
        }
        if self.stamp.is_some() {
            lyrics.hold(self.id.clone(), found);
            lyrics.prepare(&self.id, &self.query, cx);
        }
        cx.notify();
    }
}

/// Local reads alternate without building a playlist or holding all its sheets in memory.
enum Next {
    Download(Box<Visit>),
    Cache(sheets::Sheets, String),
    Wait(Duration),
}

impl Lyrics {
    fn next_visit(&mut self, cx: &App) -> Next {
        if !self.idle() || !self.unsaved.is_empty() || write_pending(&mut self.written) {
            return Next::Wait(IDLE);
        }
        if let Some(at) = self.sync.next_pass.take()
            && at > Instant::now()
        {
            self.sync.next_pass = Some(at);
            return Next::Wait(at.saturating_duration_since(Instant::now()));
        }
        let count = self.downloads.read(cx).lyrics_tracks().len();
        let online = self.online_for_sync(cx);
        match self.sync.cursor.next(count, online) {
            Read::Cache => Next::Cache(self.store.clone(), self.sync.cursor.after.clone()),
            Read::Download(index) => self
                .download_visit(index, cx)
                .map_or(Next::Wait(STEP), |visit| Next::Download(Box::new(visit))),
            Read::End => {
                let wait = if self.sync.pace.failures > 0 {
                    STALE_RETRY
                } else {
                    INTERVAL
                };
                self.sync.next_pass = Some(Instant::now() + wait);
                Next::Wait(wait)
            }
        }
    }
}

/// Dropping a Tokio handle detaches its request. Abort it as soon as the GPUI task is
/// cancelled so a foreground lookup never waits for the background deadline.
pub(super) async fn wait_for<T>(
    request: tokio::task::JoinHandle<anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let _abort = DropGuard::new(request.abort_handle(), |handle: AbortHandle| handle.abort());
    join(request).await
}

/// Keep a pending write for the next save to await. A value or a closed channel
/// consumes the receiver, so neither can be polled again by `schedule_save`.
fn write_pending(written: &mut Option<tokio::sync::oneshot::Receiver<()>>) -> bool {
    use tokio::sync::oneshot::error::TryRecvError;

    written.take_if(|done| !matches!(done.try_recv(), Err(TryRecvError::Empty)));
    written.is_some()
}

/// A blocked download queue must not stall unrelated checks or permit a late POST.
async fn committed_in_time(
    committed: tokio::sync::oneshot::Receiver<()>,
    deadline: impl Future<Output = ()> + Unpin,
) -> bool {
    matches!(
        futures::future::select(committed, deadline).await,
        futures::future::Either::Left((Ok(()), _))
    )
}

/// Walk one local row. Returning None stops the loop when the entity is gone.
async fn step(this: &WeakEntity<Lyrics>, cx: &mut AsyncApp) -> Option<Duration> {
    let visit = match this.update(cx, |lyrics, cx| lyrics.next_visit(cx)).ok()? {
        Next::Wait(wait) => return Some(wait),
        Next::Download(visit) => *visit,
        Next::Cache(store, after) => {
            let row = cx
                .background_executor()
                .spawn(async move { store.next(&after) })
                .await;
            let visit = this
                .update(cx, |lyrics, cx| {
                    let Some((key, target)) = row else {
                        lyrics.sync.cursor.cache_done = true;
                        return None;
                    };
                    lyrics.sync.cursor.after.clone_from(&key);
                    lyrics.cached_visit(key, target, cx)
                })
                .ok()?;
            let Some(visit) = visit else {
                return Some(STEP);
            };
            visit
        }
    };
    let (store, known, recent) = this
        .update(cx, |lyrics, _| {
            let recent = lyrics
                .recent
                .iter()
                .find(|(id, _)| id == &visit.id)
                .map(|(_, found)| found.clone());
            (lyrics.store.clone(), lyrics.known(), recent)
        })
        .ok()?;
    let Some((visit, mut found, durable)) = cx
        .background_executor()
        .spawn(async move {
            let saved = read_answer(
                &store,
                &visit.key,
                visit.owner.as_ref(),
                &visit.query,
                &known,
                None,
                super::Reading::Maintenance,
            );
            if saved.unread {
                return None;
            }
            // A freshly completed download may have only a memory copy. The same id can
            // name a different take, so require evidence of which lookup it came from.
            let recent = recent.filter(|held| {
                held.revision
                    .as_ref()
                    .is_some_and(|r| r.matches(&Request::from(&visit.query)))
                    || held
                        .shown
                        .as_ref()
                        .is_some_and(|shown| shown.ranking.query.asks_same(&visit.query))
                    || held
                        .prefetched
                        .as_ref()
                        .is_some_and(|q| q.asks_same(&visit.query))
            });
            let (found, from_disk) = choose(&visit.query, saved.found, recent);
            Some((visit, found.unwrap_or_default(), saved.durable && from_disk))
        })
        .await
    else {
        return Some(STEP);
    };
    let (ready, reconnect) = this
        .update(cx, |lyrics, cx| {
            if !visit.current(lyrics, cx) {
                return (false, false);
            }
            // Promotion is local work. It need not wait for a network connection.
            if !durable && let Some(owner) = &visit.owner {
                lyrics.save_offline(owner, &visit.query, &found, cx);
            }
            (lyrics.online_for_sync(cx), lyrics.sync.cursor.reconnect)
        })
        .ok()?;
    if !ready || !due(&found, &visit.query, sheets::now(), reconnect) {
        return Some(STEP);
    }
    let Some(request) = request_for(&found, &visit.query, visit.owner.is_some()) else {
        return Some(STEP);
    };
    let delay = this
        .update(cx, |lyrics, _| lyrics.sync.pace.delay(Instant::now()))
        .ok()?;
    if !delay.is_zero() {
        cx.background_executor().timer(delay).await;
    }
    let Some(result) = visit.ask(request, &mut found, this, cx).await else {
        return Some(STEP);
    };
    this.update(cx, |lyrics, _| {
        lyrics.sync.active = None;
        lyrics
            .sync
            .pace
            .requested(Instant::now(), result.as_ref().ok())
    })
    .ok()?;
    let Ok(answer) = result else {
        return Some(STEP);
    };
    let changed = cx
        .background_executor()
        .spawn(async move {
            found
                .refresh(&visit.query, answer, sheets::now())
                .then_some((visit, found))
        })
        .await;
    if let Some((visit, found)) = changed {
        this.update(cx, |lyrics, cx| visit.save(lyrics, found, cx))
            .ok()?;
    }
    Some(STEP)
}

/// A cache entry can only send a conditional GET. An unusable revision cannot turn it into
/// a discovery request. A download with no handle can be backfilled on a later pass.
pub(super) fn request_for(
    found: &Found,
    query: &LyricsQuery,
    downloaded: bool,
) -> Option<BackgroundRequest> {
    if let Some(revision) = &found.revision
        && revision.matches(&Request::from(query))
        && usable_online(query, &found.hits)
    {
        return Some(BackgroundRequest::Check(revision.clone()));
    }
    let stale = found
        .stale
        .as_ref()
        .is_some_and(|last| last.recording == Request::from(query));
    (downloaded && (stale || found.backfill.recover || !usable_online(query, &found.hits)))
        .then_some(BackgroundRequest::Backfill)
}

/// A stale playback answer has a separate cooldown, including across restarts.
pub(super) fn due(found: &Found, query: &LyricsQuery, now: u64, reconnect: bool) -> bool {
    let recent = |at: u64, interval: Duration| {
        at != 0
            && now
                .checked_sub(at)
                .is_some_and(|age| age < interval.as_secs())
    };
    // Interrupted attempts and overload earn only the short cooldown. Completed discoveries
    // keep the longer metadata limit, even when the new handle immediately goes away.
    if found.revision.is_none()
        && (recent(found.backfill.attempted, STALE_RETRY)
            || recent(found.backfill.completed, EXCELLENT_RECHECK))
    {
        return false;
    }
    let (since, interval) = match &found.stale {
        Some(stale) if stale.recording == Request::from(query) => (
            stale.at,
            if stale.repeated {
                STALE_BACKOFF
            } else {
                STALE_RETRY
            },
        ),
        _ if !found.answered.contains(&ONLINE) => return true,
        _ if !usable_online(query, &found.hits) => (found.checked, MISS),
        _ if found.revision.is_none() => return found.backfill.recover,
        _ if reconnect => (found.checked, INTERVAL),
        _ => (found.checked, EXCELLENT_RECHECK),
    };
    since == 0
        || now
            .checked_sub(since)
            .is_none_or(|age| age >= interval.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_after_maintenance_never_awaits_a_consumed_receiver() {
        use futures::executor::block_on;
        use tokio::sync::oneshot;

        for completed in [true, false] {
            let (done, first) = oneshot::channel();
            let mut written = Some(first);
            assert!(write_pending(&mut written));
            if completed {
                done.send(()).unwrap();
            } else {
                drop(done);
            }
            assert!(!write_pending(&mut written));

            // The next batch waits for its predecessor just as schedule_save does.
            let (finish, next) = oneshot::channel();
            if let Some(previous) = written.replace(next) {
                let _ = block_on(previous);
            }
            assert!(write_pending(&mut written));
            let previous = written.take().unwrap();
            finish.send(()).unwrap();
            block_on(previous).unwrap();
        }
    }

    #[test]
    fn local_promotion_continues_offline_and_a_reset_cannot_skip_missed_changes() {
        let mut cursor = Cursor {
            reconnect: true,
            ..Cursor::default()
        };
        assert_eq!(cursor.next(2, false), Read::Download(0));
        assert_eq!(cursor.next(2, false), Read::Download(1));
        assert_eq!(cursor.next(2, false), Read::End);
        assert!(cursor.reconnect);
        assert_eq!(cursor.next(2, true), Read::Download(0));
        assert_eq!(cursor.next(2, true), Read::Cache);
        cursor.after = "a".into();
        assert_eq!(cursor.next(2, true), Read::Download(1));
        assert_eq!(cursor.next(2, true), Read::Cache);
        cursor.cache_done = true;
        assert_eq!(cursor.next(2, true), Read::End);
        assert!(!cursor.reconnect);
        assert!(cursor.after.is_empty());
        assert_eq!(cursor.next(0, true), Read::Cache);
        cursor.after = "late".into();
        // Reconnect starts over, independent of a key that no longer exists.
        cursor.reset(true);
        assert_eq!(cursor.next(0, true), Read::Cache);
        assert!(cursor.after.is_empty());
    }

    #[test]
    fn a_delayed_or_failed_commit_never_authorizes_discovery() {
        use futures::executor::block_on;
        use std::future::{pending, ready};
        use tokio::sync::oneshot;

        let (send, receive) = oneshot::channel();
        assert!(!block_on(committed_in_time(receive, ready(()))));
        assert!(send.send(()).is_err());
        let (send, receive) = oneshot::channel();
        drop(send);
        assert!(!block_on(committed_in_time(receive, pending())));
        let (send, receive) = oneshot::channel();
        send.send(()).unwrap();
        assert!(block_on(committed_in_time(receive, pending())));
    }

    #[test]
    fn reconnects_and_cancellation_never_bypass_the_global_backoff() {
        let mut pace = Pace::default();
        let mut now = Instant::now();
        assert_eq!(pace.delay(now), Duration::ZERO);
        pace.start(now);
        assert!(pace.delay(now) >= SPACING);
        for seconds in [30, 60, 120, 240, 480, 900, 900] {
            now += pace.delay(now);
            pace.start(now);
            pace.requested(now, None);
            assert_eq!(pace.delay(now).as_secs(), seconds);
        }
        now += pace.delay(now);
        pace.start(now);
        pace.requested(now, Some(&Background::Gone));
        assert!((SPACING..SPACING + Duration::from_secs(10)).contains(&pace.delay(now)));
        assert_eq!(pace.failures, 0);
    }

    #[test]
    fn metadata_requires_a_download_and_attempts_survive_a_restart_without_certifying_a_check() {
        let query = LyricsQuery {
            title: "Song".into(),
            ..LyricsQuery::default()
        };
        let mut found = Found::default();
        assert!(request_for(&found, &query, false).is_none());
        assert!(matches!(
            request_for(&found, &query, true),
            Some(BackgroundRequest::Backfill)
        ));
        let now = 1_000_000;
        found.backfill.attempted = now;
        let request = Request::from(&query);
        let saved = found
            .unsaved(String::new())
            .backfill(found.backfill)
            .offline(request.clone())
            .unwrap();
        let mut found = Found::from(sheets::Sheets::offline(&saved, &request, &[ONLINE]).unwrap());
        assert_eq!(found.checked, 0);
        assert!(!due(&found, &query, now + STALE_RETRY.as_secs() - 1, false));
        assert!(due(&found, &query, now + STALE_RETRY.as_secs(), false));
        found.backfill.completed = now;
        assert!(!due(&found, &query, now + INTERVAL.as_secs(), false));
        assert!(due(
            &found,
            &query,
            now + EXCELLENT_RECHECK.as_secs(),
            false
        ));
        found.answered.push(ONLINE);
        found.checked = now;
        assert!(!due(&found, &query, now + MISS.as_secs() - 1, false));
        assert!(due(&found, &query, now + MISS.as_secs(), false));
        assert!(due(&found, &query, now - 1, false));
    }

    #[test]
    fn stale_and_repeat_deliveries_keep_their_playback_cooldowns() {
        let query = LyricsQuery::default();
        for (repeated, interval) in [(false, STALE_RETRY), (true, STALE_BACKOFF)] {
            let found = Found {
                stale: Some(sheets::Stale {
                    recording: Request::from(&query),
                    at: 1,
                    repeated,
                }),
                ..Found::default()
            };
            assert!(!due(&found, &query, interval.as_secs(), false));
            assert!(due(&found, &query, interval.as_secs() + 1, false));
        }
    }

    #[tokio::test]
    async fn cancelling_the_wait_aborts_in_flight_work() {
        let (sending, finished) = tokio::sync::oneshot::channel::<()>();
        let request = tokio::spawn(async move {
            let _sending = sending;
            std::future::pending::<anyhow::Result<()>>().await
        });
        {
            let mut waiting = std::pin::pin!(wait_for(request));
            tokio::select! {
                biased;
                _ = &mut waiting => panic!("a held request finished"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(2), finished)
                .await
                .unwrap()
                .is_err()
        );
    }
}
