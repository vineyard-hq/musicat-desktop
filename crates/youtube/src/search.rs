//! Track search. It goes out signed out, as every search of this provider does, because YouTube
//! files each signed-in search in the account's search history and the app searches while the
//! query is still being typed.

use std::time::Duration;

use anyhow::Result;
use music::{ContentKind, SearchPart, Track};
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;
use ytmusic::nav::Nav as _;
use ytmusic::{Client, YtMusic, parse};

use crate::wire;

/// How long song results wait on the optional video search before going out without it.
const VIDEO_TIMEOUT: Duration = Duration::from_secs(5);

/// Songs first, then music videos, since YouTube Music indexes both and a video may be the only
/// upload of a track. A failed or slow video search leaves the songs standing.
pub async fn tracks(
    api: &YtMusic,
    query: &str,
    updates: Option<&Sender<SearchPart>>,
) -> Result<Vec<Track>> {
    with_videos(songs(api, query), videos(api, query), updates).await
}

/// Show songs without waiting for videos, but keep the same merged answer for all callers.
async fn with_videos(
    songs: impl Future<Output = Result<Vec<Track>>>,
    videos: impl Future<Output = Result<Vec<Track>>>,
    updates: Option<&Sender<SearchPart>>,
) -> Result<Vec<Track>> {
    let (song_hits, video_hits) = tokio::join!(
        preview(songs, updates, SearchPart::Tracks),
        tokio::time::timeout(VIDEO_TIMEOUT, videos),
    );
    let tracks = song_hits?;
    let videos = video_hits.ok().and_then(Result::ok).unwrap_or_default();
    Ok(merge(tracks, videos))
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
