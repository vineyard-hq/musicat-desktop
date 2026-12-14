use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use music::features::TrackClassification;
use music::{ContentKind, Track, TrackId};
use serde::{Deserialize, Serialize};
use storage::Cache;

/// Versioned snapshot prefix for global track classifications, kept independent of any account.
const CACHE_PREFIX: &str = "track-classification-v1/";
/// Maximum number of closest unique unresolved candidates asked online per page.
const MAX_CANDIDATES: usize = 50;
/// Initial lookup plus bounded follow-up polls for ids that remain pending.
const MAX_ATTEMPTS: usize = 3;
/// Per-request timeout for a single classification batch.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Overall time budget across initial classification and pending polls.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(12);
/// How long before a page's whole deadline the online lookup stops, leaving time to reconcile
/// with the cache and hand back the songs already confirmed.
const RECONCILE_MARGIN: Duration = Duration::from_millis(750);
/// Base delay before polling still-pending ids; scales linearly with the attempt number.
const POLL_DELAY: Duration = Duration::from_millis(400);
/// Maximum number of cached track classifications retained on disk.
const CACHE_MAX_ENTRIES: usize = 4_096;
/// Maximum UTF-8 byte budget for cached track classifications on disk.
const CACHE_MAX_BYTES: usize = 512 * 1024;

/// A confirmed song or video verdict persisted in the classification cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Song,
    Video,
}

impl Verdict {
    fn from_content_kind(kind: ContentKind) -> Option<Self> {
        match kind {
            ContentKind::Song => Some(Self::Song),
            ContentKind::Video => Some(Self::Video),
            ContentKind::Unspecified
            | ContentKind::Upload
            | ContentKind::Podcast
            | ContentKind::Unknown => None,
        }
    }
}

/// Runtime bounds for classification resolution and cache retention.
#[derive(Clone, Copy)]
struct Policy {
    max_candidates: usize,
    max_attempts: usize,
    request_timeout: Duration,
    total_timeout: Duration,
    poll_delay: Duration,
    cache_max_entries: usize,
    cache_max_bytes: usize,
    /// When the online lookup stops at the latest, however much of `total_timeout` is left.
    deadline: Option<Instant>,
}

impl Policy {
    const DEFAULT: Self = Self {
        max_candidates: MAX_CANDIDATES,
        max_attempts: MAX_ATTEMPTS,
        request_timeout: REQUEST_TIMEOUT,
        total_timeout: TOTAL_TIMEOUT,
        poll_delay: POLL_DELAY,
        cache_max_entries: CACHE_MAX_ENTRIES,
        cache_max_bytes: CACHE_MAX_BYTES,
        deadline: None,
    };

    /// The default bounds, with the online lookup stopped early enough that a page due back by
    /// `due` still reconciles in time.
    fn due(due: Option<Instant>) -> Self {
        Self {
            deadline: due.map(|due| due - RECONCILE_MARGIN),
            ..Self::DEFAULT
        }
    }
}

/// What classifying a page found: its candidates confirmed as songs, and whether any candidate
/// that could be asked about was left without a verdict. An empty page that is `unanswered` says
/// nothing about videos; the lookup failed, timed out or could not be trusted.
#[derive(Debug)]
pub(super) struct Resolved {
    pub(super) songs: Vec<Track>,
    pub(super) unanswered: bool,
}

/// Monotonic microsecond clock that never moves backward when the system wall clock steps back.
struct MonotonicClock {
    last: AtomicI64,
}

impl MonotonicClock {
    const fn new() -> Self {
        Self {
            last: AtomicI64::new(0),
        }
    }

    fn now_at_least(&self, floor: i64) -> i64 {
        self.advance(wall_micros().max(floor))
    }

    fn advance(&self, wall: i64) -> i64 {
        let mut current = self.last.load(Ordering::Relaxed);
        loop {
            let next = wall.max(current.saturating_add(1));
            match self.last.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }
}

static CLOCK: MonotonicClock = MonotonicClock::new();

// Acquire in observation order before assigning a timestamp. The blocking write
// owns the guard through commit even if the calling playback task is cancelled.
static EXPLICIT_WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One retained writer per application runtime keeps SQLite contention off the
/// page loader. Only lookups that depend on earlier observations wait for a flush.
struct Writer {
    cache: Cache,
    observed: tokio::sync::watch::Sender<()>,
    pending: Arc<std::sync::Mutex<Pending>>,
    sender: tokio::sync::mpsc::Sender<Write>,
    _task: tokio::task::JoinHandle<()>,
}

/// Keep the last observation for each ID, oldest first, while SQLite is busy.
/// A full replacement invalidates older disk entries for displaced IDs.
#[derive(Default)]
struct Pending {
    entries: Vec<(TrackId, Verdict)>,
    reset: bool,
}

impl Pending {
    fn append(&mut self, newer: Vec<(TrackId, Verdict)>) {
        let ids: HashSet<_> = newer.iter().map(|(id, _)| id).collect();
        self.entries.retain(|(id, _)| !ids.contains(id));
        self.entries.extend(newer);
        if self.entries.len() > CACHE_MAX_ENTRIES {
            self.entries.drain(..self.entries.len() - CACHE_MAX_ENTRIES);
            self.reset = true;
        }
    }
}

enum Write {
    Wake,
    Flush(tokio::sync::oneshot::Sender<Flushed>),
}

/// What a flush leaves for the lookup that waited on it: the observations SQLite would not take,
/// which the lookup applies itself, and whether the verdicts on disk can be trusted at all.
#[derive(Debug, Default, PartialEq)]
struct Flushed {
    unsaved: Vec<(TrackId, Verdict)>,
    /// A reset the cache refused leaves verdicts on disk that evicted observations replaced.
    stale: bool,
}

impl Writer {
    fn new(cache: Cache) -> Self {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let pending = Arc::new(std::sync::Mutex::new(Pending::default()));
        let pages = pending.clone();
        let database = cache.clone();
        let task = tokio::spawn(async move {
            let mut backlog = Pending::default();
            while let Some(work) = receiver.recv().await {
                let page = std::mem::take(&mut *pages.lock().expect("classification buffer"));
                backlog.reset |= page.reset;
                backlog.append(page.entries);
                if backlog.reset {
                    let old = cache.clone();
                    if matches!(
                        tokio::task::spawn_blocking(move || old.forget_exactly(CACHE_PREFIX)).await,
                        Ok(Ok(()))
                    ) {
                        backlog.reset = false;
                    }
                }
                // A failed write keeps the latest observations for the next wake and hands
                // them to the waiting lookup, so a cache that refuses writes cannot stall it.
                if !backlog.reset
                    && persist_page(
                        cache.clone(),
                        backlog.entries.clone(),
                        Policy::DEFAULT,
                        |floor| CLOCK.now_at_least(floor),
                    )
                    .await
                {
                    backlog.entries.clear();
                }
                if let Write::Flush(done) = work {
                    let _ = done.send(Flushed {
                        unsaved: backlog.entries.clone(),
                        stale: backlog.reset,
                    });
                }
            }
        });
        Self {
            cache: database,
            pending,
            observed: tokio::sync::watch::channel(()).0,
            sender,
            _task: task,
        }
    }

    /// Waits until every buffered observation is written, and answers what SQLite refused, or
    /// `None` once the writer is gone.
    async fn flush(&self) -> Option<Flushed> {
        let (done, wait) = tokio::sync::oneshot::channel();
        self.sender.send(Write::Flush(done)).await.ok()?;
        wait.await.ok()
    }
}

static WRITER: std::sync::LazyLock<Writer> =
    std::sync::LazyLock::new(|| Writer::new(Cache::standard()));

/// Reuse the same candidates locally if the listener revokes online consent mid-page. With a
/// `wait`, the whole page, cache work included, gives up after it as unanswered.
pub(super) async fn resolve(
    service: Option<Arc<dyn TrackClassification>>,
    candidates: Vec<Track>,
    stop_online: tokio::sync::watch::Receiver<()>,
    wait: Option<Duration>,
) -> Resolved {
    let due = wait.map(|wait| Instant::now() + wait);
    let page = WRITER.resolve_page(service, candidates, stop_online, Policy::due(due));
    let Some(due) = due else {
        return page.await;
    };
    // Only a cache too slow to reconcile in the margin reaches this; nothing is known then.
    tokio::time::timeout_at(due.into(), page)
        .await
        .unwrap_or(Resolved {
            songs: Vec::new(),
            unanswered: true,
        })
}

/// Queue explicit observations in order without awaiting a SQLite write.
pub(super) fn remember(tracks: &[Track]) {
    WRITER.enqueue(tracks);
}

impl Writer {
    fn enqueue(&self, tracks: &[Track]) {
        let entries = observations(tracks);
        if entries.is_empty() {
            return;
        }
        let mut page = self.pending.lock().expect("classification buffer");
        page.append(entries);
        self.observed.send_replace(());
        // A full channel already has a wake or flush that will drain this buffer.
        let _ = self.sender.try_send(Write::Wake);
    }

    async fn resolve_page(
        &self,
        service: Option<Arc<dyn TrackClassification>>,
        candidates: Vec<Track>,
        mut stop_online: tokio::sync::watch::Receiver<()>,
        policy: Policy,
    ) -> Resolved {
        let observations = self.observed.subscribe();
        let flushed = self.flush().await.unwrap_or_default();
        let lookup = resolve_flushed(
            self.cache.clone(),
            service,
            candidates.clone(),
            flushed,
            policy,
        );
        let result = tokio::select! {
            biased;
            _ = stop_online.changed() => None,
            songs = lookup => Some(songs),
        };
        // A lookup that failed stays failed through the reread below, which asks no one.
        let failed = result.as_ref().is_some_and(|songs| songs.unanswered);
        if let Some(songs) = result.and_then(|songs| stable_songs(&observations, songs)) {
            return songs;
        }
        // Consent changed or a newer explicit page arrived during the lookup.
        // Read the committed winners without issuing any more online requests.
        let observations = self.observed.subscribe();
        let flushed = self.flush().await.unwrap_or_default();
        let songs = resolve_flushed(self.cache.clone(), None, candidates, flushed, policy).await;
        // Still moving after a retry: no verdict of this page can be trusted.
        let mut resolved = stable_songs(&observations, songs).unwrap_or(Resolved {
            songs: Vec::new(),
            unanswered: true,
        });
        resolved.unanswered |= failed;
        resolved
    }
}

/// Resolves `candidates` after a flush, reading no verdict from a disk the flush left stale.
async fn resolve_flushed(
    cache: Cache,
    service: Option<Arc<dyn TrackClassification>>,
    candidates: Vec<Track>,
    flushed: Flushed,
    policy: Policy,
) -> Resolved {
    let candidates = with_unsaved(candidates, &flushed.unsaved);
    match flushed.stale {
        false => resolve_in(cache, service, candidates, policy).await,
        true => {
            resolve_with(
                cache,
                service,
                candidates,
                policy,
                |floor| CLOCK.now_at_least(floor),
                // A disk the flush left stale cannot answer, which counts as a failed read.
                |_, _| async {
                    anyhow::bail!("the cache holds verdicts a reset should have removed")
                },
            )
            .await
        }
    }
}

/// Gives each unknown candidate the explicit verdict still waiting to be written for it.
fn with_unsaved(mut candidates: Vec<Track>, unsaved: &[(TrackId, Verdict)]) -> Vec<Track> {
    if unsaved.is_empty() {
        return candidates;
    }
    let unsaved: HashMap<_, _> = unsaved.iter().cloned().collect();
    for track in &mut candidates {
        if track.content_kind != ContentKind::Unknown {
            continue;
        }
        if let Some(verdict) = track.id.as_ref().and_then(|id| unsaved.get(id)) {
            track.content_kind = match verdict {
                Verdict::Song => ContentKind::Song,
                Verdict::Video => ContentKind::Video,
            };
        }
    }
    candidates
}

/// A buffered provider page can supersede even a cache-only read. After one
/// retry the caller leaves the page unresolved instead of looping on writes.
fn stable_songs(
    observations: &tokio::sync::watch::Receiver<()>,
    songs: Resolved,
) -> Option<Resolved> {
    (!observations.has_changed().unwrap_or(true)).then_some(songs)
}

async fn resolve_in(
    cache: Cache,
    service: Option<Arc<dyn TrackClassification>>,
    candidates: Vec<Track>,
    policy: Policy,
) -> Resolved {
    resolve_with(
        cache,
        service,
        candidates,
        policy,
        |floor| CLOCK.now_at_least(floor),
        load_verdicts,
    )
    .await
}

async fn resolve_with<C, R, Fut>(
    cache: Cache,
    service: Option<Arc<dyn TrackClassification>>,
    candidates: Vec<Track>,
    policy: Policy,
    now: C,
    read: R,
) -> Resolved
where
    C: FnOnce(i64) -> i64,
    R: Fn(Cache, Vec<TrackId>) -> Fut,
    Fut: Future<Output = anyhow::Result<HashMap<TrackId, Verdict>>>,
{
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(candidates.len());
    for track in candidates {
        let Some(id) = track.id.clone() else {
            continue;
        };
        if seen.insert(id.clone()) {
            unique.push((id, track));
        }
    }
    if unique.is_empty() {
        return Resolved {
            songs: Vec::new(),
            unanswered: false,
        };
    }

    let mut verdicts = HashMap::new();
    let mut lookup_ids = Vec::new();
    for (id, track) in &unique {
        match track.content_kind {
            ContentKind::Song => {
                verdicts.insert(id.clone(), Verdict::Song);
            }
            ContentKind::Video => {
                verdicts.insert(id.clone(), Verdict::Video);
            }
            ContentKind::Unknown if is_provider_id(id) => {
                lookup_ids.push(id.clone());
            }
            ContentKind::Unspecified
            | ContentKind::Upload
            | ContentKind::Podcast
            | ContentKind::Unknown => {}
        }
    }

    let started = match !lookup_ids.is_empty() && service.is_some() {
        true => Some(next_timestamp(&cache, now).await),
        false => None,
    };

    // Only a lookup that was tried and failed leaves a page unanswered. With no service, a
    // candidate the cache does not know simply has no verdict, as on a provider that never
    // classifies.
    let mut read_failed = false;
    if !lookup_ids.is_empty() {
        match read(cache.clone(), lookup_ids.clone()).await {
            Ok(cached) => verdicts.extend(cached),
            Err(_) => read_failed = true,
        }
    }

    // Every candidate keeps its explicit or cached verdict. Only the closest ones are asked
    // online, since the station has already moved past the whole page.
    let mut pending: Vec<TrackId> = lookup_ids
        .iter()
        .filter(|id| !verdicts.contains_key(*id))
        .take(policy.max_candidates)
        .cloned()
        .collect();

    let mut asked = Vec::new();
    if !pending.is_empty()
        && let (Some(service), Some(started)) = (service, started)
    {
        asked = pending.clone();
        let mut pending_set: HashSet<TrackId> = pending.iter().cloned().collect();
        let mut unsaved = Vec::new();
        let limit = Instant::now() + policy.total_timeout;
        let deadline = policy.deadline.map_or(limit, |due| due.min(limit));

        for attempt in 0..policy.max_attempts {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let budget = remaining.min(policy.request_timeout);
            let Ok(Ok(classified)) = tokio::time::timeout(budget, service.classify(&pending)).await
            else {
                break;
            };

            let mut confirmed = Vec::new();
            for (id, kind) in classified {
                let Some(verdict) = Verdict::from_content_kind(kind) else {
                    continue;
                };
                if pending_set.remove(&id) {
                    confirmed.push((id, verdict));
                }
            }

            if !confirmed.is_empty() {
                if !store_verdicts(cache.clone(), confirmed.clone(), policy, started, None).await {
                    unsaved.extend(confirmed);
                }
                pending.retain(|id| pending_set.contains(id));
            }

            if pending.is_empty() || attempt + 1 >= policy.max_attempts {
                break;
            }

            let delay = policy.poll_delay.saturating_mul((attempt + 1) as u32);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining <= delay {
                break;
            }
            tokio::time::sleep(delay).await;
        }

        // Only the final persisted values can confirm a lookup. A newer explicit
        // verdict may have won a conditional write or arrived during polling.
        for id in &lookup_ids {
            verdicts.remove(id);
        }
        match read(cache, lookup_ids.clone()).await {
            Ok(refreshed) => verdicts.extend(refreshed),
            Err(_) => read_failed = true,
        }
        // A verdict the cache holds now was written after the lookup began and wins.
        // Otherwise an answer the cache refused still counts for this page.
        for (id, verdict) in unsaved {
            verdicts.entry(id).or_insert(verdict);
        }
    }

    let unanswered = read_failed || asked.iter().any(|id| !verdicts.contains_key(id));
    let songs = unique
        .into_iter()
        .filter_map(|(id, mut track)| {
            (verdicts.get(&id) == Some(&Verdict::Song)).then(|| {
                track.content_kind = ContentKind::Song;
                track
            })
        })
        .collect();
    Resolved { songs, unanswered }
}

#[cfg(test)]
async fn remember_in(cache: Cache, tracks: &[Track], policy: Policy) {
    remember_at(cache, tracks, policy, |floor| CLOCK.now_at_least(floor)).await;
}

#[cfg(test)]
async fn remember_at(cache: Cache, tracks: &[Track], policy: Policy, now: impl FnOnce(i64) -> i64) {
    persist_page(cache, observations(tracks), policy, now).await;
}

fn observations(tracks: &[Track]) -> Vec<(TrackId, Verdict)> {
    let mut updates = Vec::new();
    let mut seen = HashSet::new();
    for track in tracks.iter().rev() {
        let (Some(id), Some(verdict)) = (&track.id, Verdict::from_content_kind(track.content_kind))
        else {
            continue;
        };
        if !is_provider_id(id) {
            continue;
        }
        if seen.insert(id) {
            updates.push((id.clone(), verdict));
        }
    }
    updates.reverse();
    updates
}

async fn persist_page(
    cache: Cache,
    entries: Vec<(TrackId, Verdict)>,
    policy: Policy,
    now: impl FnOnce(i64) -> i64,
) -> bool {
    if entries.is_empty() {
        return true;
    }
    let guard = EXPLICIT_WRITES.lock().await;
    let saved_at = next_timestamp(&cache, now).await;
    store_verdicts(cache, entries, policy, saved_at, Some(guard)).await
}

/// Computes a monotonic write timestamp ordered strictly after every cached classification under
/// [`CACHE_PREFIX`], so freshly written verdicts survive trimming even after a backward clock jump.
async fn next_timestamp(cache: &Cache, now: impl FnOnce(i64) -> i64) -> i64 {
    let cache = cache.clone();
    let floor = tokio::task::spawn_blocking(move || cache.max_saved_at(CACHE_PREFIX))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .map_or(0, |max_saved_at| max_saved_at.saturating_add(1));
    now(floor)
}

async fn load_verdicts(
    cache: Cache,
    ids: Vec<TrackId>,
) -> anyhow::Result<HashMap<TrackId, Verdict>> {
    tokio::task::spawn_blocking(move || {
        let keys: Vec<String> = ids.iter().map(cache_key).collect();
        let rows = cache.read_all(&keys, |text| serde_json::from_str::<Verdict>(text).ok())?;
        Ok(ids
            .into_iter()
            .zip(rows)
            .filter_map(|(id, row)| Some((id, row??)))
            .collect())
    })
    .await
    .map_err(anyhow::Error::from)?
}

/// Explicit provider metadata always wins. A delayed lookup may write only if
/// the cache has not been updated since the request started.
async fn store_verdicts(
    cache: Cache,
    entries: Vec<(TrackId, Verdict)>,
    policy: Policy,
    saved_at: i64,
    explicit: Option<tokio::sync::MutexGuard<'static, ()>>,
) -> bool {
    tokio::task::spawn_blocking(move || {
        let rows = entries
            .into_iter()
            .filter_map(|(id, kind)| Some((cache_key(&id), serde_json::to_string(&kind).ok()?)))
            .collect::<Vec<_>>();
        let written = match explicit {
            Some(_guard) => cache.write_all_override(&rows, saved_at),
            None => cache.write_all_newer(&rows, saved_at),
        };
        if written.is_ok() {
            let _ = cache.trim(
                CACHE_PREFIX,
                0,
                policy.cache_max_entries,
                policy.cache_max_bytes,
            );
        }
        written.is_ok()
    })
    .await
    .unwrap_or(false)
}

fn is_provider_id(id: &TrackId) -> bool {
    id.provider().is_some_and(|raw| !raw.is_empty())
}

fn cache_key(id: &TrackId) -> String {
    format!("{CACHE_PREFIX}{id}")
}

fn wall_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_micros().min(i64::MAX as u128) as i64
        })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::*;

    type BatchReply = anyhow::Result<Vec<(TrackId, ContentKind)>>;

    struct ScriptedClassifier {
        calls: Mutex<Vec<Vec<TrackId>>>,
        replies: Mutex<VecDeque<BatchReply>>,
    }

    impl ScriptedClassifier {
        fn new(replies: Vec<BatchReply>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.into()),
            }
        }

        fn recorded_calls(&self) -> Vec<Vec<TrackId>> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    #[async_trait]
    impl TrackClassification for ScriptedClassifier {
        async fn classify(&self, ids: &[TrackId]) -> BatchReply {
            self.calls.lock().expect("calls lock").push(ids.to_vec());
            self.replies
                .lock()
                .expect("replies lock")
                .pop_front()
                .unwrap_or_else(|| Ok(Vec::new()))
        }
    }

    struct HangingClassifier {
        started: Arc<Notify>,
        dropped: Arc<AtomicBool>,
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl TrackClassification for HangingClassifier {
        async fn classify(&self, _ids: &[TrackId]) -> BatchReply {
            let _guard = DropFlag(self.dropped.clone());
            self.started.notify_one();
            std::future::pending::<BatchReply>().await
        }
    }

    struct GatedClassifier {
        started: Arc<Notify>,
        release: Arc<Notify>,
        reply: Mutex<Option<BatchReply>>,
    }

    #[async_trait]
    impl TrackClassification for GatedClassifier {
        async fn classify(&self, _ids: &[TrackId]) -> BatchReply {
            self.started.notify_one();
            self.release.notified().await;
            self.reply
                .lock()
                .expect("reply lock")
                .take()
                .unwrap_or_else(|| Ok(Vec::new()))
        }
    }

    fn temp_cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = Cache::at(dir.path().join("cache.sqlite"));
        (dir, cache)
    }

    fn fast_policy() -> Policy {
        Policy {
            poll_delay: Duration::from_millis(5),
            request_timeout: Duration::from_millis(100),
            total_timeout: Duration::from_millis(400),
            ..Policy::DEFAULT
        }
    }

    fn track(id: &str, kind: ContentKind) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: id.to_owned(),
            playable: true,
            content_kind: kind,
            ..Default::default()
        }
    }

    fn track_ids(tracks: &[Track]) -> Vec<String> {
        tracks
            .iter()
            .filter_map(|track| track.id.as_ref().map(ToString::to_string))
            .collect()
    }

    #[tokio::test]
    async fn fallback_rejects_cached_song_when_a_video_arrives_after_flush() {
        let (_dir, cache) = temp_cache();
        let writer = Writer::new(cache.clone());
        writer.enqueue(&[track("race", ContentKind::Song)]);
        let observations = writer.observed.subscribe();
        assert_eq!(writer.flush().await, Some(Flushed::default()));
        let guard = EXPLICIT_WRITES.lock().await;
        writer.enqueue(&[track("race", ContentKind::Video)]);
        let songs = resolve_in(
            cache,
            None,
            vec![track("race", ContentKind::Unknown)],
            fast_policy(),
        )
        .await;
        assert_eq!(track_ids(&songs.songs), ["race"]);
        assert!(stable_songs(&observations, songs).is_none());
        drop(guard);
        assert_eq!(writer.flush().await, Some(Flushed::default()));
    }

    #[tokio::test]
    async fn writer_retries_failed_video_before_trusting_a_cached_song() {
        let (dir, cache) = temp_cache();
        remember_in(
            cache.clone(),
            &[track("cached", ContentKind::Song)],
            fast_policy(),
        )
        .await;
        let db = rusqlite::Connection::open(dir.path().join("cache.sqlite")).unwrap();
        db.execute_batch("CREATE TRIGGER fail_write BEFORE INSERT ON snapshots BEGIN SELECT RAISE(ABORT, 'busy'); END;").unwrap();
        let writer = Writer::new(cache.clone());
        writer.enqueue(&[track("cached", ContentKind::Video)]);
        let (_stop, changes) = tokio::sync::watch::channel(());
        assert!(
            writer
                .resolve_page(
                    None,
                    vec![track("cached", ContentKind::Unknown)],
                    changes,
                    Policy::DEFAULT,
                )
                .await
                .songs
                .is_empty()
        );
        db.execute_batch("DROP TRIGGER fail_write").unwrap();
        assert_eq!(writer.flush().await, Some(Flushed::default()));
        let id = TrackId::from("cached");
        assert_eq!(
            load_verdicts(cache, vec![id.clone()])
                .await
                .unwrap()
                .get(&id),
            Some(&Verdict::Video)
        );
    }

    #[tokio::test]
    async fn refused_writes_still_resolve_from_cache_buffer_and_service() {
        let (dir, cache) = temp_cache();
        remember_in(
            cache.clone(),
            &[track("cached", ContentKind::Song)],
            fast_policy(),
        )
        .await;
        let db = rusqlite::Connection::open(dir.path().join("cache.sqlite")).unwrap();
        db.execute_batch("CREATE TRIGGER fail_write BEFORE INSERT ON snapshots BEGIN SELECT RAISE(ABORT, 'full'); END;").unwrap();
        let writer = Writer::new(cache);
        writer.enqueue(&[track("buffered", ContentKind::Song)]);
        let service = Arc::new(ScriptedClassifier::new(vec![Ok(vec![(
            TrackId::Provider("online".to_owned()),
            ContentKind::Song,
        )])]));
        let (_stop, changes) = tokio::sync::watch::channel(());
        let songs = writer
            .resolve_page(
                Some(service),
                vec![
                    track("cached", ContentKind::Unknown),
                    track("buffered", ContentKind::Unknown),
                    track("online", ContentKind::Unknown),
                ],
                changes,
                Policy::DEFAULT,
            )
            .await
            .songs;
        assert_eq!(track_ids(&songs), ["cached", "buffered", "online"]);
    }

    #[tokio::test]
    async fn refused_reset_reads_no_verdict_the_evicted_observations_replaced() {
        let (dir, cache) = temp_cache();
        remember_in(
            cache.clone(),
            &[track("evicted", ContentKind::Song)],
            fast_policy(),
        )
        .await;
        let db = rusqlite::Connection::open(dir.path().join("cache.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_write BEFORE INSERT ON snapshots BEGIN SELECT RAISE(ABORT, 'full'); END;
             CREATE TRIGGER fail_delete BEFORE DELETE ON snapshots BEGIN SELECT RAISE(ABORT, 'full'); END;",
        )
        .unwrap();
        let writer = Writer::new(cache);
        writer.enqueue(&[track("evicted", ContentKind::Video)]);
        let newer: Vec<_> = (0..CACHE_MAX_ENTRIES)
            .map(|i| track(&format!("newer{i}"), ContentKind::Song))
            .collect();
        writer.enqueue(&newer);
        let (_stop, changes) = tokio::sync::watch::channel(());
        let songs = writer
            .resolve_page(
                None,
                vec![track("evicted", ContentKind::Unknown)],
                changes,
                Policy::DEFAULT,
            )
            .await
            .songs;
        assert!(songs.is_empty());
    }

    #[tokio::test]
    async fn writer_overflow_keeps_recent_updates_and_evicts_the_oldest_id() {
        let (_dir, cache) = temp_cache();
        let writer = Writer::new(cache.clone());
        for page in 0..32 {
            let tracks: Vec<_> = (0..128)
                .map(|i| track(&format!("id{}", page * 128 + i), ContentKind::Song))
                .collect();
            writer.enqueue(&tracks);
        }
        writer.enqueue(&[track("id0", ContentKind::Video)]);
        writer.enqueue(&[track("extra", ContentKind::Song)]);
        assert_eq!(writer.flush().await, Some(Flushed::default()));
        let ids = ["id0", "id1", "extra"].map(TrackId::from);
        let values = load_verdicts(cache, ids.to_vec()).await.unwrap();
        assert_eq!(values.get(&ids[0]), Some(&Verdict::Video));
        assert!(!values.contains_key(&ids[1]));
        assert_eq!(values.get(&ids[2]), Some(&Verdict::Song));
    }

    #[tokio::test]
    async fn pending_page_keeps_local_songs_when_online_consent_is_revoked() {
        let (_dir, cache) = temp_cache();
        let writer = Arc::new(Writer::new(cache));
        let guard = EXPLICIT_WRITES.lock().await;
        // Exceed the old channel capacity while the writer cannot commit.
        for _ in 0..64 {
            writer.enqueue(&[track("cached", ContentKind::Video)]);
        }
        writer.enqueue(&[track("cached", ContentKind::Song)]);
        drop(guard);
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let service = Arc::new(HangingClassifier {
            started: started.clone(),
            dropped: dropped.clone(),
        });
        let (stop, changes) = tokio::sync::watch::channel(());
        let task = tokio::spawn(async move {
            writer
                .resolve_page(
                    Some(service),
                    vec![
                        track("cached", ContentKind::Unknown),
                        track("pending", ContentKind::Unknown),
                    ],
                    changes,
                    Policy::DEFAULT,
                )
                .await
                .songs
        });
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .expect("online lookup started");
        stop.send_replace(());
        let songs = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(track_ids(&songs), ["cached"]);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn resolve_deduplicates_caps_to_fifty_preserves_order_and_uses_cache() {
        let (_dir, cache) = temp_cache();
        // A candidate past the online cap still keeps the verdict the cache holds for it.
        remember_in(
            cache.clone(),
            &[track("t54", ContentKind::Song)],
            fast_policy(),
        )
        .await;
        let mut candidates = vec![
            track("t0", ContentKind::Unknown),
            track("t0", ContentKind::Unknown),
        ];
        for i in 1..55 {
            candidates.push(track(&format!("t{i}"), ContentKind::Unknown));
        }

        let mut reply = Vec::new();
        for i in 0..50 {
            let kind = match i % 2 == 0 {
                true => ContentKind::Song,
                false => ContentKind::Video,
            };
            reply.push((TrackId::Provider(format!("t{i}")), kind));
        }
        let service = Arc::new(ScriptedClassifier::new(vec![Ok(reply)]));

        let resolved = resolve_in(
            cache.clone(),
            Some(service.clone()),
            candidates.clone(),
            fast_policy(),
        )
        .await
        .songs;

        let calls = service.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].len(), 50);
        assert_eq!(calls[0][0], TrackId::Provider("t0".to_owned()));
        assert_eq!(calls[0][49], TrackId::Provider("t49".to_owned()));

        let expected: Vec<String> = (0..50)
            .filter(|i| i % 2 == 0)
            .chain([54])
            .map(|i| format!("t{i}"))
            .collect();
        assert_eq!(track_ids(&resolved), expected);
        assert!(
            resolved
                .iter()
                .all(|track| track.content_kind == ContentKind::Song)
        );

        // Cached verdicts satisfy a subsequent resolve with no network service.
        let from_cache = resolve_in(cache, None, candidates, fast_policy())
            .await
            .songs;
        assert_eq!(track_ids(&from_cache), expected);
    }

    #[tokio::test]
    async fn only_a_lookup_that_failed_leaves_a_page_unanswered() {
        let (_dir, cache) = temp_cache();
        let page = || vec![track("a", ContentKind::Unknown)];
        // A provider without classification has nothing to ask: no verdict, but no outage.
        let unclassified = resolve_in(cache.clone(), None, page(), fast_policy()).await;
        assert!(unclassified.songs.is_empty() && !unclassified.unanswered);
        let failing = Arc::new(ScriptedClassifier::new(vec![Err(anyhow::anyhow!("503"))]));
        let outage = resolve_in(cache.clone(), Some(failing), page(), fast_policy()).await;
        assert!(outage.songs.is_empty() && outage.unanswered);
        let videos = Arc::new(ScriptedClassifier::new(vec![Ok(vec![(
            TrackId::Provider("a".to_owned()),
            ContentKind::Video,
        )])]));
        let answered = resolve_in(cache, Some(videos), page(), fast_policy()).await;
        assert!(answered.songs.is_empty() && !answered.unanswered);
    }

    #[tokio::test]
    async fn a_page_due_soon_keeps_its_confirmed_songs_while_the_lookup_hangs() {
        let (_dir, cache) = temp_cache();
        remember_in(
            cache.clone(),
            &[track("known", ContentKind::Song)],
            fast_policy(),
        )
        .await;
        let hanging: Arc<dyn TrackClassification> = Arc::new(HangingClassifier {
            started: Arc::new(Notify::new()),
            dropped: Arc::new(AtomicBool::new(false)),
        });
        // The lookup's own budget is long; the page is due back first.
        let policy = Policy {
            request_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(10),
            deadline: Some(Instant::now() + Duration::from_millis(200)),
            ..fast_policy()
        };
        let page = vec![
            track("known", ContentKind::Unknown),
            track("slow", ContentKind::Unknown),
        ];
        let resolved = tokio::time::timeout(
            Duration::from_secs(3),
            resolve_in(cache, Some(hanging), page, policy),
        )
        .await
        .expect("the lookup stops at the page's deadline");
        assert_eq!(track_ids(&resolved.songs), ["known"]);
        assert!(resolved.unanswered);
    }

    #[tokio::test]
    async fn resolve_polls_pending_ids_within_attempt_limit() {
        let (_dir, cache) = temp_cache();
        let candidates = vec![
            track("a", ContentKind::Unknown),
            track("b", ContentKind::Unknown),
            track("c", ContentKind::Unknown),
        ];
        let service = Arc::new(ScriptedClassifier::new(vec![
            Ok(vec![(TrackId::Provider("a".to_owned()), ContentKind::Song)]),
            Ok(vec![(TrackId::Provider("b".to_owned()), ContentKind::Song)]),
            Ok(Vec::new()),
        ]));

        let resolved = resolve_in(cache, Some(service.clone()), candidates, fast_policy())
            .await
            .songs;
        assert_eq!(track_ids(&resolved), vec!["a", "b"]);

        let calls = service.recorded_calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            vec![
                TrackId::Provider("a".to_owned()),
                TrackId::Provider("b".to_owned()),
                TrackId::Provider("c".to_owned()),
            ]
        );
        assert_eq!(
            calls[1],
            vec![
                TrackId::Provider("b".to_owned()),
                TrackId::Provider("c".to_owned()),
            ]
        );
        assert_eq!(calls[2], vec![TrackId::Provider("c".to_owned())]);
    }

    #[tokio::test]
    async fn resolve_returns_partial_results_on_error_and_cancels_cleanly() {
        let (_dir, cache) = temp_cache();
        let candidates = vec![
            track("a", ContentKind::Unknown),
            track("b", ContentKind::Unknown),
        ];
        let service = Arc::new(ScriptedClassifier::new(vec![
            Ok(vec![(TrackId::Provider("a".to_owned()), ContentKind::Song)]),
            Err(anyhow::anyhow!("transient failure")),
        ]));

        let resolved = resolve_in(cache.clone(), Some(service), candidates, fast_policy())
            .await
            .songs;
        assert_eq!(track_ids(&resolved), vec!["a"]);

        // Dropping an in-flight resolve immediately drops the underlying classify future.
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let hanging: Arc<dyn TrackClassification> = Arc::new(HangingClassifier {
            started: started.clone(),
            dropped: dropped.clone(),
        });
        let handle = tokio::spawn(resolve_in(
            cache,
            Some(hanging),
            vec![track("b", ContentKind::Unknown)],
            Policy {
                request_timeout: Duration::from_secs(10),
                total_timeout: Duration::from_secs(10),
                ..fast_policy()
            },
        ));
        started.notified().await;
        handle.abort();
        let _ = handle.await;
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn remember_overrides_stale_cache_and_ignores_non_explicit_kinds() {
        let (_dir, cache) = temp_cache();
        let policy = fast_policy();

        remember_in(
            cache.clone(),
            &[
                track("a", ContentKind::Video),
                track("b", ContentKind::Song),
            ],
            policy,
        )
        .await;

        remember_in(
            cache.clone(),
            &[
                track("a", ContentKind::Song),
                track("b", ContentKind::Video),
                track("c", ContentKind::Unknown),
                track("d", ContentKind::Unspecified),
                track("e", ContentKind::Upload),
            ],
            policy,
        )
        .await;

        let candidates = vec![
            track("a", ContentKind::Unknown),
            track("b", ContentKind::Unknown),
            track("c", ContentKind::Unknown),
            track("d", ContentKind::Unknown),
            track("e", ContentKind::Unknown),
        ];
        let resolved = resolve_in(cache, None, candidates, policy).await.songs;
        assert_eq!(track_ids(&resolved), vec!["a"]);
    }

    #[tokio::test]
    async fn resolve_reconciles_delayed_race_against_cache_and_preserves_metadata_priority() {
        let (_dir, cache) = temp_cache();
        let policy = Policy {
            request_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(5),
            ..fast_policy()
        };

        // Pre-seed opposing cached verdicts for tracks that carry explicit input metadata.
        remember_in(
            cache.clone(),
            &[
                track("explicit_song", ContentKind::Video),
                track("explicit_video", ContentKind::Song),
            ],
            policy,
        )
        .await;

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let service: Arc<dyn TrackClassification> = Arc::new(GatedClassifier {
            started: started.clone(),
            release: release.clone(),
            reply: Mutex::new(Some(Ok(vec![(
                TrackId::Provider("raced".to_owned()),
                ContentKind::Song,
            )]))),
        });

        let candidates = vec![
            track("explicit_song", ContentKind::Song),
            track("explicit_video", ContentKind::Video),
            track("raced", ContentKind::Unknown),
        ];
        let handle = tokio::spawn(resolve_in(cache.clone(), Some(service), candidates, policy));

        started.notified().await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        remember_in(cache.clone(), &[track("raced", ContentKind::Video)], policy).await;
        release.notify_one();

        let resolved = handle.await.expect("resolve task").songs;
        assert_eq!(track_ids(&resolved), vec!["explicit_song"]);

        // Persistent cache still reflects the newer explicit Video verdict.
        let from_cache = resolve_in(
            cache,
            None,
            vec![track("raced", ContentKind::Unknown)],
            policy,
        )
        .await
        .songs;
        assert!(from_cache.is_empty());
    }

    #[tokio::test]
    async fn resolve_skips_non_unknown_and_non_provider_candidates() {
        let (_dir, cache) = temp_cache();
        let candidates = vec![
            track("explicit_song", ContentKind::Song),
            track("explicit_video", ContentKind::Video),
            track("unspecified", ContentKind::Unspecified),
            track("upload", ContentKind::Upload),
            track("podcast", ContentKind::Podcast),
            Track {
                id: Some(TrackId::Local(std::path::PathBuf::from("/music/a.flac"))),
                name: "local".to_owned(),
                playable: true,
                content_kind: ContentKind::Unknown,
                ..Default::default()
            },
            Track {
                id: Some(TrackId::Station("https://radio.example/stream".to_owned())),
                name: "station".to_owned(),
                playable: true,
                content_kind: ContentKind::Unknown,
                ..Default::default()
            },
            Track {
                id: Some(TrackId::outside("youtube", "ext1")),
                name: "outside".to_owned(),
                playable: true,
                content_kind: ContentKind::Unknown,
                ..Default::default()
            },
            track("", ContentKind::Unknown),
            track("unknown_provider", ContentKind::Unknown),
        ];
        let service = Arc::new(ScriptedClassifier::new(vec![Ok(vec![(
            TrackId::Provider("unknown_provider".to_owned()),
            ContentKind::Song,
        )])]));

        let resolved = resolve_in(cache, Some(service.clone()), candidates, fast_policy())
            .await
            .songs;
        assert_eq!(
            service.recorded_calls(),
            vec![vec![TrackId::Provider("unknown_provider".to_owned())]]
        );
        assert_eq!(
            track_ids(&resolved),
            vec!["explicit_song", "unknown_provider"]
        );
    }

    #[tokio::test]
    async fn resolve_does_not_admit_stale_song_when_reconciliation_read_fails() {
        let (_dir, cache) = temp_cache();
        let policy = Policy {
            request_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(5),
            ..fast_policy()
        };

        // Pre-seed a cached song that will be invalidated while the network request is in flight.
        remember_in(
            cache.clone(),
            &[track("cached_song", ContentKind::Song)],
            policy,
        )
        .await;

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let service: Arc<dyn TrackClassification> = Arc::new(GatedClassifier {
            started: started.clone(),
            release: release.clone(),
            reply: Mutex::new(Some(Ok(vec![(
                TrackId::Provider("raced".to_owned()),
                ContentKind::Song,
            )]))),
        });

        let candidates = vec![
            track("explicit_song", ContentKind::Song),
            track("cached_song", ContentKind::Unknown),
            track("raced", ContentKind::Unknown),
        ];
        let handle = tokio::spawn(resolve_with(
            cache.clone(),
            Some(service),
            candidates,
            policy,
            |floor| CLOCK.now_at_least(floor),
            // The first read sees the cache, the reconciling one fails.
            {
                let read = AtomicBool::new(false);
                move |cache, ids| {
                    let first = !read.swap(true, Ordering::SeqCst);
                    async move {
                        match first {
                            true => load_verdicts(cache, ids).await,
                            false => Err(anyhow::anyhow!("transient cache read failure")),
                        }
                    }
                }
            },
        ));

        started.notified().await;
        remember_in(
            cache.clone(),
            &[
                track("cached_song", ContentKind::Video),
                track("raced", ContentKind::Video),
            ],
            policy,
        )
        .await;
        release.notify_one();

        let resolved = handle.await.expect("resolve task").songs;
        assert_eq!(track_ids(&resolved), vec!["explicit_song"]);

        let from_cache = resolve_in(
            cache,
            None,
            vec![
                track("cached_song", ContentKind::Unknown),
                track("raced", ContentKind::Unknown),
            ],
            policy,
        )
        .await
        .songs;
        assert!(from_cache.is_empty());
    }

    #[tokio::test]
    async fn explicit_writes_commit_in_observation_order() {
        let (_dir, cache) = temp_cache();
        let policy = fast_policy();
        let older = [track("same", ContentKind::Song)];
        let newer = [track("same", ContentKind::Video)];
        // Poll both writers in a known order before the first blocking write finishes.
        tokio::join!(
            biased;
            remember_in(cache.clone(), &older, policy),
            remember_in(cache.clone(), &newer, policy),
        );
        let id = TrackId::Provider("same".to_owned());
        let saved = load_verdicts(cache, vec![id.clone()]).await.unwrap();
        assert!(matches!(saved.get(&id), Some(Verdict::Video)));
    }

    #[tokio::test]
    async fn remember_overrides_stale_song_after_backward_wall_clock_and_blocks_stale_resolve() {
        let (_dir, cache) = temp_cache();
        let policy = Policy {
            request_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(5),
            ..fast_policy()
        };

        // Simulate a stale Song written before a backward wall-clock jump (future timestamp).
        let future_track = TrackId::Provider("future_song".to_owned());
        cache
            .write(&cache_key(&future_track), "\"song\"", 9_000_000_000_000_000)
            .expect("seed future song");

        // Explicit Video arriving after the wall clock stepped backward must still replace it.
        remember_at(
            cache.clone(),
            &[track("future_song", ContentKind::Video)],
            policy,
            |floor| 1_000_000_i64.max(floor),
        )
        .await;

        let after_override = resolve_in(
            cache.clone(),
            None,
            vec![track("future_song", ContentKind::Unknown)],
            policy,
        )
        .await
        .songs;
        assert!(after_override.is_empty());

        // Simulate a backward wall-clock jump while a resolve is in flight.
        let clock = Arc::new(MonotonicClock::new());
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let service: Arc<dyn TrackClassification> = Arc::new(GatedClassifier {
            started: started.clone(),
            release: release.clone(),
            reply: Mutex::new(Some(Ok(vec![(
                TrackId::Provider("raced".to_owned()),
                ContentKind::Song,
            )]))),
        });

        let resolve_clock = clock.clone();
        let handle = tokio::spawn(resolve_with(
            cache.clone(),
            Some(service),
            vec![track("raced", ContentKind::Unknown)],
            policy,
            move |floor| resolve_clock.advance(2_000_000_i64.max(floor)),
            load_verdicts,
        ));

        started.notified().await;
        // Wall clock steps backward to 1_000_000, yet monotonic advance stays above 2_000_000.
        remember_at(
            cache.clone(),
            &[track("raced", ContentKind::Video)],
            policy,
            |floor| clock.advance(1_000_000_i64.max(floor)),
        )
        .await;
        release.notify_one();

        let resolved = handle.await.expect("resolve task").songs;
        assert!(resolved.is_empty());

        let from_cache = resolve_in(
            cache,
            None,
            vec![track("raced", ContentKind::Unknown)],
            policy,
        )
        .await
        .songs;
        assert!(from_cache.is_empty());
    }

    #[tokio::test]
    async fn fresh_verdicts_survive_trim_with_full_future_dated_cache() {
        let (_dir, cache) = temp_cache();
        let policy = Policy {
            request_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(5),
            ..fast_policy()
        };

        // Fill the cache to its entry cap with future-dated verdicts from before a clock correction.
        let future_rows: Vec<(String, String)> = (0..CACHE_MAX_ENTRIES)
            .map(|i| {
                (
                    cache_key(&TrackId::Provider(format!("future_{i:04}"))),
                    "\"video\"".to_owned(),
                )
            })
            .collect();
        cache
            .write_all_override(&future_rows, 9_000_000_000_000_000)
            .expect("seed full future cache");

        // After a backward clock correction, a newly confirmed Song must survive trimming and
        // reconciliation.
        let clock = Arc::new(MonotonicClock::new());
        let song_clock = clock.clone();
        let service = Arc::new(ScriptedClassifier::new(vec![Ok(vec![(
            TrackId::Provider("z_fresh_song".to_owned()),
            ContentKind::Song,
        )])]));
        let resolved = resolve_with(
            cache.clone(),
            Some(service),
            vec![track("z_fresh_song", ContentKind::Unknown)],
            policy,
            move |floor| song_clock.advance(1_000_000_i64.max(floor)),
            load_verdicts,
        )
        .await
        .songs;
        assert_eq!(track_ids(&resolved), vec!["z_fresh_song"]);

        let from_cache = resolve_in(
            cache.clone(),
            None,
            vec![track("z_fresh_song", ContentKind::Unknown)],
            policy,
        )
        .await
        .songs;
        assert_eq!(track_ids(&from_cache), vec!["z_fresh_song"]);

        // A newer explicit Video racing against a Song resolve must also survive trimming and win.
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let gated: Arc<dyn TrackClassification> = Arc::new(GatedClassifier {
            started: started.clone(),
            release: release.clone(),
            reply: Mutex::new(Some(Ok(vec![(
                TrackId::Provider("z_raced_video".to_owned()),
                ContentKind::Song,
            )]))),
        });
        let race_clock = clock.clone();
        let handle = tokio::spawn(resolve_with(
            cache.clone(),
            Some(gated),
            vec![track("z_raced_video", ContentKind::Unknown)],
            policy,
            move |floor| race_clock.advance(1_000_001_i64.max(floor)),
            load_verdicts,
        ));

        started.notified().await;
        remember_at(
            cache.clone(),
            &[track("z_raced_video", ContentKind::Video)],
            policy,
            |floor| clock.advance(1_000_002_i64.max(floor)),
        )
        .await;
        release.notify_one();

        let raced_resolved = handle.await.expect("resolve task").songs;
        assert!(raced_resolved.is_empty());

        let raced_id = TrackId::Provider("z_raced_video".to_owned());
        let saved = load_verdicts(cache, vec![raced_id.clone()])
            .await
            .expect("load raced verdict");
        assert_eq!(saved.get(&raced_id), Some(&Verdict::Video));
    }
}
