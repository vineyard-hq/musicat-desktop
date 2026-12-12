//! Cross-device listening history and playback state sync against the Musicat API.
//!
//! Both [`HistorySync`] and [`PlaybackSync`] are registered on a session only when `GET /me`
//! reports `playback_sync: true`. Every request reuses [`ApiClient`] and the library's [`Song`]
//! wire format, and refuses local files, radio stations, foreign songs, paths and malformed ids
//! before anything leaves the device.

use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::Track;
use music::features::{HistorySync, PlaybackSync};
use music::sync::{
    HISTORY_BATCH_LIMIT, HISTORY_LIMIT, HistoryEntry, HistorySnapshot, PLAYBACK_PAST_LIMIT,
    PLAYBACK_UPCOMING_LIMIT, PlaybackPosition, PlaybackSnapshot, PlaybackWrite, StaleHistory,
    StalePlayback, format_utc_millis, parse_utc_millis,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::library::Song;
use super::{ApiClient, Refusal, http, refusal_with};

/// Implements [`HistorySync`] and [`PlaybackSync`] over the shared Musicat [`ApiClient`].
pub(super) struct SyncApi(ApiClient);

/// Answer to `GET /history`.
#[derive(Debug, Deserialize)]
struct HistoryResponse {
    generation: u64,
    items: Vec<WireHistoryItem>,
}

/// One play entry on the wire for `GET /history` and `POST /history`.
#[derive(Debug, Deserialize, Serialize)]
struct WireHistoryItem {
    id: String,
    played_at: String,
    track: Song,
}

/// Body of `POST /history`.
#[derive(Serialize)]
struct PushHistoryRequest {
    generation: u64,
    items: Vec<WireHistoryItem>,
}

/// Answer to `POST /history`, `DELETE /history/:uuid` and `DELETE /history`.
#[derive(Debug, Deserialize)]
struct GenerationResponse {
    generation: u64,
}

/// Answer to `GET /playback`.
#[derive(Debug, Deserialize)]
struct PlaybackResponse {
    playback: Option<WirePlayback>,
}

/// Non-null playback payload inside `GET /playback`.
#[derive(Debug, Deserialize)]
struct WirePlayback {
    device_id: String,
    revision: u64,
    updated_at: String,
    current: Song,
    #[serde(default)]
    past: Vec<Song>,
    #[serde(default)]
    upcoming: Vec<Song>,
    position_ms: u64,
}

/// Body of `PUT /playback`.
#[derive(Serialize)]
struct PutPlaybackRequest {
    device_id: String,
    base_revision: u64,
    current: Song,
    past: Vec<Song>,
    upcoming: Vec<Song>,
    position_ms: u32,
}

/// Body of `PATCH /playback`.
#[derive(Serialize)]
struct PatchPlaybackRequest {
    device_id: String,
    base_revision: u64,
    position_ms: u32,
}

/// Answer to `PUT /playback` and `PATCH /playback`.
#[derive(Debug, Deserialize)]
struct RevisionResponse {
    revision: u64,
}

impl SyncApi {
    pub(super) fn new(client: ApiClient) -> Self {
        Self(client)
    }

    /// Refuses any sync request when `/me.playback_sync` was false, before anything is sent.
    fn ensure_enabled(&self) -> Result<()> {
        anyhow::ensure!(
            self.0.playback_sync(),
            "the musicat account does not keep cross-device playback sync"
        );
        Ok(())
    }
}

#[async_trait]
impl HistorySync for SyncApi {
    fn syncs_track(&self, track: &Track) -> bool {
        Song::accepts(track)
    }

    async fn history(&self) -> Result<HistorySnapshot> {
        self.ensure_enabled()?;
        let response: HistoryResponse = self
            .0
            .send_refusing(http()?.get(self.0.url("/history")), history_refused)
            .await
            .context("cannot read the musicat listening history")?;
        let generation = positive(response.generation, "history generation")?;
        let items = response
            .items
            .into_iter()
            .filter_map(WireHistoryItem::entry)
            .take(HISTORY_LIMIT)
            .collect();
        Ok(HistorySnapshot { generation, items })
    }

    async fn push_history(&self, generation: u64, items: &[HistoryEntry]) -> Result<u64> {
        self.ensure_enabled()?;
        anyhow::ensure!(generation > 0, "history generation must be positive");
        anyhow::ensure!(!items.is_empty(), "a history push needs at least one entry");
        anyhow::ensure!(
            items.len() <= HISTORY_BATCH_LIMIT,
            "a musicat history push holds at most {HISTORY_BATCH_LIMIT} entries"
        );
        let wire_items = items
            .iter()
            .map(WireHistoryItem::of)
            .collect::<Result<Vec<_>>>()?;
        let body = PushHistoryRequest {
            generation,
            items: wire_items,
        };
        let response: GenerationResponse = self
            .0
            .send_refusing(
                http()?.post(self.0.url("/history")).json(&body),
                history_refused,
            )
            .await
            .context("musicat did not save the listening history")?;
        positive(response.generation, "history generation")
    }

    async fn delete_history_entry(&self, id: &str) -> Result<u64> {
        self.ensure_enabled()?;
        let id = sync_uuid(id, "history entry id")?;
        let response: GenerationResponse = self
            .0
            .send_refusing(
                http()?.delete(self.0.url(&format!("/history/{id}"))),
                history_refused,
            )
            .await
            .context("musicat did not remove the listening history entry")?;
        positive(response.generation, "history generation")
    }

    async fn clear_history(&self) -> Result<u64> {
        self.ensure_enabled()?;
        let response: GenerationResponse = self
            .0
            .send_refusing(http()?.delete(self.0.url("/history")), history_refused)
            .await
            .context("musicat did not clear the listening history")?;
        positive(response.generation, "history generation")
    }
}

#[async_trait]
impl PlaybackSync for SyncApi {
    fn syncs_track(&self, track: &Track) -> bool {
        Song::accepts(track)
    }

    async fn playback(&self) -> Result<Option<PlaybackSnapshot>> {
        self.ensure_enabled()?;
        let response: PlaybackResponse = self
            .0
            .send_refusing(http()?.get(self.0.url("/playback")), playback_refused)
            .await
            .context("cannot read the musicat playback state")?;
        response.playback.map(WirePlayback::snapshot).transpose()
    }

    async fn put_playback(&self, update: &PlaybackWrite) -> Result<u64> {
        self.ensure_enabled()?;
        let body = PutPlaybackRequest::of(update)?;
        let response: RevisionResponse = self
            .0
            .send_refusing(
                http()?.put(self.0.url("/playback")).json(&body),
                playback_refused,
            )
            .await
            .context("musicat did not save the playback state")?;
        positive(response.revision, "playback revision")
    }

    async fn patch_playback(&self, update: &PlaybackPosition) -> Result<u64> {
        self.ensure_enabled()?;
        let body = PatchPlaybackRequest::of(update)?;
        let response: RevisionResponse = self
            .0
            .send_refusing(
                http()?.patch(self.0.url("/playback")).json(&body),
                playback_refused,
            )
            .await
            .context("musicat did not update the playback position")?;
        positive(response.revision, "playback revision")
    }
}

impl WireHistoryItem {
    fn of(entry: &HistoryEntry) -> Result<Self> {
        let id = sync_uuid(&entry.id, "history entry id")?.to_string();
        let played_at = format_utc_millis(entry.played_at_ms)
            .context("history entry timestamp is out of range")?;
        let track = Song::of_track(&entry.track)?;
        Ok(Self {
            id,
            played_at,
            track,
        })
    }

    fn entry(self) -> Option<HistoryEntry> {
        let id = Uuid::parse_str(&self.id).ok()?.to_string();
        let played_at_ms = parse_utc_millis(&self.played_at)?;
        let track = self.track.track(Some(played_at_ms.div_euclid(1_000)))?;
        Some(HistoryEntry {
            id,
            played_at_ms,
            track,
        })
    }
}

impl WirePlayback {
    fn snapshot(self) -> Result<PlaybackSnapshot> {
        let device_id = sync_uuid(&self.device_id, "playback device id")?.to_string();
        let revision = positive(self.revision, "playback revision")?;
        let updated_at_ms = parse_utc_millis(&self.updated_at)
            .context("the musicat api sent an unreadable playback timestamp")?;
        let current = self
            .current
            .track(None)
            .context("the musicat api sent an unplayable current track")?;
        let past = self
            .past
            .iter()
            .filter_map(|song| song.track(None))
            .take(PLAYBACK_PAST_LIMIT)
            .collect();
        let upcoming = self
            .upcoming
            .iter()
            .filter_map(|song| song.track(None))
            .take(PLAYBACK_UPCOMING_LIMIT)
            .collect();
        Ok(PlaybackSnapshot {
            device_id,
            revision,
            updated_at_ms,
            current,
            past,
            upcoming,
            position: Duration::from_millis(self.position_ms),
        })
    }
}

impl PutPlaybackRequest {
    fn of(update: &PlaybackWrite) -> Result<Self> {
        let device_id = sync_uuid(&update.device_id, "playback device id")?.to_string();
        anyhow::ensure!(
            update.past.len() <= PLAYBACK_PAST_LIMIT,
            "musicat playback sync keeps at most {PLAYBACK_PAST_LIMIT} past songs"
        );
        anyhow::ensure!(
            update.upcoming.len() <= PLAYBACK_UPCOMING_LIMIT,
            "musicat playback sync keeps at most {PLAYBACK_UPCOMING_LIMIT} upcoming songs"
        );
        let current = Song::of_track(&update.current)?;
        let past = update
            .past
            .iter()
            .map(Song::of_track)
            .collect::<Result<Vec<_>>>()?;
        let upcoming = update
            .upcoming
            .iter()
            .map(Song::of_track)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            device_id,
            base_revision: update.base_revision,
            current,
            past,
            upcoming,
            position_ms: position_ms(update.position),
        })
    }
}

impl PatchPlaybackRequest {
    fn of(update: &PlaybackPosition) -> Result<Self> {
        let device_id = sync_uuid(&update.device_id, "playback device id")?.to_string();
        Ok(Self {
            device_id,
            base_revision: update.base_revision,
            position_ms: position_ms(update.position),
        })
    }
}

/// Turns a refusal on history routes into a caller-actionable error, marking 409 as
/// [`StaleHistory`].
fn history_refused(status: StatusCode, refusal: Refusal) -> anyhow::Error {
    refusal_with(status, refusal, |status, said| match status {
        StatusCode::CONFLICT => said.context(StaleHistory),
        _ => said,
    })
}

/// Turns a refusal on playback routes into a caller-actionable error, marking 409 as
/// [`StalePlayback`].
fn playback_refused(status: StatusCode, refusal: Refusal) -> anyhow::Error {
    refusal_with(status, refusal, |status, said| match status {
        StatusCode::CONFLICT => said.context(StalePlayback),
        _ => said,
    })
}

/// Parses a UUID that will travel on the wire or inside a URL path, rejecting anything else
/// before a request is built.
fn sync_uuid(value: &str, what: &str) -> Result<Uuid> {
    Uuid::parse_str(value).with_context(|| format!("not a valid {what}"))
}

/// Checks that a server-returned generation or revision is positive.
fn positive(value: u64, what: &str) -> Result<u64> {
    anyhow::ensure!(value > 0, "the musicat api sent an invalid {what}");
    Ok(value)
}

/// Clamps a duration to a non-negative 32-bit millisecond count so it fits the API's integer
/// column without overflowing.
fn position_ms(position: Duration) -> u32 {
    position.as_millis().min(i32::MAX as u128) as u32
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use music::{Features, ItemId, SignInFailure, SignInProblem, Throttled, TrackId};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    use super::super::register_sync;
    use super::super::tests::{CHANNEL, credit, song};
    use super::*;

    const ENTRY_ID: &str = "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11";
    const DEVICE_ID: &str = "7a9d3b10-5c21-4e8a-8f11-1c2d3e4f5a6b";
    const PLAYED_AT_MS: i64 = 1_797_119_101_045;
    const PLAYED_AT_ISO: &str = "2026-12-12T23:45:01.045Z";

    #[derive(Debug)]
    struct Captured {
        method: String,
        path: String,
        authorization: Option<String>,
        body: String,
    }

    struct FakeServer {
        base: String,
        seen: Arc<Mutex<Vec<Captured>>>,
        replies: Arc<Mutex<VecDeque<(&'static str, serde_json::Value)>>>,
    }

    impl FakeServer {
        async fn start(replies: Vec<(&'static str, serde_json::Value)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
            let (seen_task, replies_task) = (seen.clone(), replies.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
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
                        loop {
                            let mut line = String::new();
                            reader.read_line(&mut line).await.unwrap();
                            let Some((name, value)) = line.trim_end().split_once(": ") else {
                                break;
                            };
                            headers.insert(name.to_ascii_lowercase(), value.to_owned());
                        }
                        let length = headers
                            .get("content-length")
                            .map_or(0, |length| length.parse().unwrap());
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).await.unwrap();
                        let body = String::from_utf8(body).unwrap();
                        seen.lock().unwrap().push(Captured {
                            method,
                            path,
                            authorization: headers.remove("authorization"),
                            body,
                        });
                        let (status, json) = replies
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(("500 Internal Server Error", serde_json::json!({})));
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
            Self {
                base,
                seen,
                replies,
            }
        }

        fn client(&self, playback_sync: bool) -> ApiClient {
            ApiClient::for_test(self.base.clone(), "access-sync", playback_sync)
        }

        fn sync(&self) -> SyncApi {
            SyncApi::new(self.client(true))
        }

        fn requests(&self) -> Vec<Captured> {
            std::mem::take(&mut *self.seen.lock().unwrap())
        }

        fn enqueue(&self, status: &'static str, json: serde_json::Value) {
            self.replies.lock().unwrap().push_back((status, json));
        }
    }

    fn catalog_track(video: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(video.to_owned())),
            playable: true,
            name: "Track Title".to_owned(),
            artists: "Tyler, The Creator & Guest".into(),
            artist_refs: vec![
                credit("Tyler, The Creator", Some(ItemId::provider(CHANNEL))),
                credit("Guest", None),
            ]
            .into(),
            album: "Album Name".into(),
            cover: Some("https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg".into()),
            duration: Duration::from_secs(215),
            ..Track::default()
        }
    }

    /// `HistorySync` and `PlaybackSync` are registered on a session only when `/me.playback_sync`
    /// is true, and omitted otherwise.
    #[test]
    fn sync_features_register_only_when_playback_sync_is_true() {
        let disabled = register_sync(
            Features::default(),
            &ApiClient::for_test("http://127.0.0.1:1".to_owned(), "tok", false),
        );
        assert!(!disabled.has::<dyn HistorySync>());
        assert!(!disabled.has::<dyn PlaybackSync>());

        let enabled = register_sync(
            Features::default(),
            &ApiClient::for_test("http://127.0.0.1:1".to_owned(), "tok", true),
        );
        assert!(enabled.has::<dyn HistorySync>());
        assert!(enabled.has::<dyn PlaybackSync>());
    }

    /// Only YouTube Music catalog songs with a valid 11-char video id and title are eligible for
    /// sync; local files, stations, foreign tracks and untitled songs are rejected.
    #[test]
    fn syncs_track_rejects_local_station_foreign_and_untitled_tracks() {
        let api = SyncApi::new(ApiClient::for_test(
            "http://127.0.0.1:1".to_owned(),
            "tok",
            true,
        ));
        let valid = catalog_track("aaaaaaaaaaa");
        assert!(HistorySync::syncs_track(&api, &valid));
        assert!(PlaybackSync::syncs_track(&api, &valid));

        for bad_id in [
            None,
            Some(TrackId::Local("C:/music/song.flac".into())),
            Some(TrackId::Station("https://radio.example/stream".to_owned())),
            Some(TrackId::outside("spotify", "aaaaaaaaaaa")),
            Some(TrackId::outside("soundcloud", "293:track/1")),
            Some(TrackId::outside("youtube", "aaaaaaaaaaa")),
            Some(TrackId::Provider("4uLU6hMCjMI75M1A2tKUQC".to_owned())),
            Some(TrackId::Provider("short".to_owned())),
        ] {
            let track = Track {
                id: bad_id,
                ..valid.clone()
            };
            assert!(!HistorySync::syncs_track(&api, &track));
            assert!(!PlaybackSync::syncs_track(&api, &track));
        }

        let untitled = Track {
            name: "   ".to_owned(),
            ..valid
        };
        assert!(!HistorySync::syncs_track(&api, &untitled));
    }

    /// History read, push, delete and clear follow the wire contract and report stale POST 409 as
    /// typed [`StaleHistory`].
    #[tokio::test]
    async fn history_routes_round_trip_and_surface_typed_stale_conflict() {
        let server = FakeServer::start(vec![
            (
                "200 OK",
                serde_json::json!({
                    "generation": 4,
                    "items": [
                        {
                            "id": ENTRY_ID.to_ascii_uppercase(),
                            "played_at": PLAYED_AT_ISO,
                            "track": {
                                "source": "youtube_music",
                                "provider_id": "aaaaaaaaaaa",
                                "title": "Track Title",
                                "artists": "Tyler, The Creator & Guest",
                                "artist_refs": [
                                    { "name": "Tyler, The Creator", "provider_id": CHANNEL },
                                    { "name": "Guest", "provider_id": null }
                                ],
                                "album": "Album Name",
                                "duration_ms": 215_000,
                                "artwork_url": "https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg"
                            }
                        },
                        {
                            "id": "00000000-0000-4000-8000-000000000001",
                            "played_at": PLAYED_AT_ISO,
                            "track": {
                                "source": "soundcloud",
                                "provider_id": "aaaaaaaaaaa",
                                "title": "Ignored Foreign"
                            }
                        }
                    ]
                }),
            ),
            ("200 OK", serde_json::json!({ "generation": 5 })),
            (
                "409 Conflict",
                serde_json::json!({ "error": "stale_generation", "message": "refresh history" }),
            ),
            ("200 OK", serde_json::json!({ "generation": 6 })),
            ("200 OK", serde_json::json!({ "generation": 7 })),
        ])
        .await;
        let api = server.sync();

        let snapshot = api.history().await.unwrap();
        assert_eq!(snapshot.generation, 4);
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].id, ENTRY_ID);
        assert_eq!(snapshot.items[0].played_at_ms, PLAYED_AT_MS);
        assert_eq!(snapshot.items[0].track.added_at, Some(PLAYED_AT_MS / 1_000));
        assert_eq!(
            snapshot.items[0].track.id,
            Some(TrackId::Provider("aaaaaaaaaaa".to_owned()))
        );
        assert_eq!(
            &*snapshot.items[0].track.artists,
            "Tyler, The Creator & Guest"
        );

        let entry = HistoryEntry {
            id: ENTRY_ID.to_owned(),
            played_at_ms: PLAYED_AT_MS,
            track: Track {
                cover: Some("file:///home/user/secret.jpg".into()),
                ..catalog_track("aaaaaaaaaaa")
            },
        };
        assert_eq!(
            api.push_history(4, std::slice::from_ref(&entry))
                .await
                .unwrap(),
            5
        );

        let stale = api
            .push_history(4, std::slice::from_ref(&entry))
            .await
            .unwrap_err();
        assert!(StaleHistory::of(&stale));
        assert!(!StalePlayback::of(&stale));

        assert_eq!(
            api.delete_history_entry(&ENTRY_ID.to_ascii_uppercase())
                .await
                .unwrap(),
            6
        );
        assert_eq!(api.clear_history().await.unwrap(), 7);

        let requests = server.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("GET", "/history"));
        assert_eq!(requests[0].authorization.as_deref(), Some("Bearer access-sync"));
        assert_eq!((requests[1].method.as_str(), requests[1].path.as_str()), ("POST", "/history"));
        let pushed: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(
            pushed,
            serde_json::json!({
                "generation": 4,
                "items": [{
                    "id": ENTRY_ID,
                    "played_at": PLAYED_AT_ISO,
                    "track": {
                        "source": "youtube_music",
                        "provider_id": "aaaaaaaaaaa",
                        "title": "Track Title",
                        "artists": "Tyler, The Creator & Guest",
                        "artist_refs": [
                            { "name": "Tyler, The Creator", "provider_id": CHANNEL },
                            { "name": "Guest", "provider_id": null }
                        ],
                        "album": "Album Name",
                        "duration_ms": 215_000,
                        "artwork_url": null
                    }
                }]
            })
        );
        assert_eq!(
            (requests[3].method.as_str(), requests[3].path.as_str()),
            ("DELETE", format!("/history/{ENTRY_ID}").as_str())
        );
        assert!(requests[3].body.is_empty());
        assert_eq!(
            (requests[4].method.as_str(), requests[4].path.as_str()),
            ("DELETE", "/history")
        );
        assert!(requests[4].body.is_empty());
    }

    /// Playback read, full write and position patch follow the wire contract and report 409 on
    /// stale revision or another device's PATCH as typed [`StalePlayback`].
    #[tokio::test]
    async fn playback_routes_round_trip_and_surface_typed_stale_conflict() {
        let server = FakeServer::start(vec![
            ("200 OK", serde_json::json!({ "playback": null })),
            ("200 OK", serde_json::json!({ "revision": 1 })),
            (
                "200 OK",
                serde_json::json!({
                    "playback": {
                        "device_id": DEVICE_ID,
                        "revision": 1,
                        "updated_at": PLAYED_AT_ISO,
                        "current": {
                            "source": "youtube_music",
                            "provider_id": "aaaaaaaaaaa",
                            "title": "Current",
                            "artists": "Someone",
                            "artist_refs": [],
                            "album": null,
                            "duration_ms": 180_000,
                            "artwork_url": null
                        },
                        "past": [{
                            "source": "youtube_music",
                            "provider_id": "bbbbbbbbbbb",
                            "title": "Past"
                        }],
                        "upcoming": [{
                            "source": "youtube_music",
                            "provider_id": "ccccccccccc",
                            "title": "Next"
                        }],
                        "position_ms": 42_500
                    }
                }),
            ),
            ("200 OK", serde_json::json!({ "revision": 2 })),
            (
                "409 Conflict",
                serde_json::json!({ "error": "stale_revision", "message": "revision mismatch" }),
            ),
            (
                "409 Conflict",
                serde_json::json!({
                    "error": "device_mismatch",
                    "message": "owned by other device"
                }),
            ),
        ])
        .await;
        let api = server.sync();

        assert_eq!(api.playback().await.unwrap(), None);

        let write = PlaybackWrite {
            device_id: DEVICE_ID.to_owned(),
            base_revision: 0,
            current: catalog_track("aaaaaaaaaaa"),
            past: vec![song(Vec::new())],
            upcoming: vec![Track {
                id: Some(TrackId::Provider("ccccccccccc".to_owned())),
                name: "Next".to_owned(),
                ..Track::default()
            }],
            position: Duration::from_millis(42_500),
        };
        assert_eq!(api.put_playback(&write).await.unwrap(), 1);

        let remote = api.playback().await.unwrap().unwrap();
        assert_eq!(remote.device_id, DEVICE_ID);
        assert_eq!(remote.revision, 1);
        assert_eq!(remote.updated_at_ms, PLAYED_AT_MS);
        assert_eq!(remote.position, Duration::from_millis(42_500));
        assert_eq!(
            remote.current.id,
            Some(TrackId::Provider("aaaaaaaaaaa".to_owned()))
        );
        assert_eq!(remote.past.len(), 1);
        assert_eq!(
            remote.past[0].id,
            Some(TrackId::Provider("bbbbbbbbbbb".to_owned()))
        );
        assert_eq!(remote.upcoming.len(), 1);
        assert_eq!(
            remote.upcoming[0].id,
            Some(TrackId::Provider("ccccccccccc".to_owned()))
        );

        let progress = PlaybackPosition {
            device_id: DEVICE_ID.to_owned(),
            base_revision: 1,
            position: Duration::from_millis(55_000),
        };
        assert_eq!(api.patch_playback(&progress).await.unwrap(), 2);

        let stale_put = api.put_playback(&write).await.unwrap_err();
        assert!(StalePlayback::of(&stale_put));
        assert!(!StaleHistory::of(&stale_put));

        let other_device_patch = api
            .patch_playback(&PlaybackPosition {
                device_id: ENTRY_ID.to_owned(),
                base_revision: 2,
                position: Duration::from_millis(60_000),
            })
            .await
            .unwrap_err();
        assert!(StalePlayback::of(&other_device_patch));

        let requests = server.requests();
        assert_eq!(requests.len(), 6);
        assert_eq!((requests[1].method.as_str(), requests[1].path.as_str()), ("PUT", "/playback"));
        let put_body: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(put_body["device_id"], DEVICE_ID);
        assert_eq!(put_body["base_revision"], 0);
        assert_eq!(put_body["position_ms"], 42_500);
        assert_eq!(put_body["current"]["source"], "youtube_music");
        assert_eq!(put_body["current"]["provider_id"], "aaaaaaaaaaa");
        assert_eq!(put_body["past"].as_array().unwrap().len(), 1);
        assert_eq!(put_body["upcoming"].as_array().unwrap().len(), 1);

        assert_eq!(
            (requests[3].method.as_str(), requests[3].path.as_str()),
            ("PATCH", "/playback")
        );
        let patch_body: serde_json::Value = serde_json::from_str(&requests[3].body).unwrap();
        assert_eq!(
            patch_body,
            serde_json::json!({
                "device_id": DEVICE_ID,
                "base_revision": 1,
                "position_ms": 55_000
            })
        );
    }

    /// Invalid inputs, over-limit batches, disallowed tracks, path traversal and disabled
    /// accounts are all refused unsent before any HTTP request is made.
    #[tokio::test]
    async fn disallowed_payloads_and_limits_are_refused_unsent() {
        let server = FakeServer::start(Vec::new()).await;
        let api = server.sync();

        let valid_track = catalog_track("aaaaaaaaaaa");
        let local_track = Track {
            id: Some(TrackId::Local("/home/user/track.flac".into())),
            ..valid_track.clone()
        };
        let station_track = Track {
            id: Some(TrackId::Station("https://radio.example/live".to_owned())),
            ..valid_track.clone()
        };
        let foreign_track = Track {
            id: Some(TrackId::outside("spotify", "aaaaaaaaaaa")),
            ..valid_track.clone()
        };

        // History guards: zero generation, empty batch, >100 batch, bad uuid, disallowed tracks
        assert!(api.push_history(0, &[]).await.is_err());
        assert!(api.push_history(1, &[]).await.is_err());
        let entry = HistoryEntry {
            id: ENTRY_ID.to_owned(),
            played_at_ms: PLAYED_AT_MS,
            track: valid_track.clone(),
        };
        let too_many = vec![entry.clone(); HISTORY_BATCH_LIMIT + 1];
        assert!(api.push_history(1, &too_many).await.is_err());
        assert!(
            api.push_history(
                1,
                &[HistoryEntry {
                    id: "../me".to_owned(),
                    ..entry.clone()
                }]
            )
            .await
            .is_err()
        );
        for disallowed in [&local_track, &station_track, &foreign_track] {
            assert!(
                api.push_history(
                    1,
                    &[HistoryEntry {
                        track: disallowed.clone(),
                        ..entry.clone()
                    }]
                )
                .await
                .is_err()
            );
        }
        assert!(api.delete_history_entry("../me").await.is_err());

        // Playback guards: bad device_id, disallowed tracks in current/past/upcoming, limits
        let base_write = PlaybackWrite {
            device_id: DEVICE_ID.to_owned(),
            base_revision: 0,
            current: valid_track.clone(),
            past: Vec::new(),
            upcoming: Vec::new(),
            position: Duration::ZERO,
        };
        assert!(
            api.put_playback(&PlaybackWrite {
                device_id: "not-a-uuid".to_owned(),
                ..base_write.clone()
            })
            .await
            .is_err()
        );
        assert!(
            api.put_playback(&PlaybackWrite {
                current: local_track,
                ..base_write.clone()
            })
            .await
            .is_err()
        );
        assert!(
            api.put_playback(&PlaybackWrite {
                past: vec![station_track],
                ..base_write.clone()
            })
            .await
            .is_err()
        );
        assert!(
            api.put_playback(&PlaybackWrite {
                upcoming: vec![foreign_track],
                ..base_write.clone()
            })
            .await
            .is_err()
        );
        assert!(
            api.put_playback(&PlaybackWrite {
                past: vec![valid_track.clone(); PLAYBACK_PAST_LIMIT + 1],
                ..base_write.clone()
            })
            .await
            .is_err()
        );
        assert!(
            api.put_playback(&PlaybackWrite {
                upcoming: vec![valid_track; PLAYBACK_UPCOMING_LIMIT + 1],
                ..base_write
            })
            .await
            .is_err()
        );
        assert!(
            api.patch_playback(&PlaybackPosition {
                device_id: "../me".to_owned(),
                base_revision: 1,
                position: Duration::ZERO,
            })
            .await
            .is_err()
        );

        // Disabled account refuses everything unsent
        let disabled = SyncApi::new(server.client(false));
        assert!(disabled.history().await.is_err());
        assert!(disabled.clear_history().await.is_err());
        assert!(disabled.playback().await.is_err());

        assert!(server.requests().is_empty(), "nothing should have been sent");
    }

    /// 401 marks the shared client rejected with credential failure and 429 surfaces Throttled.
    #[tokio::test]
    async fn sync_shares_auth_rejection_and_throttling_with_api_client() {
        let server = FakeServer::start(vec![
            ("429 Too Many Requests", serde_json::json!({ "error": "rate_limited" })),
            ("401 Unauthorized", serde_json::json!({ "error": "unauthorized" })),
        ])
        .await;
        let client = server.client(true);
        let api = SyncApi::new(client.clone());

        assert!(client.alive());
        let throttled = api.history().await.unwrap_err();
        assert!(throttled.downcast_ref::<Throttled>().is_some());
        assert!(client.alive());

        let rejected = api.playback().await.unwrap_err();
        assert_eq!(
            rejected.downcast_ref::<SignInFailure>(),
            Some(&SignInFailure(SignInProblem::Credentials))
        );
        assert!(!client.alive());

        // Zero generation or revision from a buggy server is rejected as invalid.
        server.enqueue("200 OK", serde_json::json!({ "generation": 0, "items": [] }));
        let zero_gen = server.sync().history().await.unwrap_err();
        assert!(!StaleHistory::of(&zero_gen));
    }
}
