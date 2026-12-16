//! Serve a complete answer immediately while a single lookup prepares the next one.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use futures::{Stream, StreamExt as _};
use music::LyricsQuery;
use music::lyrics_wire::{Request, Revision};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::flights::{Flights, Output};
use crate::handles::{Handles, Target};
use crate::lookup::Sources;
use crate::server;
use crate::snapshot::{SHORTEST, Snapshot};
use crate::store::{Entry, Key, Store};

/// A busy cache must leave the player's cold lookup budget to the sources.
const READ_LIMIT: Duration = Duration::from_millis(50);
/// Leave provider slots for new songs, including the four-slot trial sources.
const REFRESHES: usize = 2;
/// Avoid hammering a missing source when many guests replay the same stale song.
const RETRY: Duration = Duration::from_secs(60);
const RECENT_ATTEMPTS: usize = 256;
/// Bound the CPU and memory kept after a cold stream is closed.
const PUBLICATIONS: usize = 8;

/// The cache could not be read in time or its check failed, so whether an answer is kept is
/// unknown. Carries no reason, since a client must not learn one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

/// Concurrent readers share a lookup even when persistence is disabled.
#[derive(Clone)]
pub struct Cache {
    sources: Sources,
    store: Option<Store>,
    flights: Flights,
    refreshes: Arc<Semaphore>,
    publications: Arc<Semaphore>,
    attempts: Arc<Mutex<VecDeque<(Key, Instant)>>>,
    handles: Arc<Handles>,
}

impl Cache {
    pub fn new(sources: Sources, store: Option<Store>) -> Self {
        Self {
            sources,
            store,
            flights: Flights::default(),
            refreshes: Arc::new(Semaphore::new(REFRESHES)),
            publications: Arc::new(Semaphore::new(PUBLICATIONS)),
            attempts: Arc::default(),
            handles: Arc::default(),
        }
    }

    /// The opaque handle a guest may later send to `GET /lyrics` for this exact lookup, or
    /// `None` when answers are not kept, since there is then nothing a handle could name.
    pub fn handle(&self, query: &LyricsQuery) -> Option<String> {
        self.store.as_ref()?;
        self.handles.issue(Target {
            key: key(query, &self.sources.names()),
            recording: Request::from(query).fingerprint(),
        })
    }

    /// The current kept answer `handle` names, as a revision, if it is complete and still
    /// fresh. Never asks a source. An unknown, forgotten or malformed handle, a missing, stale
    /// or damaged entry and a worker without a cache all give `Ok(None)` alike. A cache read
    /// that times out or fails, or validation that dies, gives `Unavailable`, since the answer
    /// may well still be there.
    pub async fn revalidate(
        &self,
        handle: &str,
        slot: crate::slots::Slot,
    ) -> Result<Option<(Revision, crate::slots::Slot)>, Unavailable> {
        let Some(store) = self.store.as_ref() else {
            return Ok(None);
        };
        let Some(target) = self.handles.resolve(handle) else {
            return Ok(None);
        };
        let read = tokio::time::timeout(READ_LIMIT, store.get(target.key)).await;
        let Some(entry) = read.ok().and_then(Result::ok).ok_or(Unavailable)? else {
            return Ok(None);
        };
        if !fresh(&entry) {
            return Ok(None);
        }
        let handle = handle.to_owned();
        // Dropping the HTTP handler cannot cancel blocking work. Hand its slot to the
        // validator and return it with the body so it stays held through the transfer.
        tokio::task::spawn_blocking(move || {
            let revision = Revision::new(target.recording, &handle, &entry.body)?;
            Some((revision, slot))
        })
        .await
        .map_err(|_| Unavailable)
    }

    pub fn stream(&self, query: LyricsQuery) -> impl Stream<Item = Bytes> + Send + 'static + use<> {
        let key = key(&query, &self.sources.names());
        let cache = self.clone();
        self.flights
            .subscribe(key, move |out| cache.answer(key, query, out))
    }

    /// Track attempts separately from complete checks. Losing this short cooldown on
    /// restart only lets a guest retry a failed lookup sooner.
    fn begin_refresh(&self, key: Key) -> bool {
        let Ok(mut attempts) = self.attempts.lock() else {
            return false;
        };
        if attempts
            .iter()
            .any(|(id, at)| *id == key && at.elapsed() < RETRY)
        {
            return false;
        }
        attempts.push_front((key, Instant::now()));
        attempts.truncate(RECENT_ATTEMPTS);
        true
    }

    /// A stale miss cannot help this play. Stream the new search just as for a cold lookup.
    /// For a stale sheet, close the response with the stale `Done` before starting any
    /// background work, whether or not a refresh follows. A sheet stored before the stale
    /// marker existed and too large to carry it is looked up live instead.
    async fn answer(self, key: Key, query: LyricsQuery, out: Output) {
        let held = match &self.store {
            Some(store) => match tokio::time::timeout(READ_LIMIT, store.get(key)).await {
                Ok(Ok(entry)) => entry,
                _ => {
                    log::debug!("lyrics-worker: cache read unavailable");
                    None
                }
            },
            None => None,
        };
        let mut refresh = None;
        if let Some(entry) = &held {
            if fresh(entry) {
                out.finish(entry.body.clone());
                return;
            }
            let replay = entry
                .fresh_for
                .and_then(|_| crate::snapshot::replay(&entry.body));
            if entry.fresh_for.is_some() && replay.is_none() {
                log::debug!("lyrics-worker: a stale sheet has no room for its marker");
            }
            if let Some([replies, stale]) = replay {
                out.send(replies);
                out.finish(stale);
                let Ok(slot) = self.refreshes.try_acquire() else {
                    return;
                };
                if !self.begin_refresh(key) {
                    return;
                }
                refresh = Some(slot);
            }
        }

        let done = crate::snapshot::done();
        let replies = server::replies(self.sources.lookup(query.clone()));
        tokio::pin!(replies);
        let mut lines = Vec::new();
        while let Some(line) = replies.next().await {
            if refresh.is_none() {
                out.send(line.clone());
            }
            lines.push(line);
        }
        if refresh.is_none() {
            out.finish(done);
        }

        let Some(store) = self.store else { return };
        let Ok(_slot) = self.publications.try_acquire() else {
            return;
        };
        let expected = held.as_ref().map(|entry| (entry.revision, entry.checked));
        let Ok(Some((body, lifetime))) = tokio::task::spawn_blocking(move || {
            let old = held
                .as_ref()
                .and_then(|entry| Snapshot::read(&query, entry.body.clone()));
            let new = Snapshot::refresh(&query, &lines, old.as_ref())?;
            if let (Some(entry), Some(old)) = (held, old)
                && !new.replaces(&old)
            {
                // All core sources answered. Record the check without giving up the better copy.
                return Some((entry.body, entry.fresh_for));
            }
            let lifetime = (!new.missing()).then(|| new.lifetime().as_secs() as u32);
            Some((new.body, lifetime))
        })
        .await
        else {
            return;
        };
        if store
            .put(key, expected, body, now(), lifetime)
            .await
            .is_err()
        {
            log::warn!("lyrics-worker: cannot save a lyrics lookup");
        }
    }
}

/// The request is evidence, not a recording id. Keep every validated field exactly, even
/// alongside a YouTube id, and isolate changes to the catalogues and ranking policy.
fn key(query: &LyricsQuery, sources: &[&str]) -> Key {
    let bytes = serde_json::to_vec(&("lyrics-v2", sources, Request::from(query)))
        .expect("lyrics requests contain only JSON metadata");
    Sha256::digest(bytes).into()
}

/// Whether `entry` may still be served as it is, without a stale close or a new lookup.
fn fresh(entry: &Entry) -> bool {
    now()
        .checked_sub(entry.checked as u64)
        .is_some_and(|age| age < entry.fresh_for.map(u64::from).unwrap_or(SHORTEST.as_secs()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::server::RESPONSE_LIMIT;
    use async_trait::async_trait;
    use music::lyrics_wire::{Event, SOURCES};
    use music::{LyricsHit, LyricsProvider, TrackKey};
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::*;
    use crate::lookup::{Schedule, Source};
    use crate::snapshot::{done, replay, stale};

    pub(crate) fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Example (Live in London)".into(),
            artist: "Band".into(),
            album: Some("Concert".into()),
            duration: Duration::from_secs(180),
            track: Some(TrackKey {
                provider: "youtube",
                kind: "youtube",
                id: "one".into(),
            }),
        }
    }

    #[test]
    fn the_key_keeps_takes_and_catalogues_separate() {
        let original = query();
        let id = key(&original, SOURCES);
        let previous =
            serde_json::to_vec(&("lyrics-v1", SOURCES, Request::from(&original))).unwrap();
        assert_ne!(id, Key::from(Sha256::digest(previous)));
        let mut other = original.clone();
        other.track.as_mut().unwrap().id = "two".into();
        for distinct in [
            other,
            LyricsQuery {
                title: "Example (Live in Paris)".into(),
                ..query()
            },
            LyricsQuery {
                album: Some("Concert (Spanish)".into()),
                ..query()
            },
            LyricsQuery {
                artist: "Other".into(),
                ..query()
            },
            LyricsQuery {
                duration: original.duration + Duration::from_millis(1),
                ..query()
            },
        ] {
            assert_ne!(id, key(&distinct, SOURCES));
        }
        assert_ne!(id, key(&original, &[SOURCES, &["Kuwo"]].concat()));
    }

    /// One source supplies lyrics, one holds the lookup open, the others return empty.
    struct Fake {
        name: &'static str,
        gate: Arc<Notify>,
        calls: Arc<AtomicUsize>,
        fail: bool,
    }

    #[async_trait]
    impl LyricsProvider for Fake {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn search(&self, query: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.name == SOURCES[1] {
                self.gate.notified().await;
                anyhow::ensure!(!self.fail, "unavailable");
            }
            if self.name != SOURCES[0] {
                return Ok(Vec::new());
            }
            Ok(vec![LyricsHit {
                source: self.name,
                title: query.title.clone(),
                artist: query.artist.clone(),
                lyrics: lyrics::plain("synthetic"),
                ..Default::default()
            }])
        }
    }

    pub(crate) fn worker(store: &Store, fail: bool) -> (Cache, Arc<Notify>, Arc<AtomicUsize>) {
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let sources = SOURCES
            .iter()
            .map(|name| {
                Source::new(Arc::new(Fake {
                    name,
                    gate: gate.clone(),
                    calls: calls.clone(),
                    fail,
                }))
            })
            .collect();
        (
            Cache::new(
                Sources::new(sources, vec![], Schedule::default()),
                Some(store.clone()),
            ),
            gate,
            calls,
        )
    }

    /// What a reader of a stale `body` receives: its replies, then the stale close.
    fn stale_replay(body: &Bytes) -> Vec<Bytes> {
        replay(body).unwrap().to_vec()
    }

    /// The complete stored body of every core source answering, the first with `text`.
    pub(crate) fn sheet(text: &str) -> Bytes {
        let lines: Vec<_> = SOURCES
            .iter()
            .map(|&name| {
                let hits = match name == SOURCES[0] {
                    true => vec![LyricsHit {
                        source: name,
                        title: query().title,
                        artist: query().artist,
                        lyrics: lyrics::plain(text),
                        ..Default::default()
                    }],
                    false => vec![],
                };
                server::line(&Event::reply(name, hits), RESPONSE_LIMIT).unwrap()
            })
            .collect();
        Snapshot::build(&query(), &lines).unwrap().body
    }

    /// Await publication without keeping a subscriber alive.
    pub(crate) async fn settled(cache: &Cache) {
        timeout(Duration::from_secs(5), async {
            while !cache.flights.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn concurrent_misses_stream_once_and_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite");
        let (cache, gate, calls) = worker(&Store::open(&path).unwrap(), false);
        let mut first = Box::pin(cache.stream(query()));
        let early = first.next().await.unwrap();
        let second = cache.stream(query());
        gate.notify_one();
        let mut live = vec![early];
        live.extend(first.collect::<Vec<_>>().await);
        assert_eq!(live.len(), SOURCES.len() + 1);
        assert_eq!(live.last(), Some(&done()));
        assert_eq!(second.collect::<Vec<_>>().await, live);
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());
        drop(cache);

        let (cache, _, calls) = worker(&Store::open(&path).unwrap(), false);
        let warm = cache.stream(query()).collect::<Vec<_>>().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            warm,
            [Snapshot::build(&query(), &live[..SOURCES.len()])
                .unwrap()
                .body]
        );
    }

    #[tokio::test]
    async fn a_late_background_lookup_cannot_overwrite_a_correction() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let id = key(&query(), SOURCES);
        let before = sheet("earlier");
        store
            .put(id, None, before.clone(), 1, Some(60))
            .await
            .unwrap();
        let (cache, gate, calls) = worker(&store, false);
        let replayed = stale_replay(&before);
        assert_eq!(cache.stream(query()).collect::<Vec<_>>().await, replayed);
        // A reader arriving while the refresh is pending shares it and is not held back.
        assert_eq!(cache.stream(query()).collect::<Vec<_>>().await, replayed);
        let seen = store.get(id).await.unwrap().unwrap();
        let correction = sheet("corrected");
        let expected = Some((seen.revision, seen.checked));
        assert!(
            store
                .put(id, expected, correction.clone(), now(), Some(60))
                .await
                .unwrap()
        );
        gate.notify_one();
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());
        assert_eq!(
            cache.stream(query()).collect::<Vec<_>>().await,
            [correction]
        );
    }

    #[tokio::test]
    async fn a_stale_replay_is_marked_and_its_refresh_serves_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let id = key(&query(), SOURCES);
        let before = sheet("earlier");
        store
            .put(id, None, before.clone(), 1, Some(60))
            .await
            .unwrap();
        let (cache, gate, calls) = worker(&store, false);
        gate.notify_one();
        let replayed = cache.stream(query()).collect::<Vec<_>>().await;
        assert_eq!(replayed, stale_replay(&before));
        assert_eq!(replayed.last(), Some(&stale()));
        let mut wire = replayed.concat();
        wire.truncate(wire.len() - stale().len());
        wire.extend_from_slice(&done());
        assert_eq!(wire, before);
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());

        let held = store.get(id).await.unwrap().unwrap();
        assert_ne!(held.body, before);
        assert!(held.body.ends_with(&done()));
        let fresh = cache.stream(query()).collect::<Vec<_>>().await;
        assert_eq!(fresh, [held.body]);
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());
    }

    #[tokio::test]
    async fn a_stale_replay_is_marked_when_no_refresh_slot_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let id = key(&query(), SOURCES);
        let before = sheet("earlier");
        store
            .put(id, None, before.clone(), 1, Some(60))
            .await
            .unwrap();
        let (cache, _, calls) = worker(&store, false);
        let _busy = cache
            .refreshes
            .clone()
            .try_acquire_many_owned(REFRESHES as u32)
            .unwrap();
        assert_eq!(
            cache.stream(query()).collect::<Vec<_>>().await,
            stale_replay(&before)
        );
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.get(id).await.unwrap().unwrap().body, before);
    }

    #[tokio::test]
    async fn a_legacy_sheet_with_no_room_for_the_marker_is_looked_up_live() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let id = key(&query(), SOURCES);
        let empty: Vec<_> = SOURCES[1..]
            .iter()
            .map(|name| server::line(&Event::reply(name, vec![]), RESPONSE_LIMIT).unwrap())
            .collect();
        let rest = empty.iter().map(|line| line.len()).sum::<usize>() + done().len();
        let mut legacy = crate::snapshot::tests::padded(SOURCES[0], RESPONSE_LIMIT - rest).to_vec();
        for line in &empty {
            legacy.extend_from_slice(line);
        }
        legacy.extend_from_slice(&done());
        assert_eq!(legacy.len(), RESPONSE_LIMIT);
        store
            .put(id, None, Bytes::from(legacy), 1, Some(60))
            .await
            .unwrap();

        let (cache, gate, calls) = worker(&store, false);
        gate.notify_one();
        let live = cache.stream(query()).collect::<Vec<_>>().await;
        assert_eq!(live.len(), SOURCES.len() + 1);
        assert_eq!(live.last(), Some(&done()));
        assert!(live.iter().map(Bytes::len).sum::<usize>() <= RESPONSE_LIMIT);
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());
        let held = store.get(id).await.unwrap().unwrap();
        assert!(replay(&held.body).is_some());
    }

    #[tokio::test]
    async fn an_expired_miss_streams_live_but_a_stale_sheet_survives_a_failed_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let id = key(&query(), SOURCES);
        let empty: Vec<_> = SOURCES
            .iter()
            .map(|name| server::line(&Event::reply(name, vec![]), RESPONSE_LIMIT).unwrap())
            .collect();
        let miss = Snapshot::build(&query(), &empty).unwrap();
        store.put(id, None, miss.body, 1, None).await.unwrap();
        let (cache, gate, _) = worker(&store, false);
        gate.notify_one();
        let live = cache.stream(query()).collect::<Vec<_>>().await;
        assert_eq!(live.len(), SOURCES.len() + 1);
        settled(&cache).await;
        let held = store.get(id).await.unwrap().unwrap();
        assert!(held.fresh_for.is_some());

        let stale = Store::open(&dir.path().join("stale.sqlite")).unwrap();
        stale
            .put(id, None, held.body.clone(), 1, held.fresh_for)
            .await
            .unwrap();
        let (cache, gate, calls) = worker(&stale, true);
        let replay = timeout(
            Duration::from_secs(2),
            cache.stream(query()).collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        assert_eq!(replay, stale_replay(&held.body));
        gate.notify_one();
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());
        // The failed refresh leaves a cooldown. The replay is still marked stale.
        assert_eq!(
            cache.stream(query()).collect::<Vec<_>>().await,
            stale_replay(&held.body)
        );
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());
        let still = stale.get(id).await.unwrap().unwrap();
        assert_eq!((still.body, still.checked), (held.body, 1));
    }

    /// `cache` as a worker started without `MUSICAT_LYRICS_CACHE` would hold it.
    pub(crate) fn without_store(cache: Cache) -> Cache {
        Cache {
            store: None,
            ..cache
        }
    }

    impl Cache {
        /// Check the cached body with one request slot, without serving it over HTTP.
        pub(crate) async fn revision(&self, handle: &str) -> Option<Revision> {
            let slot = crate::slots::Slots::new(1)
                .try_take(crate::slots::Class::Foreground)
                .unwrap();
            self.revalidate(handle, slot)
                .await
                .unwrap()
                .map(|(revision, _)| revision)
        }
    }

    /// The cache key of the test query against the test sources.
    pub(crate) fn kept_key() -> Key {
        key(&query(), SOURCES)
    }

    /// The revision a client would derive from `body` for the test query under `handle`.
    pub(crate) fn derived(handle: &str, body: &Bytes) -> Revision {
        Revision::new(Request::from(&query()).fingerprint(), handle, body).unwrap()
    }

    #[tokio::test]
    async fn a_handle_serves_the_kept_answer_without_asking_any_source() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let (cache, gate, calls) = worker(&store, false);
        let handle = cache.handle(&query()).unwrap();
        assert_eq!(cache.handle(&query()).unwrap(), handle);
        // Nothing is kept yet, so the handle names nothing.
        assert!(cache.revision(&handle).await.is_none());
        gate.notify_one();
        cache.stream(query()).collect::<Vec<_>>().await;
        settled(&cache).await;
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());

        let held = store.get(key(&query(), SOURCES)).await.unwrap().unwrap();
        let revision = cache.revision(&handle).await.unwrap();
        assert_eq!(revision, derived(&handle, &held.body));
        assert!(revision.matches(&Request::from(&query())));
        assert!(revision.valid());
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());

        let mut other = query();
        other.title = "Example (Live in Paris)".into();
        let elsewhere = cache.handle(&other).unwrap();
        assert_ne!(elsewhere, handle);
        assert!(cache.revision(&elsewhere).await.is_none());
        assert!(cache.revision(&"A".repeat(32)).await.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), SOURCES.len());
    }

    #[tokio::test]
    async fn a_stale_or_damaged_answer_is_never_served_by_handle() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let id = key(&query(), SOURCES);
        store
            .put(id, None, sheet("earlier"), 1, Some(60))
            .await
            .unwrap();
        let (cache, _, calls) = worker(&store, false);
        let handle = cache.handle(&query()).unwrap();
        assert!(cache.revision(&handle).await.is_none());

        // A fresh row that is not a complete lookup is not a revision either.
        let seen = store.get(id).await.unwrap().unwrap();
        let partial = Bytes::from(sheet("partial")[..20].to_vec());
        assert!(
            store
                .put(
                    id,
                    Some((seen.revision, seen.checked)),
                    partial,
                    now(),
                    Some(60)
                )
                .await
                .unwrap()
        );
        assert!(cache.revision(&handle).await.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_fresh_complete_miss_is_a_revision_until_it_expires() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let id = key(&query(), SOURCES);
        let empty: Vec<_> = SOURCES
            .iter()
            .map(|name| server::line(&Event::reply(name, vec![]), RESPONSE_LIMIT).unwrap())
            .collect();
        let miss = Snapshot::build(&query(), &empty).unwrap().body;
        store
            .put(id, None, miss.clone(), now(), None)
            .await
            .unwrap();
        let (cache, _, _) = worker(&store, false);
        let handle = cache.handle(&query()).unwrap();
        assert_eq!(
            cache.revision(&handle).await.unwrap(),
            derived(&handle, &miss)
        );

        let expired = Store::open(&dir.path().join("expired.sqlite")).unwrap();
        let checked = now() - SHORTEST.as_secs();
        expired.put(id, None, miss, checked, None).await.unwrap();
        let (cache, _, _) = worker(&expired, false);
        let handle = cache.handle(&query()).unwrap();
        assert!(cache.revision(&handle).await.is_none());
    }

    #[tokio::test]
    async fn a_restart_forgets_every_handle_but_keeps_the_answer_and_its_tag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite");
        let store = Store::open(&path).unwrap();
        let body = sheet("kept");
        store
            .put(key(&query(), SOURCES), None, body.clone(), now(), Some(60))
            .await
            .unwrap();
        let (cache, _, _) = worker(&store, false);
        let old = cache.handle(&query()).unwrap();
        let before = cache.revision(&old).await.unwrap();
        drop((cache, store));

        let (cache, _, calls) = worker(&Store::open(&path).unwrap(), false);
        assert!(cache.revision(&old).await.is_none());
        let new = cache.handle(&query()).unwrap();
        assert_ne!(new, old);
        let after = cache.revision(&new).await.unwrap();
        assert_eq!(after.etag(), before.etag());
        assert!(after.same_content(&before));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn without_a_cache_no_handle_is_issued_or_served() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
        let (kept, _, _) = worker(&store, false);
        let handle = kept.handle(&query()).unwrap();
        let (cache, _, calls) = worker(&store, false);
        let cache = without_store(cache);
        assert!(cache.handle(&query()).is_none());
        assert!(cache.revision(&handle).await.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
