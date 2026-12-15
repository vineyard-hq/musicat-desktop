//! The worker's HTTP face: `POST /lyrics` takes a song and answers with one NDJSON line per
//! source that answered, then a closing `Done` line.

use std::convert::Infallible;
use std::io::{self, Write};
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use futures::{Stream, StreamExt as _, stream};
use music::lyrics_wire::{Event, OPTIONAL_SOURCES, Request};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::lookup::{Answer, Sources};

/// How many lookups the worker runs at once. A request past it is turned away at once rather
/// than queued, so the proxy can fall back instead of waiting.
pub const MAX_LOOKUPS: usize = 64;
/// The largest request body taken. A song's description is a few hundred bytes.
const BODY_LIMIT: usize = 16 * 1024;
/// The public relay caps the entire response, including newlines and the closing event.
const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
/// Leave at least three quarters of the response for core replies and the closing event.
const TRIAL_REPLY_LIMIT: usize = RESPONSE_LIMIT / 4 / OPTIONAL_SOURCES.len();
/// The media type of the answer stream.
const NDJSON: &str = "application/x-ndjson";

/// What every request handler shares: the sources and the lookup slots.
#[derive(Clone)]
pub struct Worker {
    sources: Sources,
    lookups: Arc<Semaphore>,
}

impl Worker {
    pub fn new(sources: Sources, max_lookups: usize) -> Self {
        Self {
            sources,
            lookups: Arc::new(Semaphore::new(max_lookups)),
        }
    }
}

/// The worker's routes.
pub fn router(worker: Worker) -> Router {
    Router::new()
        .route("/lyrics", post(lyrics))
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
    ndjson(worker.sources.lookup(query), slot)
}

/// One line for each answer and a closing `Done`, holding `slot` until the body is finished or
/// dropped. Dropping the body, as the server does when the client goes, drops `answers` and so
/// stops every source still being asked.
fn ndjson(
    answers: impl Stream<Item = Answer> + Send + 'static,
    slot: OwnedSemaphorePermit,
) -> Response {
    let Some(done) = line(&Event::Done, RESPONSE_LIMIT) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut remaining = RESPONSE_LIMIT - done.len();
    let lines = answers
        .filter_map(move |answer| {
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
        .chain(stream::once(async move {
            let _slot = slot;
            done
        }))
        .map(Ok::<_, Infallible>);
    Response::builder()
        .header(header::CONTENT_TYPE, NDJSON)
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(lines))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Serialize into a bounded buffer so expansion of word timestamps cannot exhaust the
/// relay budget. An oversized reply counts as a failed source and consumes no bytes.
fn line(event: &Event, limit: usize) -> Option<Bytes> {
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
    use music::LyricsHit;

    use super::*;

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
        let response = ndjson(answers, slot);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], NDJSON);
        assert_eq!(slots.available_permits(), 0);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let expected = text(&Event::reply("Kugou", vec![hit]))
            + &text(&Event::reply("LrcLib", Vec::new()))
            + &text(&Event::Done);
        assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn a_frame_must_fit_with_its_newline() {
        let size = text(&Event::Done).len();
        assert_eq!(line(&Event::Done, size).unwrap().len(), size);
        assert!(line(&Event::Done, size - 1).is_none());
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
        let body = axum::body::to_bytes(ndjson(answers, slot).into_body(), RESPONSE_LIMIT)
            .await
            .unwrap();
        assert_eq!(
            body,
            text(&Event::reply("LrcLib", Vec::new())) + &text(&Event::Done)
        );
    }

    #[tokio::test]
    async fn a_lookup_without_answers_sends_only_done() {
        let slots = Arc::new(Semaphore::new(1));
        let slot = slots.clone().try_acquire_owned().unwrap();
        let response = ndjson(stream::empty(), slot);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(body.to_vec()).unwrap(),
            text(&Event::Done)
        );
    }

    #[tokio::test]
    async fn dropping_the_body_frees_the_lookup_slot() {
        let slots = Arc::new(Semaphore::new(1));
        let slot = slots.clone().try_acquire_owned().unwrap();
        let response = ndjson(stream::pending(), slot);
        assert_eq!(slots.available_permits(), 0);
        drop(response);
        assert_eq!(slots.available_permits(), 1);
    }
}
