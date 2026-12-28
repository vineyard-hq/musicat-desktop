//! Track search. It goes out signed out, as every search of this provider does, because YouTube
//! files each signed-in search in the account's search history and the app searches while the
//! query is still being typed.

use std::time::Duration;

use anyhow::{Context as _, Result};
use music::{ContentKind, SearchPart, Track};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc::Sender};
use tokio::time::{Instant, timeout};
use ytmusic::nav::Nav as _;
use ytmusic::{Client, NetworkBlocked, YtMusic, parse};

use crate::wire;

/// How long the optional video request can run after admission.
const VIDEO_TIMEOUT: Duration = Duration::from_secs(5);
/// Give songs the first chance to detect a refusal without stalling every other category.
const FIRST_REQUEST_LEAD: Duration = Duration::from_millis(100);
/// Allow up to one probe window to enter the gate, then time the request separately.
const SEARCH_LIMIT: Duration = Duration::from_secs(8);
const SEARCH_PAUSE: Duration = Duration::from_secs(60);

/// One request goes first on a new client and after a refusal. Healthy searches stream
/// categories in parallel. Browsing and playback never use this gate.
#[derive(Default)]
pub(crate) struct SearchGate {
    state: Mutex<Availability>,
    refused: Notify,
}

#[derive(Default)]
enum Availability {
    #[default]
    Unknown,
    Ready,
    Paused(Instant),
}

enum Category {
    Required,
    OptionalVideo,
}

impl SearchGate {
    pub(crate) async fn run<T>(&self, request: impl Future<Output = Result<T>>) -> Result<T> {
        self.guarded(request, Category::Required).await
    }

    /// Dropping a superseded search releases its probe lock. A video refusal pauses new
    /// requests but leaves the required categories already in flight alone.
    async fn guarded<T>(
        &self,
        request: impl Future<Output = Result<T>>,
        category: Category,
    ) -> Result<T> {
        let state = timeout(SEARCH_LIMIT, self.state.lock())
            .await
            .context("youtube music search waited too long for recovery")?;
        let refused = self.refused.notified();
        let cold = matches!(*state, Availability::Unknown);
        let mut probe = match *state {
            Availability::Paused(until) if Instant::now() < until => {
                return Err(NetworkBlocked.into());
            }
            Availability::Unknown | Availability::Paused(_) => Some(state),
            Availability::Ready => {
                drop(state);
                None
            }
        };
        let limit = match category {
            Category::Required => SEARCH_LIMIT,
            Category::OptionalVideo => VIDEO_TIMEOUT,
        };
        let request = timeout(limit, request);
        tokio::pin!(request, refused);
        let result = loop {
            tokio::select! {
                biased;
                () = &mut refused => return Err(NetworkBlocked.into()),
                result = &mut request => break result.context("youtube music search took too long")?,
                () = tokio::time::sleep(FIRST_REQUEST_LEAD), if cold && probe.is_some() => {
                    // After a known block keep recovery to one request even on slow networks.
                    if let Some(mut state) = probe.take() {
                        *state = Availability::Ready;
                    }
                }
            }
        };
        if result
            .as_ref()
            .is_err_and(|error| error.is::<NetworkBlocked>())
        {
            let mut state = match probe {
                Some(state) => state,
                None => self.state.lock().await,
            };
            *state = Availability::Paused(Instant::now() + SEARCH_PAUSE);
            if matches!(category, Category::Required) {
                self.refused.notify_waiters();
            }
        } else if let Some(mut state) = probe {
            *state = Availability::Ready;
        }
        result
    }
}

/// Songs first, then music videos, since YouTube Music indexes both and a video may be the only
/// upload of a track. A failed or slow video search leaves the songs standing.
pub async fn tracks(
    api: &YtMusic,
    gate: &SearchGate,
    query: &str,
    updates: Option<&Sender<SearchPart>>,
) -> Result<Vec<Track>> {
    with_videos(
        gate.run(songs(api, query)),
        gate.guarded(videos(api, query), Category::OptionalVideo),
        updates,
    )
    .await
}

/// Show songs without waiting for videos, but keep the same merged answer for all callers.
async fn with_videos(
    songs: impl Future<Output = Result<Vec<Track>>>,
    videos: impl Future<Output = Result<Vec<Track>>>,
    updates: Option<&Sender<SearchPart>>,
) -> Result<Vec<Track>> {
    let (song_hits, video_hits) = tokio::join!(
        biased;
        preview(songs, updates, SearchPart::Tracks),
        videos,
    );
    let tracks = song_hits?;
    Ok(merge(tracks, video_hits.unwrap_or_default()))
}

/// Offer a nonempty category immediately. A busy or closed preview channel must never
/// hold up the complete answer, which still includes every category and its errors.
pub(crate) async fn preview<T: Clone>(
    request: impl Future<Output = Result<Vec<T>>>,
    updates: Option<&Sender<SearchPart>>,
    part: fn(Vec<T>) -> SearchPart,
) -> Result<Vec<T>> {
    let rows = request.await?;
    if !rows.is_empty()
        && let Some(tx) = updates
        && let Ok(slot) = tx.try_reserve()
    {
        slot.send(part(rows.clone()));
    }
    Ok(rows)
}

/// Song-filtered search results, preserving each item's explicit raw `musicVideoType`.
pub(crate) async fn songs(api: &YtMusic, query: &str) -> Result<Vec<Track>> {
    search(api, query, ytmusic::search::SONGS).await
}

async fn videos(api: &YtMusic, query: &str) -> Result<Vec<Track>> {
    search(api, query, ytmusic::search::VIDEOS).await
}

async fn search(api: &YtMusic, query: &str, params: &str) -> Result<Vec<Track>> {
    let response = api
        .execute_with(
            "search",
            Client::Music,
            json!({ "query": query, "params": params }),
            false,
        )
        .await?;
    Ok(parse_tracks(&response))
}

/// Parses track rows from a raw YouTube Music search response, preserving explicit
/// `watchEndpoint` `musicVideoType` before `ytmusic::parse::list_item_track` discards it.
fn parse_tracks(response: &Value) -> Vec<Track> {
    parse::find_renderers(response, "musicShelfRenderer")
        .into_iter()
        .flat_map(|shelf| shelf.items(&["contents"]))
        .filter_map(|item| {
            let source = parse::list_item_track(item)?;
            let video_id = source.video_id.as_deref()?;
            let kind = wire::list_item_content_kind(item, Some(video_id));
            Some(wire::track_with_kind(source, kind))
        })
        .collect()
}

/// Appends video search hits behind song hits without reordering or dropping any unique track.
/// If a duplicate hit had an unknown kind in the first list, an explicit kind from the second
/// fills it in.
fn merge(mut songs: Vec<Track>, videos: Vec<Track>) -> Vec<Track> {
    for video in videos {
        if let Some(existing) = songs.iter_mut().find(|track| track.id == video.id) {
            if existing.content_kind == ContentKind::Unknown
                && video.content_kind != ContentKind::Unknown
            {
                existing.content_kind = video.content_kind;
            }
        } else {
            songs.push(video);
        }
    }
    songs
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;
    use music::TrackId;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_blocked_search_sends_one_request_and_waits_for_a_new_query_after_the_pause() {
        let gate = SearchGate::default();
        let calls = std::cell::Cell::new(0);
        let refused = || {
            gate.run(async {
                calls.set(calls.get() + 1);
                tokio::time::sleep(Duration::from_millis(20)).await;
                Err::<(), _>(anyhow::Error::new(NetworkBlocked).context("search refused"))
            })
        };
        let answers = futures::future::join_all((0..5).map(|_| refused())).await;
        assert!(
            answers
                .iter()
                .all(|r| r.as_ref().unwrap_err().is::<NetworkBlocked>())
        );
        assert_eq!(calls.get(), 1);
        tokio::time::advance(SEARCH_PAUSE - Duration::from_millis(1)).await;
        assert!(refused().await.is_err());
        assert_eq!(calls.get(), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        let (first, queued) = tokio::join!(refused(), refused());
        assert!(first.is_err() && queued.is_err());
        assert_eq!(calls.get(), 2);
        tokio::time::advance(SEARCH_PAUSE).await;
        assert_eq!(gate.run(async { Ok(7) }).await.unwrap(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn a_video_refusal_pauses_new_searches_without_cancelling_songs() {
        let gate = SearchGate::default();
        let songs = gate.run(async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(vec![Track {
                name: "Song".into(),
                ..Track::default()
            }])
        });
        let videos = gate.guarded(
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Err(NetworkBlocked.into())
            },
            Category::OptionalVideo,
        );
        let rows = with_videos(songs, videos, None).await.unwrap();
        assert_eq!(rows[0].name, "Song");
        let next = gate.run(async { Ok(()) }).await;
        assert!(next.unwrap_err().is::<NetworkBlocked>());
    }

    #[tokio::test(start_paused = true)]
    async fn a_block_cancels_pending_categories_but_ordinary_failures_do_not() {
        let gate = SearchGate::default();
        gate.run(async { Ok(()) }).await.unwrap();
        let mut pending = std::pin::pin!(gate.run(std::future::pending::<Result<()>>()));
        assert!(futures::poll!(&mut pending).is_pending());
        let missed: Result<()> = gate.run(async { anyhow::bail!("bad category") }).await;
        assert!(missed.is_err());
        assert!(futures::poll!(&mut pending).is_pending());
        let blocked: Result<()> = gate.run(async { Err(NetworkBlocked.into()) }).await;
        assert!(blocked.is_err());
        assert!(
            pending
                .now_or_never()
                .unwrap()
                .unwrap_err()
                .is::<NetworkBlocked>()
        );
        assert!(SearchGate::default().run(async { Ok(()) }).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_first_request_cannot_stall_the_other_categories() {
        let gate = SearchGate::default();
        let start = Instant::now();
        let mut first = std::pin::pin!(gate.run(std::future::pending::<Result<()>>()));
        assert!(futures::poll!(&mut first).is_pending());
        let (late, other) = tokio::join!(&mut first, gate.run(async { Ok(Instant::now()) }));
        assert_eq!(other.unwrap() - start, FIRST_REQUEST_LEAD);
        assert_eq!(Instant::now() - start, SEARCH_LIMIT);
        assert!(late.is_err());
        assert!(gate.run(async { Ok(()) }).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn queued_categories_get_their_own_request_windows_after_slow_recovery() {
        let gate = SearchGate::default();
        assert!(
            gate.run(async { Err::<(), _>(NetworkBlocked.into()) })
                .await
                .is_err()
        );
        tokio::time::advance(SEARCH_PAUSE).await;
        let start = Instant::now();
        let songs = gate.run(async {
            tokio::time::sleep(Duration::from_secs(7)).await;
            Ok(vec![Track::default()])
        });
        let videos = gate.guarded(
            async {
                tokio::time::sleep(Duration::from_secs(4)).await;
                Ok(vec![Track {
                    id: Some(TrackId::Provider("video".into())),
                    ..Track::default()
                }])
            },
            Category::OptionalVideo,
        );
        let albums = gate.run(async {
            tokio::time::sleep(Duration::from_secs(7)).await;
            Ok(())
        });
        let (tracks, albums) = tokio::join!(biased; with_videos(songs, videos, None), albums);
        assert_eq!(tracks.unwrap().len(), 2);
        albums.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(14));
    }

    #[tokio::test(start_paused = true)]
    async fn admission_and_optional_video_timeouts_are_bounded() {
        let gate = SearchGate::default();
        let lock = gate.state.lock().await;
        let start = Instant::now();
        assert!(gate.run(async { Ok(()) }).await.is_err());
        assert_eq!(start.elapsed(), SEARCH_LIMIT);
        drop(lock);
        let start = Instant::now();
        let videos = gate.guarded(
            std::future::pending::<Result<()>>(),
            Category::OptionalVideo,
        );
        assert!(videos.await.is_err());
        assert_eq!(start.elapsed(), VIDEO_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_after_a_block_never_fans_out_on_a_slow_response() {
        let gate = SearchGate::default();
        let refused = || gate.run(async { Err::<(), _>(NetworkBlocked.into()) });
        assert!(refused().await.is_err());
        tokio::time::advance(SEARCH_PAUSE).await;
        let mut probe = std::pin::pin!(gate.run(async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Err::<(), _>(NetworkBlocked.into())
        }));
        assert!(futures::poll!(&mut probe).is_pending());
        let mut queued = std::pin::pin!(gate.run(async { Ok(()) }));
        tokio::time::advance(FIRST_REQUEST_LEAD).await;
        assert!(futures::poll!(&mut probe).is_pending());
        assert!(futures::poll!(&mut queued).is_pending());
        let (first, second) = tokio::join!(probe, queued);
        assert!(first.is_err() && second.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn changing_the_query_releases_an_unfinished_probe() {
        let gate = SearchGate::default();
        let mut first = Box::pin(gate.run(std::future::pending::<Result<()>>()));
        assert!(futures::poll!(&mut first).is_pending());
        let mut next = std::pin::pin!(gate.run(async { Ok(()) }));
        assert!(futures::poll!(&mut next).is_pending());
        drop(first);
        assert!(next.await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn song_preview_precedes_videos_and_never_blocks_the_final_answer() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let songs = async {
            Ok(vec![Track {
                name: "Song".into(),
                ..Track::default()
            }])
        };
        let videos = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(vec![Track {
                id: Some(TrackId::Provider("video".into())),
                ..Track::default()
            }])
        };
        let mut search = std::pin::pin!(with_videos(songs, videos, Some(&tx)));
        assert!(futures::poll!(&mut search).is_pending());
        let SearchPart::Tracks(rows) = rx.try_recv().unwrap() else {
            panic!("expected a song preview");
        };
        assert_eq!(rows[0].name, "Song");
        assert_eq!(search.await.unwrap().len(), 2);

        // A consumer that falls behind must not stall the next category.
        tx.try_send(SearchPart::Tracks(rows)).unwrap();
        let full = with_videos(
            async { Ok(vec![Track::default()]) },
            async { Ok(Vec::new()) },
            Some(&tx),
        );
        assert_eq!(full.now_or_never().unwrap().unwrap().len(), 1);
    }

    fn search_row(
        video_id: &str,
        title: &str,
        video_type: Option<&str>,
        with_album: bool,
    ) -> Value {
        let mut watch_endpoint = json!({ "videoId": video_id });
        if let Some(video_type) = video_type {
            watch_endpoint["watchEndpointMusicSupportedConfigs"] = json!({
                "watchEndpointMusicConfig": {
                    "musicVideoType": video_type,
                }
            });
        }
        let mut subtitle = vec![json!({
            "text": "Artist",
            "navigationEndpoint": { "browseEndpoint": { "browseId": "UC1" } }
        })];
        if with_album {
            subtitle.push(json!({ "text": " • " }));
            subtitle.push(json!({
                "text": "Album",
                "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_1" } }
            }));
        }
        json!({
            "musicResponsiveListItemRenderer": {
                "playlistItemData": { "videoId": video_id },
                "flexColumns": [
                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{
                        "text": title,
                        "navigationEndpoint": { "watchEndpoint": watch_endpoint }
                    }] } } },
                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": subtitle } } }
                ]
            }
        })
    }

    #[test]
    fn parse_tracks_preserves_raw_music_video_type_without_album_guessing() {
        let response = json!({
            "contents": {
                "musicShelfRenderer": {
                    "contents": [
                        search_row("atv1", "Studio Track", Some("MUSIC_VIDEO_TYPE_ATV"), true),
                        search_row("omv1", "Official Video", Some("MUSIC_VIDEO_TYPE_OMV"), false),
                        search_row("ugc1", "Fan Video", Some("MUSIC_VIDEO_TYPE_UGC"), false),
                        search_row("vid1", "Generic Video", Some("MUSIC_VIDEO_TYPE_VIDEO"), false),
                        search_row("live1", "Live Cut", Some("MUSIC_VIDEO_TYPE_LIVE"), false),
                        search_row("up1", "Uploaded Track", Some("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK"), true),
                        search_row("pod1", "Podcast Ep", Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE"), false),
                        // Even with an album present, missing musicVideoType must stay Unknown.
                        search_row("miss1", "Missing Type", None, true),
                        search_row("unfam1", "Unknown Type", Some("MUSIC_VIDEO_TYPE_UNFAMILIAR"), true),
                    ]
                }
            }
        });

        let tracks = parse_tracks(&response);
        let kinds: Vec<(Option<&str>, ContentKind)> = tracks
            .iter()
            .map(|track| {
                (
                    track.id.as_ref().and_then(TrackId::provider),
                    track.content_kind,
                )
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                (Some("atv1"), ContentKind::Song),
                (Some("omv1"), ContentKind::Video),
                (Some("ugc1"), ContentKind::Video),
                (Some("vid1"), ContentKind::Video),
                (Some("live1"), ContentKind::Video),
                (Some("up1"), ContentKind::Upload),
                (Some("pod1"), ContentKind::Podcast),
                (Some("miss1"), ContentKind::Unknown),
                (Some("unfam1"), ContentKind::Unknown),
            ]
        );
    }

    #[test]
    fn merge_preserves_order_visibility_and_fills_unknown_duplicate_kind() {
        let song_response = json!({
            "musicShelfRenderer": {
                "contents": [
                    search_row("s1", "First Song", Some("MUSIC_VIDEO_TYPE_ATV"), true),
                    search_row("dup", "Ambiguous Hit", None, true),
                ]
            }
        });
        let video_response = json!({
            "musicShelfRenderer": {
                "contents": [
                    search_row("s1", "First Song Video", Some("MUSIC_VIDEO_TYPE_OMV"), false),
                    search_row("dup", "Ambiguous Hit", Some("MUSIC_VIDEO_TYPE_OMV"), false),
                    search_row("v1", "Only Video", Some("MUSIC_VIDEO_TYPE_UGC"), false),
                ]
            }
        });

        let merged = merge(parse_tracks(&song_response), parse_tracks(&video_response));
        let summary: Vec<(Option<&str>, ContentKind)> = merged
            .iter()
            .map(|track| {
                (
                    track.id.as_ref().and_then(TrackId::provider),
                    track.content_kind,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (Some("s1"), ContentKind::Song),
                (Some("dup"), ContentKind::Video),
                (Some("v1"), ContentKind::Video),
            ]
        );
    }
}
