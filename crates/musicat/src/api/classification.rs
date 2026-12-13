//! Track content classification against the Musicat API.
//!
//! [`TrackClassification`] is registered on a session only when `GET /me` reports
//! `track_classification: true`. Requests reuse [`ApiClient`], send only validated 11-character
//! YouTube video ids in batches of at most [`MAX_BATCH_IDS`], accept only confirmed `song` or
//! `video` classifications for ids actually requested, and never log or echo raw error bodies or
//! track ids.

use std::collections::HashSet;

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use music::features::TrackClassification;
use music::{ContentKind, SignInFailure, SignInProblem, Throttled, TrackId};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};

use super::{ApiClient, ForbiddenPolicy, Refusal, http, video_id};

/// The most YouTube video ids accepted by one `POST /track-classifications` request.
const MAX_BATCH_IDS: usize = 50;

/// Implements [`TrackClassification`] over the shared Musicat [`ApiClient`].
pub(super) struct ClassificationApi(ApiClient);

/// Body of `POST /track-classifications`.
#[derive(Serialize)]
struct ClassifyRequest<'a> {
    ids: &'a [&'a str],
}

/// Answer to `POST /track-classifications`.
#[derive(Deserialize)]
struct ClassifyResponse {
    results: Vec<WireResult>,
}

/// One classification entry on the wire.
#[derive(Deserialize)]
struct WireResult {
    id: String,
    kind: WireKind,
}

/// Classification kind reported by the Musicat API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireKind {
    Song,
    Video,
    Pending,
    Unknown,
    #[serde(other)]
    Other,
}

impl WireKind {
    /// Confirmed content kind, or `None` for pending, unknown or unrecognized kinds.
    fn confirmed(self) -> Option<ContentKind> {
        match self {
            Self::Song => Some(ContentKind::Song),
            Self::Video => Some(ContentKind::Video),
            Self::Pending | Self::Unknown | Self::Other => None,
        }
    }
}

impl ClassificationApi {
    pub(super) fn new(client: ApiClient) -> Self {
        Self(client)
    }

    async fn classify_chunk(&self, chunk: &[&str]) -> Result<Vec<(TrackId, ContentKind)>> {
        let request = http()?
            .request(Method::POST, self.0.url("/track-classifications"))
            .json(&ClassifyRequest { ids: chunk });
        let response: ClassifyResponse = self
            .0
            .send_refusing_with(
                request,
                ForbiddenPolicy::FeatureOnly,
                classification_refused,
            )
            .await
            .context("cannot classify tracks with the musicat api")?;
        let mut remaining: HashSet<&str> = chunk.iter().copied().collect();
        let mut classified = Vec::new();
        for item in response.results {
            if !remaining.remove(item.id.as_str()) {
                continue;
            }
            if let Some(kind) = item.kind.confirmed() {
                classified.push((TrackId::Provider(item.id), kind));
            }
        }
        Ok(classified)
    }
}

#[async_trait]
impl TrackClassification for ClassificationApi {
    async fn classify(&self, ids: &[TrackId]) -> Result<Vec<(TrackId, ContentKind)>> {
        anyhow::ensure!(
            self.0.track_classification(),
            "the musicat account does not support track classification"
        );
        let valid = collect_video_ids(ids);
        if valid.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        for chunk in valid.chunks(MAX_BATCH_IDS) {
            results.extend(self.classify_chunk(chunk).await?);
        }
        Ok(results)
    }
}

/// Extracts unique, valid YouTube video ids from `ids` in first-seen order, skipping local files,
/// radio stations, outside tracks and malformed provider ids.
fn collect_video_ids(ids: &[TrackId]) -> Vec<&str> {
    let mut seen = HashSet::new();
    let mut valid = Vec::new();
    for id in ids {
        if let Some(video) = id.provider().filter(|video| video_id(video))
            && seen.insert(video)
        {
            valid.push(video);
        }
    }
    valid
}

/// Turns a refusal on `/track-classifications` into an error without echoing raw error bodies or
/// track ids, attaching shared auth and rate-limit contexts.
fn classification_refused(status: StatusCode, _refusal: Refusal) -> anyhow::Error {
    let said = anyhow!("the musicat api answered {status}");
    match status {
        StatusCode::UNAUTHORIZED => said.context(SignInFailure(SignInProblem::Credentials)),
        StatusCode::TOO_MANY_REQUESTS => said.context(Throttled),
        _ => said,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use music::{ContentKind, Features, SignInFailure, SignInProblem, Throttled, TrackId};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    use super::super::register_track_classification;
    use super::*;

    struct Captured {
        method: String,
        path: String,
        authorization: Option<String>,
        body: String,
    }

    struct FakeServer {
        base: String,
        seen: Arc<Mutex<Vec<Captured>>>,
    }

    impl FakeServer {
        async fn start(replies: Vec<(&'static str, Value)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
            let (seen_task, replies_task) = (seen.clone(), replies.clone());
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let (seen, replies) = (seen_task.clone(), replies_task.clone());
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(&mut socket);
                        let mut first = String::new();
                        if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_owned();
                        let path = parts.next().unwrap_or_default().to_owned();
                        let mut headers = HashMap::new();
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let Some((name, value)) = line.trim_end().split_once(": ") else {
                                break;
                            };
                            headers.insert(name.to_ascii_lowercase(), value.to_owned());
                            line.clear();
                        }
                        let length = headers
                            .get("content-length")
                            .map_or(0, |value| value.parse().unwrap());
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).await.unwrap();
                        seen.lock().unwrap().push(Captured {
                            method,
                            path,
                            authorization: headers.remove("authorization"),
                            body: String::from_utf8(body).unwrap(),
                        });
                        let (status, json) = replies
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_else(|| ("500 Internal Server Error", json!({})));
                        let payload = json.to_string();
                        let answer = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = socket.write_all(answer.as_bytes()).await;
                    });
                }
            });
            Self { base, seen }
        }

        fn client(&self, track_classification: bool) -> ApiClient {
            ApiClient::with_track_classification(
                self.base.clone(),
                "access-classify",
                track_classification,
            )
        }

        fn api(&self) -> ClassificationApi {
            ClassificationApi::new(self.client(true))
        }

        fn requests(&self) -> Vec<Captured> {
            std::mem::take(&mut *self.seen.lock().unwrap())
        }
    }

    /// `TrackClassification` registers only when `/me.track_classification` is true.
    #[test]
    fn registration_requires_track_classification_capability() {
        let disabled = register_track_classification(
            Features::default(),
            &ApiClient::with_track_classification("http://127.0.0.1:1".to_owned(), "tok", false),
        );
        assert!(!disabled.has::<dyn TrackClassification>());

        let enabled = register_track_classification(
            Features::default(),
            &ApiClient::with_track_classification("http://127.0.0.1:1".to_owned(), "tok", true),
        );
        assert!(enabled.has::<dyn TrackClassification>());
    }

    /// Disabled accounts fail unsent, and empty or ineligible id sets return empty without
    /// making any HTTP request.
    #[tokio::test]
    async fn disabled_account_and_ineligible_ids_send_no_requests() {
        let server = FakeServer::start(Vec::new()).await;

        let disabled = ClassificationApi::new(server.client(false));
        assert!(
            disabled
                .classify(&[TrackId::Provider("aaaaaaaaaaa".to_owned())])
                .await
                .is_err()
        );

        let enabled = server.api();
        assert_eq!(enabled.classify(&[]).await.unwrap(), Vec::new());
        let ineligible = [
            TrackId::Local("C:/music/song.flac".into()),
            TrackId::Station("https://radio.example/stream".to_owned()),
            TrackId::outside("youtube", "aaaaaaaaaaa"),
            TrackId::outside("spotify", "aaaaaaaaaaa"),
            TrackId::outside("soundcloud", "293:track/1"),
            TrackId::Provider("4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            TrackId::Provider("short".to_owned()),
            TrackId::Provider("bad/char123".to_owned()),
        ];
        assert_eq!(enabled.classify(&ineligible).await.unwrap(), Vec::new());
        assert!(server.requests().is_empty());
    }

    /// Valid YouTube ids are deduplicated, confirmed song/video kinds are returned, and pending,
    /// unknown, unrecognized, unrelated or duplicate response entries are omitted.
    #[tokio::test]
    async fn classify_filters_inputs_and_validates_response_entries() {
        let server = FakeServer::start(vec![(
            "200 OK",
            json!({
                "results": [
                    { "id": "aaaaaaaaaaa", "kind": "song" },
                    { "id": "aaaaaaaaaaa", "kind": "video" },
                    { "id": "bbbbbbbbbbb", "kind": "video" },
                    { "id": "ccccccccccc", "kind": "pending" },
                    { "id": "ddddddddddd", "kind": "unknown" },
                    { "id": "eeeeeeeeeee", "kind": "podcast" },
                    { "id": "zzzzzzzzzzz", "kind": "song" },
                    { "id": "not-valid", "kind": "video" }
                ]
            }),
        )])
        .await;
        let api = server.api();

        let ids = [
            TrackId::Provider("aaaaaaaaaaa".to_owned()),
            TrackId::Local("C:/music/song.flac".into()),
            TrackId::Provider("aaaaaaaaaaa".to_owned()),
            TrackId::Provider("bbbbbbbbbbb".to_owned()),
            TrackId::outside("youtube", "zzzzzzzzzzz"),
            TrackId::Provider("ccccccccccc".to_owned()),
            TrackId::Provider("ddddddddddd".to_owned()),
            TrackId::Provider("eeeeeeeeeee".to_owned()),
            TrackId::Provider("short".to_owned()),
        ];
        let results = api.classify(&ids).await.unwrap();
        assert_eq!(
            results,
            vec![
                (
                    TrackId::Provider("aaaaaaaaaaa".to_owned()),
                    ContentKind::Song
                ),
                (
                    TrackId::Provider("bbbbbbbbbbb".to_owned()),
                    ContentKind::Video
                ),
            ]
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            (requests[0].method.as_str(), requests[0].path.as_str()),
            ("POST", "/track-classifications")
        );
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer access-classify")
        );
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(
            body,
            json!({
                "ids": [
                    "aaaaaaaaaaa",
                    "bbbbbbbbbbb",
                    "ccccccccccc",
                    "ddddddddddd",
                    "eeeeeeeeeee"
                ]
            })
        );
    }

    /// Requests with more than 50 valid video ids are chunked into batches of at most 50.
    #[tokio::test]
    async fn classify_chunks_batches_at_fifty_ids() {
        let ids: Vec<TrackId> = (0..51)
            .map(|i| TrackId::Provider(format!("vid_{i:07}")))
            .collect();
        let server = FakeServer::start(vec![
            (
                "200 OK",
                json!({
                    "results": [
                        { "id": "vid_0000000", "kind": "song" },
                        { "id": "vid_0000049", "kind": "video" }
                    ]
                }),
            ),
            (
                "200 OK",
                json!({
                    "results": [
                        { "id": "vid_0000050", "kind": "song" }
                    ]
                }),
            ),
        ])
        .await;
        let api = server.api();

        let results = api.classify(&ids).await.unwrap();
        assert_eq!(
            results,
            vec![
                (
                    TrackId::Provider("vid_0000000".to_owned()),
                    ContentKind::Song
                ),
                (
                    TrackId::Provider("vid_0000049".to_owned()),
                    ContentKind::Video
                ),
                (
                    TrackId::Provider("vid_0000050".to_owned()),
                    ContentKind::Song
                ),
            ]
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let first: Value = serde_json::from_str(&requests[0].body).unwrap();
        let second: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(first["ids"].as_array().unwrap().len(), 50);
        assert_eq!(second["ids"].as_array().unwrap().len(), 1);
    }

    /// Refusals never echo raw error bodies or track ids, and preserve auth and rate-limit
    /// error contexts.
    #[tokio::test]
    async fn refusals_do_not_echo_raw_error_bodies_and_surface_auth_and_throttle() {
        let server = FakeServer::start(vec![
            (
                "500 Internal Server Error",
                json!({
                    "error": "secret_internal_code",
                    "message": "raw backend detail for aaaaaaaaaaa"
                }),
            ),
            (
                "429 Too Many Requests",
                json!({ "error": "rate_limited", "message": "slow down" }),
            ),
            ("403 Forbidden", json!({ "error": "feature_disabled" })),
            (
                "401 Unauthorized",
                json!({ "error": "invalid_token", "message": "expired bearer" }),
            ),
        ])
        .await;
        let client = server.client(true);
        let api = ClassificationApi::new(client.clone());
        let id = [TrackId::Provider("aaaaaaaaaaa".to_owned())];

        let internal = api.classify(&id).await.unwrap_err();
        let rendered = format!("{internal:#}");
        for leaked in ["secret_internal_code", "raw backend detail", "aaaaaaaaaaa"] {
            assert!(!rendered.contains(leaked), "error echoed {leaked}");
        }
        assert!(client.alive());

        let throttled = api.classify(&id).await.unwrap_err();
        assert!(throttled.downcast_ref::<Throttled>().is_some());
        assert!(!format!("{throttled:#}").contains("slow down"));
        assert!(client.alive());

        let forbidden = api.classify(&id).await.unwrap_err();
        assert!(!forbidden.is::<SignInFailure>());
        assert!(client.alive());

        let rejected = api.classify(&id).await.unwrap_err();
        assert_eq!(
            rejected.downcast_ref::<SignInFailure>(),
            Some(&SignInFailure(SignInProblem::Credentials))
        );
        assert!(!format!("{rejected:#}").contains("expired bearer"));
        assert!(!client.alive());
    }
}
