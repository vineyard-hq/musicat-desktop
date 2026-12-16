//! The worker's HTTP face: `POST /lyrics` takes a song and answers with one NDJSON line per
//! source that answered, then a closing `Done` line. With a persistent cache it also names the
//! lookup with an opaque `Lyrics-Handle`, and `GET /lyrics` with that handle serves the kept
//! answer under a strong ETag, or `304 Not Modified` when the client already holds it.

use std::convert::Infallible;
use std::io::{self, Write};
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use futures::{Stream, StreamExt as _};
pub use music::lyrics_wire::RESPONSE_LIMIT;
use music::lyrics_wire::{Event, HANDLE, OPTIONAL_SOURCES, Request, Revision, valid_handle};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::cache::Cache;
use crate::lookup::{Answer, Sources};
use crate::store::Store;

/// How many lookups the worker runs at once. A request past it is turned away at once rather
/// than queued, so the proxy can fall back instead of waiting.
pub const MAX_LOOKUPS: usize = 64;
/// The largest request body taken. A song's description is a few hundred bytes.
const BODY_LIMIT: usize = 16 * 1024;
/// Leave at least three quarters of the response for core replies and the closing event.
const TRIAL_REPLY_LIMIT: usize = RESPONSE_LIMIT / 4 / OPTIONAL_SOURCES.len();
/// The media type of the answer stream.
const NDJSON: &str = "application/x-ndjson";
/// A kept answer may be stored only by the guest's own client, and only reused after asking.
const REVALIDATE: &str = "private, no-cache, no-transform";
/// The handle field as `Vary` names it. Field names compare without case.
const VARY: &str = "Lyrics-Handle";

/// What every request handler shares: the sources and the lookup slots.
#[derive(Clone)]
pub struct Worker {
    cache: Cache,
    lookups: Arc<Semaphore>,
}

/// Keep the lookup slot until the last body bytes leave the worker or the client disconnects.
struct Transfer {
    revision: Revision,
    _slot: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Transfer {
    fn as_ref(&self) -> &[u8] {
        self.revision.body().as_bytes()
    }
}

impl Worker {
    pub fn new(sources: Sources, max_lookups: usize, store: Option<Store>) -> Self {
        Self {
            cache: Cache::new(sources, store),
            lookups: Arc::new(Semaphore::new(max_lookups)),
        }
    }
}

/// The worker's routes.
pub fn router(worker: Worker) -> Router {
    Router::new()
        .route("/lyrics", post(lyrics).get(kept))
        .route("/health", get(|| async { StatusCode::NO_CONTENT }))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(worker)
}

/// Looks the song up and streams each source's answer as it lands.
async fn lyrics(State(worker): State<Worker>, Json(request): Json<Request>) -> Response {
    let Ok(query) = request.into_query() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(slot) = worker.lookups.clone().try_acquire_owned() else {
        log::warn!("lyrics-worker: turned a lookup away, every slot is busy");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let handle = worker.cache.handle(&query);
    let mut response = ndjson(worker.cache.stream(query), slot);
    if let Some(value) = handle.and_then(|handle| HeaderValue::from_str(&handle).ok()) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(HANDLE), value);
    }
    response
}

/// Serves the kept answer the request's single `Lyrics-Handle` names, without asking any
/// source. Every reason there is none answers the same `404`, so the client posts the lookup
/// again and learns nothing about why.
async fn kept(State(worker): State<Worker>, headers: HeaderMap) -> Response {
    let Some(handle) = handle_of(&headers) else {
        return bare(StatusCode::BAD_REQUEST);
    };
    let Ok(slot) = worker.lookups.clone().try_acquire_owned() else {
        log::warn!("lyrics-worker: turned a revalidation away, every slot is busy");
        return bare(StatusCode::SERVICE_UNAVAILABLE);
    };
    match worker.cache.revalidate(handle, slot).await {
        Some((revision, slot)) => representation(revision, &headers, slot),
        None => bare(StatusCode::NOT_FOUND),
    }
}

/// The one well-formed handle the request carries, or `None` if it carries none, several or
/// one that is not 32 lowercase hex digits.
fn handle_of(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(HANDLE).iter();
    let handle = values.next()?.to_str().ok()?;
    (values.next().is_none() && valid_handle(handle)).then_some(handle)
}

/// `200` with the canonical body, or a bodyless `304` when `If-None-Match` matches it. Both
/// carry the same tag and caching fields.
fn representation(revision: Revision, headers: &HeaderMap, slot: OwnedSemaphorePermit) -> Response {
    let unchanged = crate::conditional::unchanged(headers, revision.etag());
    let builder = Response::builder()
        .header(header::ETAG, revision.etag())
        .header(header::VARY, VARY)
        .header(header::CACHE_CONTROL, REVALIDATE);
    let response = match unchanged {
        true => builder.status(StatusCode::NOT_MODIFIED).body(Body::empty()),
        false => builder
            .header(header::CONTENT_TYPE, NDJSON)
            .body(Body::from(Bytes::from_owner(Transfer {
                revision,
                _slot: slot,
            }))),
    };
    response.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// An answer with no representation, which no cache may keep for any handle.
fn bare(status: StatusCode) -> Response {
    (
        status,
        [(header::VARY, VARY), (header::CACHE_CONTROL, "no-store")],
    )
        .into_response()
}

/// Live replies need only the ordinary close. Snapshot publication checks its own budget.
pub fn replies<S: Stream<Item = Answer>>(answers: S) -> impl Stream<Item = Bytes> + use<S> {
    let mut remaining = RESPONSE_LIMIT - crate::snapshot::done().len();
    answers.filter_map(move |answer| {
        let limit = match OPTIONAL_SOURCES.contains(&answer.source) {
            true => remaining.min(TRIAL_REPLY_LIMIT),
            false => remaining,
        };
        let bytes = line(&Event::reply(answer.source, answer.hits), limit);
        if let Some(bytes) = &bytes {
            remaining -= bytes.len();
        }
        std::future::ready(bytes)
    })
}

/// Keep the request slot until the subscriber finishes reading or disconnects.
fn ndjson(
    lines: impl Stream<Item = Bytes> + Send + 'static,
    slot: OwnedSemaphorePermit,
) -> Response {
    let lines = lines.map(move |line| {
        let _slot = &slot;
        Ok::<_, Infallible>(line)
    });
    Response::builder()
        .header(header::CONTENT_TYPE, NDJSON)
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(lines))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Serialize into a bounded buffer so expansion of word timestamps cannot exhaust the
/// relay budget. An oversized reply counts as a failed source and consumes no bytes.
pub fn line(event: &Event, limit: usize) -> Option<Bytes> {
    let mut frame = Frame {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut frame, event)
        .inspect_err(|_| {
            log::warn!("lyrics-worker: cannot write an answer within the relay budget")
        })
        .ok()?;
    frame.bytes.push(b'\n');
    Some(Bytes::from(frame.bytes))
}

/// Keeps one byte free for the NDJSON newline.
struct Frame {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for Frame {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() >= self.limit - self.bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use futures::stream;
    use music::LyricsHit;

    use super::*;

    fn response_for(
        answers: impl Stream<Item = Answer> + Send + 'static,
        slot: OwnedSemaphorePermit,
    ) -> Response {
        let done = crate::snapshot::done();
        ndjson(
            replies(answers).chain(stream::once(async move { done })),
            slot,
        )
    }

    fn text(event: &Event) -> String {
        serde_json::to_string(event).unwrap() + "\n"
    }

    #[tokio::test]
    async fn answers_stream_as_ndjson_and_end_with_done() {
        let slots = Arc::new(Semaphore::new(1));
        let slot = slots.clone().try_acquire_owned().unwrap();
        let hit = LyricsHit {
            source: "Kugou",
            ..LyricsHit::default()
        };
        let answers = stream::iter(vec![
            Answer {
                source: "Kugou",
                hits: vec![hit.clone()],
            },
            Answer {
                source: "LrcLib",
                hits: Vec::new(),
            },
        ]);
        let response = response_for(answers, slot);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], NDJSON);
        assert_eq!(slots.available_permits(), 0);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let expected = text(&Event::reply("Kugou", vec![hit]))
            + &text(&Event::reply("LrcLib", Vec::new()))
            + &text(&Event::DONE);
        assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn a_frame_must_fit_with_its_newline() {
        for stale in [false, true] {
            let done = Event::Done { stale };
            let size = text(&done).len();
            assert_eq!(line(&done, size).unwrap().len(), size);
            assert!(line(&done, size - 1).is_none());
        }
    }

    #[tokio::test]
    async fn a_live_core_reply_can_use_the_entire_budget_before_done() {
        let source = "Kugou";
        let mut hit = LyricsHit {
            source,
            ..Default::default()
        };
        let overhead = text(&Event::reply(source, vec![hit.clone()])).len();
        let available = RESPONSE_LIMIT - crate::snapshot::done().len();
        hit.title = "x".repeat(available - overhead);
        let replies = replies(stream::iter([Answer {
            source,
            hits: vec![hit],
        }]));
        tokio::pin!(replies);
        assert_eq!(replies.next().await.unwrap().len(), available);
    }

    #[tokio::test]
    async fn oversized_replies_leave_room_for_later_core_answers_and_done() {
        let slot = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let large = |source, size| Answer {
            source,
            hits: vec![LyricsHit {
                source,
                title: "x".repeat(size),
                ..Default::default()
            }],
        };
        let answers = stream::iter([
            large("Kuwo", TRIAL_REPLY_LIMIT),
            large("Kugou", RESPONSE_LIMIT),
            Answer {
                source: "LrcLib",
                hits: Vec::new(),
            },
        ]);
        let body = axum::body::to_bytes(response_for(answers, slot).into_body(), RESPONSE_LIMIT)
            .await
            .unwrap();
        assert_eq!(
            body,
            text(&Event::reply("LrcLib", Vec::new())) + &text(&Event::DONE)
        );
    }

    #[tokio::test]
    async fn a_lookup_without_answers_sends_only_done() {
        let slots = Arc::new(Semaphore::new(1));
        let slot = slots.clone().try_acquire_owned().unwrap();
        let response = response_for(stream::empty(), slot);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(body.to_vec()).unwrap(),
            text(&Event::DONE)
        );
    }

    #[tokio::test]
    async fn dropping_the_body_frees_the_lookup_slot() {
        let slots = Arc::new(Semaphore::new(1));
        let slot = slots.clone().try_acquire_owned().unwrap();
        let response = response_for(stream::pending(), slot);
        assert_eq!(slots.available_permits(), 0);
        drop(response);
        assert_eq!(slots.available_permits(), 1);
    }

    mod revalidation {
        use axum::http::header::{ETAG, IF_NONE_MATCH};
        use std::sync::atomic::Ordering;

        use super::*;
        use crate::cache::Cache;
        use crate::cache::tests::{derived, query, settled, sheet, without_store, worker};

        const ABSENT: &str = "0123456789abcdef0123456789abcdef";

        fn serving(cache: Cache) -> Worker {
            Worker {
                cache,
                lookups: Arc::new(Semaphore::new(MAX_LOOKUPS)),
            }
        }

        async fn post(worker: &Worker) -> Response {
            lyrics(State(worker.clone()), Json(Request::from(&query()))).await
        }

        async fn get(worker: &Worker, handle: &str, tags: &[&str]) -> Response {
            let mut headers = HeaderMap::new();
            headers.insert(HANDLE, HeaderValue::from_str(handle).unwrap());
            for tag in tags {
                headers.append(IF_NONE_MATCH, HeaderValue::from_str(tag).unwrap());
            }
            kept(State(worker.clone()), headers).await
        }

        async fn body(response: Response) -> Bytes {
            axum::body::to_bytes(response.into_body(), RESPONSE_LIMIT)
                .await
                .unwrap()
        }

        fn assert_private(response: &Response) {
            assert_eq!(response.headers()[header::VARY], "Lyrics-Handle");
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-cache, no-transform"
            );
        }

        fn assert_absent(response: &Response) {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(response.headers().get(ETAG).is_none());
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }

        #[tokio::test]
        async fn a_post_names_its_lookup_and_keeps_its_stream() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
            let (cache, gate, _) = worker(&store, false);
            let worker = serving(cache.clone());
            gate.notify_one();
            let response = post(&worker).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], NDJSON);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let handle = response.headers()[HANDLE].to_str().unwrap().to_owned();
            assert!(valid_handle(&handle));
            let streamed = body(response).await;
            assert!(streamed.ends_with(&crate::snapshot::done()));
            settled(&cache).await;
            let again = post(&worker).await;
            assert_eq!(again.headers()[HANDLE], handle.as_str());
            assert_eq!(body(again).await.len(), streamed.len());
        }

        #[tokio::test]
        async fn without_a_cache_a_post_has_no_handle_and_a_get_finds_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
            let (cache, gate, calls) = worker(&store, false);
            let worker = serving(without_store(cache));
            gate.notify_one();
            let response = post(&worker).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response.headers().get(HANDLE).is_none());
            body(response).await;
            let before = calls.load(Ordering::SeqCst);
            assert_absent(&get(&worker, ABSENT, &[]).await);
            assert_eq!(calls.load(Ordering::SeqCst), before);
        }

        #[tokio::test]
        async fn a_get_answers_200_then_304_then_200_after_a_correction() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
            let (cache, gate, calls) = worker(&store, false);
            let worker = serving(cache.clone());
            gate.notify_one();
            let posted = post(&worker).await;
            let handle = posted.headers()[HANDLE].to_str().unwrap().to_owned();
            body(posted).await;
            settled(&cache).await;
            let looked_up = calls.load(Ordering::SeqCst);

            let full = get(&worker, &handle, &[]).await;
            assert_eq!(full.status(), StatusCode::OK);
            assert_private(&full);
            assert_eq!(full.headers()[header::CONTENT_TYPE], NDJSON);
            let tag = full.headers()[ETAG].to_str().unwrap().to_owned();
            let revision = cache.revision(&handle).await.unwrap();
            assert_eq!(tag, revision.etag());
            assert_eq!(body(full).await, revision.body().as_bytes());

            let weak = format!("W/{tag}");
            let listed = format!("\"a,b\", {tag}");
            for tags in [
                vec![tag.as_str()],
                vec![weak.as_str()],
                vec![listed.as_str()],
                vec!["\"other\"", tag.as_str()],
                vec!["*"],
            ] {
                let unchanged = get(&worker, &handle, &tags).await;
                assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED, "{tags:?}");
                assert_private(&unchanged);
                assert_eq!(unchanged.headers()[ETAG], tag.as_str());
                assert!(unchanged.headers().get(header::CONTENT_TYPE).is_none());
                assert!(body(unchanged).await.is_empty());
            }
            for tags in [
                vec!["\"other\""],
                vec![&tag[..tag.len() - 1]],
                vec![tag.as_str(), "\"bad"],
                vec!["*", tag.as_str()],
            ] {
                let full = get(&worker, &handle, &tags).await;
                assert_eq!(full.status(), StatusCode::OK, "{tags:?}");
                assert_eq!(full.headers()[ETAG], tag.as_str());
            }

            let id = crate::cache::tests::kept_key();
            let seen = store.get(id).await.unwrap().unwrap();
            let correction = sheet("corrected");
            assert!(
                store
                    .put(
                        id,
                        Some((seen.revision, seen.checked)),
                        correction.clone(),
                        seen.checked as u64,
                        seen.fresh_for
                    )
                    .await
                    .unwrap()
            );
            let changed = get(&worker, &handle, &[tag.as_str()]).await;
            assert_eq!(changed.status(), StatusCode::OK);
            let new = changed.headers()[ETAG].to_str().unwrap().to_owned();
            assert_ne!(new, tag);
            let corrected = derived(&handle, &correction);
            assert_eq!(new, corrected.etag());
            assert_eq!(body(changed).await, corrected.body().as_bytes());
            assert_eq!(
                get(&worker, &handle, &[new.as_str()]).await.status(),
                StatusCode::NOT_MODIFIED
            );
            assert_eq!(calls.load(Ordering::SeqCst), looked_up);
        }

        #[tokio::test]
        async fn every_reason_for_no_answer_looks_the_same() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
            let id = crate::cache::tests::kept_key();
            store
                .put(id, None, sheet("old"), 1, Some(60))
                .await
                .unwrap();
            let (cache, _, calls) = worker(&store, false);
            let worker = serving(cache.clone());
            let stale = cache.handle(&query()).unwrap();
            let mut other = query();
            other.artist = "Someone Else".into();
            let missing = cache.handle(&other).unwrap();
            for handle in [stale.as_str(), missing.as_str(), ABSENT] {
                let response = get(&worker, handle, &["*"]).await;
                assert_absent(&response);
                assert!(body(response).await.is_empty());
            }
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn a_get_needs_exactly_one_well_formed_handle_and_a_free_slot() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("cache.sqlite")).unwrap();
            let (cache, _, _) = worker(&store, false);
            let worker = serving(cache);
            assert_eq!(
                kept(State(worker.clone()), HeaderMap::new()).await.status(),
                StatusCode::BAD_REQUEST
            );
            for bad in [
                ABSENT.to_uppercase(),
                format!("{ABSENT}0"),
                format!("\"{}\"", &ABSENT[2..]),
            ] {
                assert_eq!(
                    get(&worker, &bad, &[]).await.status(),
                    StatusCode::BAD_REQUEST
                );
            }
            let mut twice = HeaderMap::new();
            twice.append(HANDLE, HeaderValue::from_static(ABSENT));
            twice.append(HANDLE, HeaderValue::from_static(ABSENT));
            assert_eq!(
                kept(State(worker.clone()), twice).await.status(),
                StatusCode::BAD_REQUEST
            );
            let _busy = worker
                .lookups
                .clone()
                .try_acquire_many_owned(MAX_LOOKUPS as u32)
                .unwrap();
            assert_eq!(
                get(&worker, ABSENT, &[]).await.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
}
