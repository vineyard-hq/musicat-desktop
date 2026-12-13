use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use music::features::TrackClassification;
use music::{ContentKind, Track, TrackId};
use serde::{Deserialize, Serialize};
use storage::Cache;

/// Versioned snapshot prefix for global track classifications, kept independent of any account.
const CACHE_PREFIX: &str = "track-classification-v1/";
/// Maximum number of closest unique candidates resolved per request.
const MAX_CANDIDATES: usize = 50;
/// Initial lookup plus bounded follow-up polls for ids that remain pending.
const MAX_ATTEMPTS: usize = 3;
/// Per-request timeout for a single classification batch.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Overall time budget across initial classification and pending polls.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(12);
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
    };
}

/// Resolves pending recommendation candidates into confirmed songs, preserving their original
/// order. Reads the persistent cache first and, when `service` is present, queries at most the
/// closest [`MAX_CANDIDATES`] unique uncached track ids with brief bounded polling for pending
/// entries.
pub(super) async fn resolve(
    service: Option<Arc<dyn TrackClassification>>,
    candidates: Vec<Track>,
) -> Vec<Track> {
    resolve_in(Cache::standard(), service, candidates, Policy::DEFAULT).await
}

/// Caches explicit song and video classifications from `tracks`, overriding any stale cached
/// verdict for those track ids.
pub(super) async fn remember(tracks: &[Track]) {
    remember_in(Cache::standard(), tracks, Policy::DEFAULT).await;
}

async fn resolve_in(
    cache: Cache,
    service: Option<Arc<dyn TrackClassification>>,
    candidates: Vec<Track>,
    policy: Policy,
) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(candidates.len().min(policy.max_candidates));
    for track in candidates {
        let Some(id) = track.id.clone() else {
            continue;
        };
        if seen.insert(id.clone()) {
            unique.push((id, track));
            if unique.len() >= policy.max_candidates {
                break;
            }
        }
    }
    if unique.is_empty() {
        return Vec::new();
    }

    let started = now_micros();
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

    if !lookup_ids.is_empty() {
        let cached = load_verdicts(cache.clone(), lookup_ids.clone()).await;
        verdicts.extend(cached);
    }

    let mut pending: Vec<TrackId> = lookup_ids
        .iter()
        .filter(|id| !verdicts.contains_key(*id))
        .cloned()
        .collect();

    if !pending.is_empty()
        && let Some(service) = service
    {
        let mut pending_set: HashSet<TrackId> = pending.iter().cloned().collect();
        let deadline = Instant::now() + policy.total_timeout;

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
                    verdicts.insert(id.clone(), verdict);
                    confirmed.push((id, verdict));
                }
            }

            if !confirmed.is_empty() {
                store_verdicts(cache.clone(), confirmed, policy, started).await;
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

        // Reconcile looked-up verdicts with the persistent cache so a late reply rejected by
        // `write_all_newer` cannot override a newer cached verdict in memory. Tracks with explicit
        // input metadata are excluded from `lookup_ids`, preserving metadata priority.
        let refreshed = load_verdicts(cache, lookup_ids).await;
        verdicts.extend(refreshed);
    }

    unique
        .into_iter()
        .filter_map(|(id, mut track)| {
            (verdicts.get(&id) == Some(&Verdict::Song)).then(|| {
                track.content_kind = ContentKind::Song;
                track
            })
        })
        .collect()
}

async fn remember_in(cache: Cache, tracks: &[Track], policy: Policy) {
    let mut updates = HashMap::new();
    for track in tracks {
        let (Some(id), Some(verdict)) = (&track.id, Verdict::from_content_kind(track.content_kind))
        else {
            continue;
        };
        if !is_provider_id(id) {
            continue;
        }
        updates.insert(id.clone(), verdict);
    }
    if updates.is_empty() {
        return;
    }
    let entries: Vec<(TrackId, Verdict)> = updates.into_iter().collect();
    store_verdicts(cache, entries, policy, now_micros()).await;
}

async fn load_verdicts(cache: Cache, ids: Vec<TrackId>) -> HashMap<TrackId, Verdict> {
    tokio::task::spawn_blocking(move || {
        let keys: Vec<String> = ids.iter().map(cache_key).collect();
        let Ok(rows) = cache.read_all(&keys, |text| serde_json::from_str::<Verdict>(text).ok())
        else {
            return HashMap::new();
        };
        ids.into_iter()
            .zip(rows)
            .filter_map(|(id, row)| Some((id, row??)))
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Write a page in one transaction. A reply to an earlier request must not
/// displace explicit metadata that arrived while it was in flight.
async fn store_verdicts(
    cache: Cache,
    entries: Vec<(TrackId, Verdict)>,
    policy: Policy,
    started: i64,
) {
    let _ = tokio::task::spawn_blocking(move || {
        let rows = entries
            .into_iter()
            .filter_map(|(id, kind)| Some((cache_key(&id), serde_json::to_string(&kind).ok()?)))
            .collect::<Vec<_>>();
        if cache.write_all_newer(&rows, started).is_ok() {
            let _ = cache.trim(
                CACHE_PREFIX,
                0,
                policy.cache_max_entries,
                policy.cache_max_bytes,
            );
        }
    })
    .await;
}

fn is_provider_id(id: &TrackId) -> bool {
    id.provider().is_some_and(|raw| !raw.is_empty())
}

fn cache_key(id: &TrackId) -> String {
    format!("{CACHE_PREFIX}{id}")
}

fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_micros() as i64)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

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
    async fn resolve_deduplicates_caps_to_fifty_preserves_order_and_uses_cache() {
        let (_dir, cache) = temp_cache();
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
        .await;

        let calls = service.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].len(), 50);
        assert_eq!(calls[0][0], TrackId::Provider("t0".to_owned()));
        assert_eq!(calls[0][49], TrackId::Provider("t49".to_owned()));

        let expected: Vec<String> = (0..50)
            .filter(|i| i % 2 == 0)
            .map(|i| format!("t{i}"))
            .collect();
        assert_eq!(track_ids(&resolved), expected);
        assert!(
            resolved
                .iter()
                .all(|track| track.content_kind == ContentKind::Song)
        );

        // Cached verdicts satisfy a subsequent resolve with no network service.
        let from_cache = resolve_in(cache, None, candidates, fast_policy()).await;
        assert_eq!(track_ids(&from_cache), expected);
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

        let resolved = resolve_in(cache, Some(service.clone()), candidates, fast_policy()).await;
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

        let resolved = resolve_in(cache.clone(), Some(service), candidates, fast_policy()).await;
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
        let resolved = resolve_in(cache, None, candidates, policy).await;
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

        let resolved = handle.await.expect("resolve task");
        assert_eq!(track_ids(&resolved), vec!["explicit_song"]);

        // Persistent cache still reflects the newer explicit Video verdict.
        let from_cache = resolve_in(
            cache,
            None,
            vec![track("raced", ContentKind::Unknown)],
            policy,
        )
        .await;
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

        let resolved = resolve_in(cache, Some(service.clone()), candidates, fast_policy()).await;
        assert_eq!(
            service.recorded_calls(),
            vec![vec![TrackId::Provider("unknown_provider".to_owned())]]
        );
        assert_eq!(
            track_ids(&resolved),
            vec!["explicit_song", "unknown_provider"]
        );
    }
}
